//! The orchestrator slice of the unified loop
//! (`docs/plans/unified-loop-orchestrator.md`, sections 1, 4, 6;
//! build-order phases 1 and 6).
//!
//! This module adds the *roles, shared plan, and phase gates* over the
//! existing agent loop — it does not replace the loop:
//!
//! - [`Role`] — Planner / Executor / Verifier, with a resolver that
//!   maps each role to a provider/model and enforces the cross-family
//!   rule for the Verifier (reuse of [`crate::agent::validate_critic`]).
//! - [`BuildContract`] — the shared plan file: result, inputs,
//!   constraints, one owner per file, proof. A run without a valid
//!   contract does not start building.
//! - [`SwarmPlan`] — parallel tracks (one worker per independent
//!   track) with roughly one verifier per 2–4 workers.
//! - [`Phase`] + [`can_advance`] — spec → plan → build → test →
//!   review → ship. A run cannot reach Ship without Test + Review
//!   evidence (verify passed, critic passed).
//! - [`ToolPolicy`] — which tools each phase may use. Plan/Review
//!   are read-only; Build adds write/edit/bash; Ship offers no tools
//!   at all — anything ship-shaped goes through the human-only gate.
//! - [`Checkpoint`] — the goal, owned paths, interfaces, test
//!   results and next action, written before compaction so a
//!   compacted session can still answer "where were we?".
//!
//! Deliberately NOT in this slice: token-economics display and the
//! dollars-per-task gate, MCP, memory/knowledge-graph, auto-evals,
//! and per-step trace spans for the new pieces. Those are later
//! build-order phases; see `docs/ORCHESTRATOR.md` and `INTEGRATION.md`.

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------- roles

/// The three roles in the orchestrated loop.
///
/// - **Planner** (strong model): writes the [`BuildContract`] into the
///   shared plan file before any executor runs.
/// - **Executor** (cheaper model, one per independent track): owns
///   files and posts results to the shared plan.
/// - **Verifier** (different model family, fresh context): runs
///   `oah verify` + the release-check discipline and blocks on failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Planner,
    Executor,
    Verifier,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::Planner => "planner",
            Role::Executor => "executor",
            Role::Verifier => "verifier",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which provider/model serves one role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleConfig {
    pub provider: String,
    pub model: String,
}

impl RoleConfig {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        RoleConfig {
            provider: provider.into(),
            model: model.into(),
        }
    }
}

/// Per-role model pins from `[orchestrator]` in `oah.toml`. Every
/// field is optional; an unset role uses the run's default
/// provider/model, exactly as before pins existed.
///
/// Precedence, highest first: **explicit pin > router pick >
/// primary/default**. (The router does not route `oah orchestrate`
/// phase agents today — a stated limit — so for orchestrate the
/// effective order is pin > default; for `oah run` / `oah chat`
/// there are no role pins and the order is router > primary.)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolePins {
    #[serde(default)]
    pub planner: Option<RoleConfig>,
    #[serde(default)]
    pub executor: Option<RoleConfig>,
    #[serde(default)]
    pub verifier: Option<RoleConfig>,
    #[serde(default)]
    pub critic: Option<RoleConfig>,
}

/// The resolved role assignment for one orchestrated run.
#[derive(Debug, Clone)]
pub struct ResolvedRoles {
    pub planner: RoleConfig,
    pub executor: RoleConfig,
    pub verifier: RoleConfig,
    /// The pinned critic, when `[orchestrator] critic` is set. It
    /// reviews the executor's output (attached to the build-phase
    /// agent as a blocking critic by the CLI). `None` = no critic
    /// role configured; behaviour is then exactly as before.
    pub critic: Option<RoleConfig>,
    /// Non-fatal notes, e.g. that single-model mode downgraded the
    /// verifier to advisory-only.
    pub warnings: Vec<String>,
}

/// Map roles to provider/model.
///
/// * Planner and Executor use the default (builder) provider/model.
/// * Verifier uses `verifier` when given, otherwise the default too —
///   which is only allowed when `single_model` is set (explicit
///   opt-in, `--single-model`): the cross-family rule is enforced via
///   [`crate::agent::validate_critic`] and a same-family verifier is
///   rejected unless the caller explicitly overrides it. In
///   single-model mode the verifier is advisory-only, never an
///   independent check, and that is recorded in [`ResolvedRoles::warnings`].
pub fn resolve_roles(
    default_provider: &str,
    default_model: &str,
    verifier: Option<&RoleConfig>,
    single_model: bool,
) -> Result<ResolvedRoles> {
    let builder = RoleConfig::new(default_provider, default_model);
    let verifier_cfg = verifier.cloned().unwrap_or_else(|| builder.clone());
    crate::agent::validate_critic(
        &builder.provider,
        &builder.model,
        &verifier_cfg.provider,
        &verifier_cfg.model,
        single_model,
    )?;
    let mut warnings = Vec::new();
    if single_model
        && crate::spec::model_family(&builder.provider, &builder.model)
            == crate::spec::model_family(&verifier_cfg.provider, &verifier_cfg.model)
    {
        warnings.push(
            "single-model mode: verifier shares the builder's model family, so verification is advisory-only, not an independent check."
                .to_string(),
        );
    }
    Ok(ResolvedRoles {
        planner: builder.clone(),
        executor: builder,
        verifier: verifier_cfg,
        critic: None,
        warnings,
    })
}

/// Resolve roles with `[orchestrator]` pins applied.
///
/// Each pinned role uses its pin; unpinned roles fall back to the
/// default provider/model. The cross-family rules are checked
/// against the *resolved* roles, not the defaults:
///
/// - the verifier must differ in family from the **executor**
///   (the builder whose work it reviews);
/// - a pinned critic must differ in family from **both** the
///   executor and the planner.
///
/// Violations are errors unless `single_model` explicitly
/// overrides them, in which case the affected check is
/// advisory-only and the downgrade is recorded in
/// [`ResolvedRoles::warnings`]. With no pins at all this reduces
/// to [`resolve_roles`] with no verifier argument.
pub fn resolve_roles_pinned(
    default_provider: &str,
    default_model: &str,
    pins: &RolePins,
    single_model: bool,
) -> Result<ResolvedRoles> {
    let default = RoleConfig::new(default_provider, default_model);
    let planner = pins.planner.clone().unwrap_or_else(|| default.clone());
    let executor = pins.executor.clone().unwrap_or_else(|| default.clone());
    let verifier = pins
        .verifier
        .clone()
        .unwrap_or_else(|| default.clone());
    crate::agent::validate_critic(
        &executor.provider,
        &executor.model,
        &verifier.provider,
        &verifier.model,
        single_model,
    )
    .map_err(|e| anyhow!("orchestrator verifier: {e}"))?;
    if let Some(critic) = &pins.critic {
        crate::agent::validate_critic(
            &executor.provider,
            &executor.model,
            &critic.provider,
            &critic.model,
            single_model,
        )
        .map_err(|e| anyhow!("orchestrator critic (vs executor): {e}"))?;
        crate::agent::validate_critic(
            &planner.provider,
            &planner.model,
            &critic.provider,
            &critic.model,
            single_model,
        )
        .map_err(|e| anyhow!("orchestrator critic (vs planner): {e}"))?;
    }
    let mut warnings = Vec::new();
    if single_model {
        let fam = |r: &RoleConfig| crate::spec::model_family(&r.provider, &r.model);
        if fam(&executor) == fam(&verifier) {
            warnings.push(
                "single-model mode: verifier shares the executor's model family, so verification is advisory-only, not an independent check."
                    .to_string(),
            );
        }
        if let Some(critic) = &pins.critic {
            if fam(critic) == fam(&executor) || fam(critic) == fam(&planner) {
                warnings.push(
                    "single-model mode: critic shares a model family with the planner or executor, so the critic is advisory-only, not an independent check."
                        .to_string(),
                );
            }
        }
    }
    Ok(ResolvedRoles {
        planner,
        executor,
        verifier,
        critic: pins.critic.clone(),
        warnings,
    })
}

// --------------------------------------------------------- build contract

/// The shared plan file. Five parts, all required — see the build
/// contract in `claude-agent-team/plans/orchestrator-prompt-claude-code.md`.
///
/// 1. `result` — the exact flow or behaviour to deliver.
/// 2. `inputs` — relevant files, interfaces, and data shapes.
/// 3. `constraints` — compatibility, dependencies, design requirements.
/// 4. `ownership` — one owner for each changed file.
/// 5. `proof` — commands and acceptance cases for completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildContract {
    pub result: String,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub ownership: Vec<(String, String)>,
    #[serde(default)]
    pub proof: Vec<String>,
    /// What the planner assumed rather than verified
    /// (assumption-surfacing, from the skill review: a plan's
    /// assumptions are named so a human can strike the wrong
    /// ones before build, not discover them after).
    #[serde(default)]
    pub assumptions: Vec<String>,
    /// Questions the planner could not settle. Non-empty
    /// open_questions BLOCK the Plan→Build gate (cmd_orchestrate)
    /// like a missing contract part.
    #[serde(default)]
    pub open_questions: Vec<String>,
    /// `## Testing decisions` — how the result will be proven,
    /// decided up front. Optional in general; under require_spec
    /// the section must be present-or-explicitly-empty.
    #[serde(default)]
    pub testing_decisions: Vec<String>,
    /// `## Out of scope` — what this contract deliberately does
    /// NOT do. Same require_spec rule as testing decisions.
    #[serde(default)]
    pub out_of_scope: Vec<String>,
    /// The Testing decisions section was present in the source
    /// (Markdown heading or JSON key), even if empty.
    #[serde(default, skip)]
    pub testing_decisions_present: bool,
    /// The Out of scope section was present in the source.
    #[serde(default, skip)]
    pub out_of_scope_present: bool,
}

impl BuildContract {
    /// Parse a contract from JSON or from short Markdown.
    ///
    /// JSON: the struct shape above (`ownership` as `[["file", "owner"], ...]`).
    /// Markdown: sections headed `## Result`, `## Inputs`,
    /// `## Constraints`, `## Ownership`, `## Proof` (any `#` depth,
    /// case-insensitive, `1. Result:` numbered headings also work).
    /// List items are `-`, `*`, or numbered lines. Ownership lines
    /// use `file: owner`, `file - owner`, or `file -> owner`.
    pub fn parse(text: &str) -> Result<Self> {
        let trimmed = text.trim();
        if trimmed.starts_with('{') {
            let value: serde_json::Value = serde_json::from_str(trimmed)
                .map_err(|e| anyhow!("build contract is not valid JSON: {e}"))?;
            let mut contract: BuildContract = serde_json::from_value(value.clone())
                .map_err(|e| anyhow!("build contract is not valid JSON: {e}"))?;
            // Section presence for JSON = the key exists.
            contract.testing_decisions_present =
                value.get("testing_decisions").is_some();
            contract.out_of_scope_present = value.get("out_of_scope").is_some();
            return Ok(contract);
        }
        Ok(parse_markdown_contract(trimmed)?)
    }

    /// The require_spec section rule: `## Testing decisions` and
    /// `## Out of scope` must be present-or-explicitly-empty —
    /// a section whose only item is "(none)" counts as
    /// explicitly empty; an absent section, or a heading with
    /// nothing under it, does not. No-op unless require_spec.
    pub fn validate_spec_sections(&self, require_spec: bool) -> Result<()> {
        if !require_spec {
            return Ok(());
        }
        let mut missing: Vec<&str> = Vec::new();
        for (name, present, items) in [
            ("testing decisions", self.testing_decisions_present, &self.testing_decisions),
            ("out of scope", self.out_of_scope_present, &self.out_of_scope),
        ] {
            let explicitly_empty =
                items.iter().any(|i| i.trim().eq_ignore_ascii_case("(none)"));
            if !present || (items.is_empty() && !explicitly_empty) {
                missing.push(name);
            }
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(
                "build contract under require_spec is missing section(s): {} — each must be present, or explicitly empty with a single '(none)' item",
                missing.join(", ")
            ))
        }
    }

    /// Fail when any of the five parts is missing. The error names
    /// every missing part so the caller can fix the contract.
    pub fn validate(&self) -> Result<()> {
        let mut missing: Vec<&str> = Vec::new();
        if self.result.trim().is_empty() {
            missing.push("result");
        }
        if self.inputs.is_empty() {
            missing.push("inputs");
        }
        if self.constraints.is_empty() {
            missing.push("constraints");
        }
        if self.ownership.is_empty() {
            missing.push("ownership");
        }
        if self.proof.is_empty() {
            missing.push("proof");
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(
                "build contract is missing: {} (all five parts — result, inputs, constraints, ownership, proof — are required)",
                missing.join(", ")
            ))
        }
    }

    /// Render the contract back to Markdown (the shared plan file).
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Build contract\n\n## Result\n\n");
        out.push_str(&self.result);
        out.push_str("\n\n## Inputs\n\n");
        for i in &self.inputs {
            out.push_str(&format!("- {i}\n"));
        }
        out.push_str("\n## Constraints\n\n");
        for c in &self.constraints {
            out.push_str(&format!("- {c}\n"));
        }
        out.push_str("\n## Ownership\n\n");
        for (file, owner) in &self.ownership {
            out.push_str(&format!("- {file}: {owner}\n"));
        }
        out.push_str("\n## Proof\n\n");
        for p in &self.proof {
            out.push_str(&format!("- {p}\n"));
        }
        if !self.assumptions.is_empty() {
            out.push_str("\n## Assumptions\n\n");
            for a in &self.assumptions {
                out.push_str(&format!("- {a}\n"));
            }
        }
        if !self.open_questions.is_empty() {
            out.push_str("\n## Open questions\n\n");
            for q in &self.open_questions {
                out.push_str(&format!("- {q}\n"));
            }
        }
        if self.testing_decisions_present || !self.testing_decisions.is_empty() {
            out.push_str("\n## Testing decisions\n\n");
            if self.testing_decisions.is_empty() {
                out.push_str("- (none)\n");
            }
            for t in &self.testing_decisions {
                out.push_str(&format!("- {t}\n"));
            }
        }
        if self.out_of_scope_present || !self.out_of_scope.is_empty() {
            out.push_str("\n## Out of scope\n\n");
            if self.out_of_scope.is_empty() {
                out.push_str("- (none)\n");
            }
            for o in &self.out_of_scope {
                out.push_str(&format!("- {o}\n"));
            }
        }
        out
    }

    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContractSection {
    Result,
    Inputs,
    Constraints,
    Ownership,
    Proof,
    Assumptions,
    OpenQuestions,
    TestingDecisions,
    OutOfScope,
    /// A heading the contract does not define (e.g. a grill
    /// contract's `## Decisions`): its content is ignored, not
    /// absorbed into the previous section.
    Other,
}

fn section_from_heading(line: &str) -> Option<ContractSection> {
    // Strip leading `#`s / digits / `.` / spaces, then match the name.
    let h = line
        .trim_start_matches(|c: char| c == '#' || c == ' ' || c == '\t')
        .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ' ')
        .trim()
        .trim_end_matches(':')
        .trim()
        .to_ascii_lowercase();
    match h.as_str() {
        "result" => Some(ContractSection::Result),
        "inputs" => Some(ContractSection::Inputs),
        "constraints" => Some(ContractSection::Constraints),
        "ownership" => Some(ContractSection::Ownership),
        "proof" => Some(ContractSection::Proof),
        "assumptions" => Some(ContractSection::Assumptions),
        "open questions" => Some(ContractSection::OpenQuestions),
        "testing decisions" => Some(ContractSection::TestingDecisions),
        "out of scope" => Some(ContractSection::OutOfScope),
        _ => None,
    }
}

fn strip_bullet(line: &str) -> &str {
    let t = line.trim();
    for prefix in ["- ", "* "] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return rest.trim();
        }
    }
    // Numbered item: "1. text" / "1) text".
    let bytes = t.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && i < bytes.len() && (bytes[i] == b'.' || bytes[i] == b')') {
        return t[i + 1..].trim();
    }
    t
}

fn parse_ownership_item(item: &str) -> Result<(String, String)> {
    for sep in [" -> ", ": ", " - "] {
        if let Some((file, owner)) = item.split_once(sep) {
            let file = file.trim().to_string();
            let owner = owner.trim().to_string();
            if !file.is_empty() && !owner.is_empty() {
                return Ok((file, owner));
            }
        }
    }
    Err(anyhow!(
        "ownership item '{item}' needs a file and an owner (use 'file: owner')"
    ))
}

fn parse_markdown_contract(text: &str) -> Result<BuildContract> {
    let mut contract = BuildContract {
        result: String::new(),
        inputs: Vec::new(),
        constraints: Vec::new(),
        ownership: Vec::new(),
        proof: Vec::new(),
        assumptions: Vec::new(),
        open_questions: Vec::new(),
        testing_decisions: Vec::new(),
        out_of_scope: Vec::new(),
        testing_decisions_present: false,
        out_of_scope_present: false,
    };
    let mut section: Option<ContractSection> = None;
    for raw in text.lines() {
        let line = raw.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        // Headings select a section. An unknown `##` heading (a
        // grill contract's `## Decisions`) selects Other: its
        // content is ignored rather than absorbed into the
        // previous section. A lone `#` document title before any
        // section leaves the section unset, so stray content
        // before the first real section still errors below.
        if line.trim_start().starts_with('#') {
            match section_from_heading(line) {
                Some(s) => section = Some(s),
                None => {
                    if line.trim_start().starts_with("##") || section.is_some() {
                        section = Some(ContractSection::Other);
                    }
                }
            }
            match section {
                Some(ContractSection::TestingDecisions) => {
                    contract.testing_decisions_present = true
                }
                Some(ContractSection::OutOfScope) => contract.out_of_scope_present = true,
                _ => {}
            }
            continue;
        }
        if let Some(s) = section_from_heading(line) {
            section = Some(s);
            match s {
                ContractSection::TestingDecisions => {
                    contract.testing_decisions_present = true
                }
                ContractSection::OutOfScope => contract.out_of_scope_present = true,
                _ => {}
            }
            continue;
        }
        let item = strip_bullet(line);
        if item.is_empty() {
            continue;
        }
        match section {
            Some(ContractSection::Result) => {
                if !contract.result.is_empty() {
                    contract.result.push(' ');
                }
                contract.result.push_str(item);
            }
            Some(ContractSection::Inputs) => contract.inputs.push(item.to_string()),
            Some(ContractSection::Constraints) => contract.constraints.push(item.to_string()),
            Some(ContractSection::Ownership) => {
                contract.ownership.push(parse_ownership_item(item)?)
            }
            Some(ContractSection::Proof) => contract.proof.push(item.to_string()),
            Some(ContractSection::Assumptions) => {
                contract.assumptions.push(item.to_string())
            }
            Some(ContractSection::OpenQuestions) => {
                contract.open_questions.push(item.to_string())
            }
            Some(ContractSection::TestingDecisions) => {
                contract.testing_decisions.push(item.to_string())
            }
            Some(ContractSection::OutOfScope) => {
                contract.out_of_scope.push(item.to_string())
            }
            Some(ContractSection::Other) => {
                // Ignored by design (see the heading rule above).
            }
            None => {
                return Err(anyhow!(
                    "build contract line is outside any section (expected ## Result / Inputs / Constraints / Ownership / Proof): '{item}'"
                ))
            }
        }
    }
    Ok(contract)
}

// -------------------------------------------------------------- swarm plan

/// One independent track of parallel work, owned by one worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub name: String,
    pub task: String,
    #[serde(default)]
    pub owned_files: Vec<String>,
    pub done_criteria: String,
    /// Names of tracks that must complete before this one may
    /// start (the frontier engine: blocking edges, from Pocock's
    /// implement-spec / to-tickets via the skill review). The
    /// scheduler runs the *ready frontier* — tracks whose
    /// blockers are all done — concurrently, and recomputes the
    /// frontier after every wave.
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// This track is itself a human-only procedure (provisioning,
    /// a dashboard click-path, a credential step): no worker is
    /// ever spawned for it. It surfaces in the frontier report as
    /// waiting on a human, and tracks blocked by it stay blocked
    /// until a human completes it outside the swarm.
    #[serde(default)]
    pub human_only: bool,
}

/// Parallel execution: one worker per independent track, with
/// verifiers over them. The coordinator delegates, resolves
/// dependencies, and judges results; workers implement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPlan {
    #[serde(default)]
    pub tracks: Vec<Track>,
    /// Number of verifier agents (fresh context, different family).
    #[serde(default)]
    pub verifiers: usize,
}

impl SwarmPlan {
    pub fn verifier_count(&self) -> usize {
        self.verifiers
    }

    pub fn worker_count(&self) -> usize {
        self.tracks.len()
    }

    /// Hard errors: no tracks, or no verifiers at all. A plan with
    /// workers and zero verifiers ships unverified. Blocking
    /// edges must name real tracks, never the track itself, and
    /// must be acyclic — a cyclic plan has an empty frontier
    /// forever, which is a plan error, not a scheduling outcome.
    pub fn validate(&self) -> Result<()> {
        if self.tracks.is_empty() {
            return Err(anyhow!("swarm plan has no tracks"));
        }
        if self.verifiers == 0 {
            return Err(anyhow!(
                "swarm plan has {} worker(s) and 0 verifiers: roughly one verifier per 2-4 workers is required",
                self.tracks.len()
            ));
        }
        let names: std::collections::HashSet<&str> =
            self.tracks.iter().map(|t| t.name.as_str()).collect();
        if names.len() != self.tracks.len() {
            return Err(anyhow!(
                "swarm plan has duplicate track names — blocking edges name tracks, so names must be unique"
            ));
        }
        for t in &self.tracks {
            for b in &t.blocked_by {
                if b == &t.name {
                    return Err(anyhow!("swarm track '{}' blocks itself", t.name));
                }
                if !names.contains(b.as_str()) {
                    return Err(anyhow!(
                        "swarm track '{}' is blocked by unknown track '{b}'",
                        t.name
                    ));
                }
            }
        }
        // Cycle check: iterative DFS over blocked_by edges.
        let index: std::collections::HashMap<&str, usize> = self
            .tracks
            .iter()
            .enumerate()
            .map(|(i, t)| (t.name.as_str(), i))
            .collect();
        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            Visiting,
            Done,
        }
        let mut marks: Vec<Option<Mark>> = vec![None; self.tracks.len()];
        fn visit(
            plan: &SwarmPlan,
            index: &std::collections::HashMap<&str, usize>,
            marks: &mut Vec<Option<Mark>>,
            i: usize,
        ) -> Result<()> {
            match marks[i] {
                Some(Mark::Done) => return Ok(()),
                Some(Mark::Visiting) => {
                    return Err(anyhow!(
                        "swarm plan has a blocking cycle involving track '{}'",
                        plan.tracks[i].name
                    ))
                }
                None => {}
            }
            marks[i] = Some(Mark::Visiting);
            for b in &plan.tracks[i].blocked_by {
                visit(plan, index, marks, index[b.as_str()])?;
            }
            marks[i] = Some(Mark::Done);
            Ok(())
        }
        for i in 0..self.tracks.len() {
            visit(self, &index, &mut marks, i)?;
        }
        Ok(())
    }

    /// Indices of the tracks on the ready frontier: not yet
    /// done, not human-only (a human-only track is never
    /// scheduled to a worker), and every blocker done.
    pub fn ready_indices(&self, done: &std::collections::HashSet<String>) -> Vec<usize> {
        self.tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                !t.human_only
                    && !done.contains(&t.name)
                    && t.blocked_by.iter().all(|b| done.contains(b))
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// The frontier report for a scheduling state: what is done,
    /// what could run now, what is blocked (and on whom), what
    /// waits on a human, and what failed. Blocked-on-human work
    /// is *reported*, never retried around the gate.
    pub fn frontier_report(
        &self,
        done: &std::collections::HashSet<String>,
        failed: &std::collections::HashSet<String>,
        human_blocked: &std::collections::HashSet<String>,
    ) -> FrontierReport {
        let mut report = FrontierReport {
            completed: self
                .tracks
                .iter()
                .filter(|t| done.contains(&t.name))
                .map(|t| t.name.clone())
                .collect(),
            ready: self
                .ready_indices(done)
                .into_iter()
                .filter(|&i| {
                    !failed.contains(&self.tracks[i].name)
                        && !human_blocked.contains(&self.tracks[i].name)
                })
                .map(|i| self.tracks[i].name.clone())
                .collect(),
            blocked: Vec::new(),
            human_blocked: self
                .tracks
                .iter()
                .filter(|t| human_blocked.contains(&t.name))
                .map(|t| t.name.clone())
                .collect(),
            failed: self
                .tracks
                .iter()
                .filter(|t| failed.contains(&t.name))
                .map(|t| t.name.clone())
                .collect(),
        };
        for t in &self.tracks {
            if done.contains(&t.name)
                || failed.contains(&t.name)
                || human_blocked.contains(&t.name)
                || report.ready.contains(&t.name)
            {
                continue;
            }
            let missing: Vec<String> = t
                .blocked_by
                .iter()
                .filter(|b| !done.contains(*b))
                .cloned()
                .collect();
            if !missing.is_empty() {
                report.blocked.push((t.name.clone(), missing));
            }
        }
        report
    }

    /// Soft warning: roughly one verifier per 2–4 workers. Returns
    /// the warning text when the ratio is off, else `None`.
    pub fn ratio_warning(&self) -> Option<String> {
        if self.verifiers == 0 || self.tracks.is_empty() {
            return None;
        }
        let per = self.tracks.len() as f64 / self.verifiers as f64;
        if per < 2.0 {
            Some(format!(
                "swarm ratio is off: {} verifier(s) for {} worker(s) ({:.1} workers per verifier) — roughly one verifier per 2-4 workers; verifiers are idle",
                self.verifiers,
                self.tracks.len(),
                per
            ))
        } else if per > 4.0 {
            Some(format!(
                "swarm ratio is off: {} verifier(s) for {} worker(s) ({:.1} workers per verifier) — roughly one verifier per 2-4 workers; add verifiers or verification will lag",
                self.verifiers,
                self.tracks.len(),
                per
            ))
        } else {
            None
        }
    }
}

/// A snapshot of the frontier engine's state (see
/// [`SwarmPlan::frontier_report`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontierReport {
    pub completed: Vec<String>,
    pub ready: Vec<String>,
    /// (track, blockers not yet done) for tracks that cannot run.
    pub blocked: Vec<(String, Vec<String>)>,
    /// Tracks waiting on a human (declared human-only, or a
    /// worker the gate stopped). Surfaced, never retried.
    pub human_blocked: Vec<String>,
    pub failed: Vec<String>,
}

impl FrontierReport {
    pub fn render(&self) -> String {
        let mut out = String::from("frontier report:\n");
        let line = |label: &str, items: &[String]| {
            if items.is_empty() {
                format!("  {label}: (none)\n")
            } else {
                format!("  {label}: {}\n", items.join(", "))
            }
        };
        out.push_str(&line("completed", &self.completed));
        out.push_str(&line("ready", &self.ready));
        if self.blocked.is_empty() {
            out.push_str("  blocked: (none)\n");
        } else {
            out.push_str("  blocked:\n");
            for (name, missing) in &self.blocked {
                out.push_str(&format!("    {name} — waiting on {}\n", missing.join(", ")));
            }
        }
        out.push_str(&line("waiting on a human", &self.human_blocked));
        out.push_str(&line("failed", &self.failed));
        out
    }
}

/// Assign workers to verifiers: contiguous chunks of track
/// indices, one chunk per verifier, sizes differing by at most
/// one (earlier verifiers take the extra worker). With the
/// plan's 1-verifier-per-2–4-workers ratio, each verifier reviews
/// 2–4 workers' outputs. Requires a validated plan (≥1 track,
/// ≥1 verifier); surplus verifiers get empty chunks.
pub fn assign_verifiers(plan: &SwarmPlan) -> Vec<Vec<usize>> {
    let workers = plan.tracks.len();
    let verifiers = plan.verifiers.max(1);
    let base = workers / verifiers;
    let extra = workers % verifiers;
    let mut out = Vec::with_capacity(verifiers);
    let mut start = 0usize;
    for v in 0..verifiers {
        let n = base + if v < extra { 1 } else { 0 };
        out.push((start..start + n).collect());
        start += n;
    }
    out
}

/// The planner's surfaced notes: what it assumed, and what it
/// could not settle. Extracted from a fenced JSON block of the
/// form `{"assumptions": [...], "open_questions": [...]}` in the
/// planner's output (see `extract_plan_notes`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanNotes {
    #[serde(default)]
    pub assumptions: Vec<String>,
    #[serde(default)]
    pub open_questions: Vec<String>,
}

/// Extract the planner's assumptions / open questions from its
/// output. Same contract as `extract_swarm_plan`: advisory —
/// malformed notes are ignored, never an error. (An ignored
/// open question cannot block the build, which is why the
/// planner prompt asks for the block in exactly this shape.)
pub fn extract_plan_notes(text: &str) -> PlanNotes {
    let mut candidates: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```json") {
        let after = &rest[start + "```json".len()..];
        match after.find("```") {
            Some(end) => {
                candidates.push(after[..end].trim().to_string());
                rest = &after[end + 3..];
            }
            None => break,
        }
    }
    for c in candidates {
        if !c.contains("\"assumptions\"") && !c.contains("\"open_questions\"") {
            continue;
        }
        if let Ok(notes) = serde_json::from_str::<PlanNotes>(&c) {
            return notes;
        }
    }
    PlanNotes::default()
}

/// Extract a [`SwarmPlan`] from planner output text. Looks for a
/// fenced ```` ```json ```` block first, then for any `{...}` span,
/// and returns the first candidate that parses as a swarm plan
/// AND validates (≥1 track, ≥1 verifier). Returns `None` when the
/// text carries no usable plan — the caller then runs the plain
/// single-executor build. Planner prose is advisory: a malformed
/// or invalid plan in it is ignored, never an error.
pub fn extract_swarm_plan(text: &str) -> Option<SwarmPlan> {
    let mut candidates: Vec<String> = Vec::new();
    // Fenced json blocks.
    let mut rest = text;
    while let Some(start) = rest.find("```json") {
        let after = &rest[start + "```json".len()..];
        match after.find("```") {
            Some(end) => {
                candidates.push(after[..end].trim().to_string());
                rest = &after[end + 3..];
            }
            None => break,
        }
    }
    // Any balanced {...} span containing "tracks".
    if let Some(start) = text.find('{') {
        if let Some(end) = text.rfind('}') {
            if end > start {
                candidates.push(text[start..=end].to_string());
            }
        }
    }
    for c in candidates {
        if !c.contains("\"tracks\"") {
            continue;
        }
        if let Ok(plan) = serde_json::from_str::<SwarmPlan>(&c) {
            if plan.validate().is_ok() {
                return Some(plan);
            }
        }
    }
    None
}

// ------------------------------------------------------------------- phases

/// The code-mode phase gates: spec → plan → build → test → review →
/// ship. A run moves through them in order; it cannot skip ahead,
/// and it cannot reach Ship without Test + Review evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Spec,
    Plan,
    Build,
    Test,
    Review,
    Ship,
}

impl Phase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Phase::Spec => "spec",
            Phase::Plan => "plan",
            Phase::Build => "build",
            Phase::Test => "test",
            Phase::Review => "review",
            Phase::Ship => "ship",
        }
    }

    pub fn order(&self) -> usize {
        match self {
            Phase::Spec => 0,
            Phase::Plan => 1,
            Phase::Build => 2,
            Phase::Test => 3,
            Phase::Review => 4,
            Phase::Ship => 5,
        }
    }

    pub fn next(&self) -> Option<Phase> {
        match self {
            Phase::Spec => Some(Phase::Plan),
            Phase::Plan => Some(Phase::Build),
            Phase::Build => Some(Phase::Test),
            Phase::Test => Some(Phase::Review),
            Phase::Review => Some(Phase::Ship),
            Phase::Ship => None,
        }
    }
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The evidence a phase transition is judged on.
///
/// - `verify_passed`: the Test phase's honest checks passed
///   (`oah verify`, with the revert-test discipline behind it).
/// - `critic_passed`: the Review phase's critic/verifier verdict —
///   `Some(true)` is a pass, `Some(false)` a block, `None` means no
///   critic ran at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PhaseEvidence {
    pub verify_passed: bool,
    pub critic_passed: Option<bool>,
}

/// Can the run advance from `from` to `to` with this evidence?
///
/// Rules: phases advance one step at a time, in order — no skipping,
/// no going back, no advancing past Ship. Reaching Ship additionally
/// requires Test evidence (`verify_passed`) *and* Review evidence
/// (`critic_passed == Some(true)`): a run whose checks never passed,
/// or whose critic never ran, cannot ship.
pub fn can_advance(from: Phase, to: Phase, evidence: &PhaseEvidence) -> Result<()> {
    if Some(to) != from.next() {
        return Err(anyhow!(
            "cannot advance from phase '{from}' to '{to}': phases advance one step at a time in order (spec → plan → build → test → review → ship)"
        ));
    }
    if to == Phase::Ship {
        if !evidence.verify_passed {
            return Err(anyhow!(
                "cannot reach ship: Test evidence is missing — verify has not passed"
            ));
        }
        match evidence.critic_passed {
            Some(true) => {}
            Some(false) => {
                return Err(anyhow!(
                    "cannot reach ship: the critic/verifier blocked the change (VERDICT: BLOCK)"
                ))
            }
            None => {
                return Err(anyhow!(
                    "cannot reach ship: Review evidence is missing — no critic/verifier verdict ran"
                ))
            }
        }
    }
    Ok(())
}

// -------------------------------------------------------------- tool policy

/// Which tools each phase may use. Selection is a policy decision,
/// not a model preference — the phase decides, the model chooses
/// within it.
pub struct ToolPolicy;

impl ToolPolicy {
    /// Tools offered to the model in this phase.
    pub fn allowed_tools(phase: Phase) -> &'static [&'static str] {
        match phase {
            // Read-only: look, don't touch.
            Phase::Spec | Phase::Plan | Phase::Review => &["read", "grep", "glob", "ls"],
            // Build adds the mutating tools (plus `task` for subagents).
            Phase::Build => &["read", "grep", "glob", "ls", "write", "edit", "bash", "task"],
            // Test runs commands and reads results, but does not edit.
            Phase::Test => &["read", "grep", "glob", "ls", "bash"],
            // Ship offers no tools: anything ship-shaped (push, deploy)
            // goes through the human-only gate, never the model alone.
            Phase::Ship => &[],
        }
    }

    pub fn is_allowed(phase: Phase, tool_name: &str) -> bool {
        Self::allowed_tools(phase).contains(&tool_name)
    }

    /// Fail when `tool_name` is not offered in `phase`.
    pub fn check(phase: Phase, tool_name: &str) -> Result<()> {
        if Self::is_allowed(phase, tool_name) {
            Ok(())
        } else {
            Err(anyhow!(
                "tool '{tool_name}' is not allowed in phase '{phase}' (allowed: {})",
                Self::allowed_tools(phase).join(", ")
            ))
        }
    }
}

/// All tools the harness can offer, for policy enforcement in the CLI:
/// anything in this list but not in `allowed_tools(phase)` is blocked
/// for that phase.
pub const ALL_TOOLS: &[&str] = &["bash", "read", "write", "edit", "grep", "glob", "ls", "task"];

// --------------------------------------------------------------- checkpoint

/// Written before every compaction (and at each phase boundary):
/// the goal, owned paths, interfaces, test results, and the next
/// unfinished action — so a compacted session can still answer
/// "where were we?" without re-reading everything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub goal: String,
    #[serde(default)]
    pub owned_paths: Vec<String>,
    #[serde(default)]
    pub interfaces: Vec<String>,
    #[serde(default)]
    pub test_results: Vec<String>,
    pub next_action: String,
}

impl Checkpoint {
    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn from_json(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text)?)
    }
}

// ------------------------------------------------- built-in demo (layer 0)

/// The built-in demo script (Layer 0 of "one model out of the box"):
/// the scripted fake provider plays one read + one bash + finish.
/// It exercises the loop, tools, tracing and evals with no account
/// and no model skill — results obtained with it say nothing about
/// model skill. Used when no provider is configured anywhere and no
/// credential source exists for the default provider.
pub const DEMO_SCRIPT_JSON: &str = r#"[
  {"text": "Planning: reading the workspace layout first.", "tool_calls": [{"name": "read", "input": {"path": "README.md"}}], "input_tokens": 50, "output_tokens": 20},
  {"text": "Building: checking the workspace.", "tool_calls": [{"name": "bash", "input": {"argv": ["echo", "orchestrator demo ok"]}}], "input_tokens": 60, "output_tokens": 20},
  {"text": "VERDICT: PASS — demo task complete.", "tool_calls": [], "input_tokens": 40, "output_tokens": 20}
]"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn full_contract() -> BuildContract {
        BuildContract {
            result: "Add a health endpoint.".to_string(),
            inputs: vec!["src/main.rs".to_string()],
            constraints: vec!["No new dependencies.".to_string()],
            ownership: vec![("src/main.rs".to_string(), "executor".to_string())],
            proof: vec!["cargo test".to_string()],
            assumptions: vec![],
            open_questions: vec![],
            testing_decisions: vec![],
            out_of_scope: vec![],
            testing_decisions_present: false,
            out_of_scope_present: false,
        }
    }

    #[test]
    fn contract_validate_accepts_full() {
        assert!(full_contract().validate().is_ok());
    }

    #[test]
    fn contract_validate_names_every_missing_part() {
        let c = BuildContract {
            result: String::new(),
            inputs: vec![],
            constraints: vec![],
            ownership: vec![],
            proof: vec![],
            assumptions: vec![],
            open_questions: vec![],
            testing_decisions: vec![],
            out_of_scope: vec![],
            testing_decisions_present: false,
            out_of_scope_present: false,
        };
        let err = c.validate().unwrap_err().to_string();
        for part in ["result", "inputs", "constraints", "ownership", "proof"] {
            assert!(err.contains(part), "missing {part} in: {err}");
        }
        let partial = BuildContract {
            result: "x".into(),
            inputs: vec!["y".into()],
            constraints: vec![],
            ownership: vec![],
            proof: vec![],
            assumptions: vec![],
            open_questions: vec![],
            testing_decisions: vec![],
            out_of_scope: vec![],
            testing_decisions_present: false,
            out_of_scope_present: false,
        };
        let err = partial.validate().unwrap_err().to_string();
        let missing_list = err.split(" (all five").next().unwrap();
        assert!(missing_list.contains("constraints"));
        assert!(missing_list.contains("ownership"));
        assert!(missing_list.contains("proof"));
        assert!(!missing_list.contains("result"));
        assert!(!missing_list.contains("inputs"));
    }

    #[test]
    fn contract_parse_markdown_roundtrip() {
        let md = full_contract().to_markdown();
        let parsed = BuildContract::parse(&md).unwrap();
        assert_eq!(parsed, full_contract());
        assert!(parsed.validate().is_ok());
    }

    #[test]
    fn contract_parse_json() {
        let json = full_contract().to_json().unwrap();
        let parsed = BuildContract::parse(&json).unwrap();
        // The JSON carries the (empty) testing_decisions /
        // out_of_scope keys, so the parsed contract records
        // those sections as present-and-explicitly-empty.
        let mut expected = full_contract();
        expected.testing_decisions_present = true;
        expected.out_of_scope_present = true;
        assert_eq!(parsed, expected);
    }

    #[test]
    fn plan_notes_extraction() {
        let text = "Plan prose.\n\n```json\n{\"tracks\": [{\"name\": \"a\", \"task\": \"t\", \"owned_files\": [], \"done_criteria\": \"d\"}], \"verifiers\": 1}\n```\n\n```json\n{\"assumptions\": [\"API is v2\"], \"open_questions\": [\"Which region?\"]}\n```\n";
        let notes = extract_plan_notes(text);
        assert_eq!(notes.assumptions, vec!["API is v2".to_string()]);
        assert_eq!(notes.open_questions, vec!["Which region?".to_string()]);
        // No notes block: empty, not an error.
        assert_eq!(extract_plan_notes("just prose"), PlanNotes::default());
    }

    #[test]
    fn contract_spec_sections_require_spec_rule() {
        // No require_spec: anything goes.
        assert!(full_contract().validate_spec_sections(false).is_ok());
        // require_spec with absent sections: both named.
        let err = full_contract()
            .validate_spec_sections(true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("testing decisions"), "{err}");
        assert!(err.contains("out of scope"), "{err}");
        // Markdown: sections present with real items pass;
        // a "(none)" item counts as explicitly empty.
        let text = "## Result\nx\n\n## Inputs\ny\n\n## Constraints\nz\n\n## Ownership\n- a.rs: exec\n\n## Proof\n- cargo test\n\n## Testing decisions\n- (none)\n\n## Out of scope\n- Windows support\n";
        let c = BuildContract::parse(text).unwrap();
        assert!(c.testing_decisions_present && c.out_of_scope_present);
        assert!(c.validate_spec_sections(true).is_ok());
        assert_eq!(c.out_of_scope, vec!["Windows support".to_string()]);
        // A heading with nothing under it is NOT explicitly empty.
        let text2 = "## Result\nx\n\n## Inputs\ny\n\n## Constraints\nz\n\n## Ownership\n- a.rs: exec\n\n## Proof\n- cargo test\n\n## Testing decisions\n\n## Out of scope\n- (none)\n";
        let c2 = BuildContract::parse(text2).unwrap();
        let err = c2.validate_spec_sections(true).unwrap_err().to_string();
        assert!(err.contains("testing decisions"), "{err}");
        assert!(!err.contains("out of scope"), "{err}");
        // Assumptions and open questions parse too.
        let text3 = "## Result\nx\n\n## Inputs\ny\n\n## Constraints\nz\n\n## Ownership\n- a.rs: exec\n\n## Proof\n- t\n\n## Assumptions\n- The API is v2\n\n## Open questions\n- Which region?\n";
        let c3 = BuildContract::parse(text3).unwrap();
        assert_eq!(c3.assumptions, vec!["The API is v2".to_string()]);
        assert_eq!(c3.open_questions, vec!["Which region?".to_string()]);
        // Roundtrip through to_markdown keeps the new sections.
        let md = c3.to_markdown();
        let c4 = BuildContract::parse(&md).unwrap();
        assert_eq!(c4.assumptions, c3.assumptions);
        assert_eq!(c4.open_questions, c3.open_questions);
    }

    #[test]
    fn contract_parse_markdown_variants() {
        let text = "# Build contract\n\n1. Result:\nAdd a health endpoint.\n\n## INPUTS\n- src/main.rs\n- src/tools.rs\n\n## Constraints\n* No new dependencies.\n\n## Ownership\n- src/main.rs -> executor\n- src/tools.rs: executor\n\n## Proof\n- cargo test\n- oah verify\n";
        let parsed = BuildContract::parse(text).unwrap();
        assert_eq!(parsed.result, "Add a health endpoint.");
        assert_eq!(parsed.inputs.len(), 2);
        assert_eq!(parsed.constraints, vec!["No new dependencies."]);
        assert_eq!(
            parsed.ownership,
            vec![
                ("src/main.rs".to_string(), "executor".to_string()),
                ("src/tools.rs".to_string(), "executor".to_string()),
            ]
        );
        assert_eq!(parsed.proof.len(), 2);
        assert!(parsed.validate().is_ok());
    }

    #[test]
    fn contract_parse_rejects_lines_outside_sections() {
        let err = BuildContract::parse("stray line with no heading").unwrap_err();
        assert!(err.to_string().contains("outside any section"));
    }

    #[test]
    fn contract_parse_rejects_bad_ownership() {
        let text = "## Result\nx\n\n## Inputs\ny\n\n## Constraints\nz\n\n## Ownership\n- src/main.rs\n\n## Proof\n- cargo test\n";
        assert!(BuildContract::parse(text).is_err());
    }

    #[test]
    fn swarm_ratio_rules() {
        let ok = SwarmPlan {
            tracks: vec![
                Track { name: "a".into(), task: "t".into(), owned_files: vec![], done_criteria: "d".into(), blocked_by: vec![], human_only: false },
                Track { name: "b".into(), task: "t".into(), owned_files: vec![], done_criteria: "d".into(), blocked_by: vec![], human_only: false },
                Track { name: "c".into(), task: "t".into(), owned_files: vec![], done_criteria: "d".into(), blocked_by: vec![], human_only: false },
            ],
            verifiers: 1,
        };
        assert_eq!(ok.verifier_count(), 1);
        assert_eq!(ok.worker_count(), 3);
        assert!(ok.validate().is_ok());
        assert!(ok.ratio_warning().is_none());

        let none = SwarmPlan { tracks: ok.tracks.clone(), verifiers: 0 };
        assert!(none.validate().is_err());
        assert!(none.validate().unwrap_err().to_string().contains("0 verifiers"));

        let thin = SwarmPlan { tracks: (0..8).map(|i| Track { name: format!("t{i}"), task: "t".into(), owned_files: vec![], done_criteria: "d".into(), blocked_by: vec![], human_only: false }).collect(), verifiers: 1 };
        assert!(thin.validate().is_ok());
        assert!(thin.ratio_warning().unwrap().contains("add verifiers"));

        let idle = SwarmPlan { tracks: ok.tracks[..1].to_vec(), verifiers: 1 };
        assert!(idle.validate().is_ok());
        assert!(idle.ratio_warning().unwrap().contains("idle"));

        let empty = SwarmPlan { tracks: vec![], verifiers: 1 };
        assert!(empty.validate().is_err());
    }

    fn track(name: &str, blocked_by: &[&str]) -> Track {
        Track {
            name: name.into(),
            task: "t".into(),
            owned_files: vec![],
            done_criteria: "d".into(),
            blocked_by: blocked_by.iter().map(|s| s.to_string()).collect(),
            human_only: false,
        }
    }

    #[test]
    fn frontier_ready_blocked_and_cycles() {
        let plan = SwarmPlan {
            tracks: vec![
                track("a", &[]),
                track("b", &["a"]),
                track("c", &["a", "b"]),
                track("d", &[]),
            ],
            verifiers: 1,
        };
        assert!(plan.validate().is_ok());
        let done: std::collections::HashSet<String> = ["d".to_string()].into_iter().collect();
        let ready: Vec<String> = plan
            .ready_indices(&done)
            .into_iter()
            .map(|i| plan.tracks[i].name.clone())
            .collect();
        assert_eq!(ready, vec!["a".to_string()]);
        let report = plan.frontier_report(
            &done,
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
        );
        assert_eq!(report.completed, vec!["d".to_string()]);
        assert_eq!(report.blocked.len(), 2);
        assert!(report.render().contains("waiting on a"));

        // Unknown blocker, self-block, duplicate names, and cycles
        // are all plan errors.
        let bad = SwarmPlan { tracks: vec![track("x", &["ghost"])], verifiers: 1 };
        assert!(bad.validate().unwrap_err().to_string().contains("unknown track"));
        let selfish = SwarmPlan { tracks: vec![track("x", &["x"])], verifiers: 1 };
        assert!(selfish.validate().is_err());
        let cyclic = SwarmPlan {
            tracks: vec![track("x", &["y"]), track("y", &["x"])],
            verifiers: 1,
        };
        assert!(cyclic.validate().unwrap_err().to_string().contains("cycle"));
        let dup = SwarmPlan { tracks: vec![track("x", &[]), track("x", &[])], verifiers: 1 };
        assert!(dup.validate().is_err());

        // A declared human-only track is never on the frontier,
        // and its dependent stays blocked on it.
        let mut human = track("provision", &[]);
        human.human_only = true;
        let plan2 = SwarmPlan {
            tracks: vec![human, track("use-it", &["provision"])],
            verifiers: 1,
        };
        assert!(plan2.ready_indices(&std::collections::HashSet::new()).is_empty());
        let report = plan2.frontier_report(
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
            &["provision".to_string()].into_iter().collect(),
        );
        assert_eq!(report.human_blocked, vec!["provision".to_string()]);
        assert_eq!(report.blocked.len(), 1);
    }

    fn plan_with(workers: usize, verifiers: usize) -> SwarmPlan {
        SwarmPlan {
            tracks: (0..workers)
                .map(|i| Track {
                    name: format!("t{i}"),
                    task: "do it".into(),
                    owned_files: vec![],
                    done_criteria: "done".into(),
                    blocked_by: vec![],
                    human_only: false,
                })
                .collect(),
            verifiers,
        }
    }

    #[test]
    fn verifier_assignment_chunks_workers() {
        // 4 workers, 1 verifier: it reviews all four.
        assert_eq!(assign_verifiers(&plan_with(4, 1)), vec![vec![0, 1, 2, 3]]);
        // 4 workers, 2 verifiers: two each.
        assert_eq!(
            assign_verifiers(&plan_with(4, 2)),
            vec![vec![0, 1], vec![2, 3]]
        );
        // 5 workers, 2 verifiers: 3 + 2 (earlier verifier takes the extra).
        assert_eq!(
            assign_verifiers(&plan_with(5, 2)),
            vec![vec![0, 1, 2], vec![3, 4]]
        );
        // 7 workers, 3 verifiers: 3 + 2 + 2.
        assert_eq!(
            assign_verifiers(&plan_with(7, 3)),
            vec![vec![0, 1, 2], vec![3, 4], vec![5, 6]]
        );
        // Every worker is assigned exactly once.
        let flat: Vec<usize> = assign_verifiers(&plan_with(9, 4))
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(flat, (0..9).collect::<Vec<_>>());
    }

    #[test]
    fn swarm_plan_extraction_from_planner_text() {
        let plan_json = r#"{"tracks": [{"name": "api", "task": "add endpoint", "owned_files": ["src/api.rs"], "done_criteria": "tests pass"}, {"name": "docs", "task": "write docs", "owned_files": [], "done_criteria": "docs exist"}], "verifiers": 1}"#;
        // Fenced block in prose.
        let text = format!("Here is the plan.\n\n```json\n{plan_json}\n```\n\nProceeding.");
        let plan = extract_swarm_plan(&text).unwrap();
        assert_eq!(plan.worker_count(), 2);
        assert_eq!(plan.tracks[0].name, "api");
        // Bare JSON object.
        let plan = extract_swarm_plan(plan_json).unwrap();
        assert_eq!(plan.verifier_count(), 1);
        // No plan in the text: None, not an error.
        assert!(extract_swarm_plan("just prose, no json at all").is_none());
        assert!(extract_swarm_plan("{\"unrelated\": true}").is_none());
        // A plan that fails validation (0 verifiers) is not usable.
        let bad = r#"{"tracks": [{"name": "a", "task": "t", "done_criteria": "d"}], "verifiers": 0}"#;
        assert!(extract_swarm_plan(bad).is_none());
        // Malformed JSON is ignored.
        assert!(extract_swarm_plan("```json\n{\"tracks\": [}\n```").is_none());
    }

    #[test]
    fn phase_transitions_follow_the_order() {
        let ev = PhaseEvidence { verify_passed: true, critic_passed: Some(true) };
        assert!(can_advance(Phase::Spec, Phase::Plan, &PhaseEvidence::default()).is_ok());
        assert!(can_advance(Phase::Plan, Phase::Build, &PhaseEvidence::default()).is_ok());
        assert!(can_advance(Phase::Build, Phase::Test, &PhaseEvidence::default()).is_ok());
        assert!(can_advance(Phase::Test, Phase::Review, &PhaseEvidence::default()).is_ok());
        assert!(can_advance(Phase::Review, Phase::Ship, &ev).is_ok());
        // Skipping, going back, and advancing past Ship all fail.
        assert!(can_advance(Phase::Spec, Phase::Build, &ev).is_err());
        assert!(can_advance(Phase::Build, Phase::Plan, &ev).is_err());
        assert!(can_advance(Phase::Ship, Phase::Ship, &ev).is_err());
        assert!(can_advance(Phase::Review, Phase::Review, &ev).is_err());
    }

    #[test]
    fn ship_gate_needs_test_and_review_evidence() {
        let no_evidence = PhaseEvidence::default();
        let err = can_advance(Phase::Review, Phase::Ship, &no_evidence).unwrap_err();
        assert!(err.to_string().contains("verify"), "{err}");

        let verify_only = PhaseEvidence { verify_passed: true, critic_passed: None };
        let err = can_advance(Phase::Review, Phase::Ship, &verify_only).unwrap_err();
        assert!(err.to_string().contains("critic"), "{err}");

        let blocked = PhaseEvidence { verify_passed: true, critic_passed: Some(false) };
        let err = can_advance(Phase::Review, Phase::Ship, &blocked).unwrap_err();
        assert!(err.to_string().contains("BLOCK"), "{err}");
    }

    #[test]
    fn tool_policy_by_phase() {
        // Plan and Review are read-only.
        for phase in [Phase::Spec, Phase::Plan, Phase::Review] {
            assert_eq!(ToolPolicy::allowed_tools(phase), &["read", "grep", "glob", "ls"]);
            assert!(ToolPolicy::check(phase, "read").is_ok());
            assert!(ToolPolicy::check(phase, "write").is_err());
            assert!(ToolPolicy::check(phase, "bash").is_err());
            assert!(ToolPolicy::check(phase, "edit").is_err());
        }
        // Build adds write/edit/bash.
        assert!(ToolPolicy::check(Phase::Build, "write").is_ok());
        assert!(ToolPolicy::check(Phase::Build, "edit").is_ok());
        assert!(ToolPolicy::check(Phase::Build, "bash").is_ok());
        assert!(ToolPolicy::check(Phase::Build, "read").is_ok());
        // Test runs commands but does not edit.
        assert!(ToolPolicy::check(Phase::Test, "bash").is_ok());
        assert!(ToolPolicy::check(Phase::Test, "write").is_err());
        assert!(ToolPolicy::check(Phase::Test, "edit").is_err());
        // Ship offers no tools at all.
        assert!(ToolPolicy::allowed_tools(Phase::Ship).is_empty());
        assert!(ToolPolicy::check(Phase::Ship, "bash").is_err());
        assert!(ToolPolicy::check(Phase::Ship, "read").is_err());
    }

    #[test]
    fn roles_resolve_and_enforce_cross_family() {
        // Different-family verifier resolves cleanly.
        let v = RoleConfig::new("openai", "gpt-5");
        let roles = resolve_roles("anthropic", "claude-sonnet-4-5", Some(&v), false).unwrap();
        assert_eq!(roles.planner.model, "claude-sonnet-4-5");
        assert_eq!(roles.verifier.model, "gpt-5");
        assert!(roles.warnings.is_empty());

        // Same-family verifier is rejected without the override...
        let same = RoleConfig::new("anthropic", "claude-opus-4-5");
        assert!(resolve_roles("anthropic", "claude-sonnet-4-5", Some(&same), false).is_err());
        // ...and allowed with it, with an advisory-only warning.
        let roles = resolve_roles("anthropic", "claude-sonnet-4-5", Some(&same), true).unwrap();
        assert_eq!(roles.warnings.len(), 1);
        assert!(roles.warnings[0].contains("advisory-only"));

        // No verifier given + no override = error (unverified runs must opt in).
        assert!(resolve_roles("anthropic", "claude-sonnet-4-5", None, false).is_err());
        let roles = resolve_roles("anthropic", "claude-sonnet-4-5", None, true).unwrap();
        assert_eq!(roles.verifier, roles.planner);
        assert!(!roles.warnings.is_empty());
    }

    #[test]
    fn pinned_roles_override_defaults() {
        let pins = RolePins {
            planner: Some(RoleConfig::new("anthropic", "claude-opus-4-5")),
            executor: Some(RoleConfig::new("anthropic", "claude-sonnet-4-5")),
            verifier: Some(RoleConfig::new("openai", "gpt-5")),
            critic: None,
        };
        let roles =
            resolve_roles_pinned("openai", "gpt-5-mini", &pins, false).unwrap();
        assert_eq!(roles.planner.model, "claude-opus-4-5");
        assert_eq!(roles.executor.model, "claude-sonnet-4-5");
        assert_eq!(roles.verifier.model, "gpt-5");
        assert!(roles.critic.is_none());
        assert!(roles.warnings.is_empty());

        // No pins: exactly the old resolve_roles behaviour —
        // verifier defaults to the builder and is refused without
        // the single-model override.
        let pins = RolePins::default();
        assert!(resolve_roles_pinned("anthropic", "claude-sonnet-4-5", &pins, false).is_err());
        let roles =
            resolve_roles_pinned("anthropic", "claude-sonnet-4-5", &pins, true).unwrap();
        assert_eq!(roles.verifier, roles.executor);
        assert_eq!(roles.warnings.len(), 1);
    }

    #[test]
    fn pinned_verifier_is_checked_against_the_pinned_executor() {
        // Default is anthropic, but the executor is pinned to
        // openai — an openai verifier must be refused even though
        // it differs from the *default* family.
        let pins = RolePins {
            planner: None,
            executor: Some(RoleConfig::new("openai", "gpt-5")),
            verifier: Some(RoleConfig::new("openai", "gpt-5-mini")),
            critic: None,
        };
        let err = resolve_roles_pinned("anthropic", "claude-sonnet-4-5", &pins, false)
            .unwrap_err();
        assert!(err.to_string().contains("verifier"), "{err}");
        // Under the explicit override it resolves, advisory-only.
        let roles = resolve_roles_pinned("anthropic", "claude-sonnet-4-5", &pins, true).unwrap();
        assert!(roles.warnings[0].contains("advisory-only"));
    }

    #[test]
    fn pinned_critic_must_differ_from_executor_and_planner() {
        // Critic matches the PLANNER family (executor differs):
        // refused — the critic must be independent of both.
        let pins = RolePins {
            planner: Some(RoleConfig::new("anthropic", "claude-opus-4-5")),
            executor: Some(RoleConfig::new("openai", "gpt-5")),
            verifier: Some(RoleConfig::new("google", "gemini-2.5-pro")),
            critic: Some(RoleConfig::new("anthropic", "claude-sonnet-4-5")),
        };
        let err = resolve_roles_pinned("anthropic", "claude-haiku-4-5", &pins, false)
            .unwrap_err();
        assert!(err.to_string().contains("critic"), "{err}");
        assert!(err.to_string().contains("planner"), "{err}");

        // Critic matches the EXECUTOR family (planner differs):
        // refused too.
        let pins = RolePins {
            critic: Some(RoleConfig::new("openai", "gpt-5-mini")),
            ..pins.clone()
        };
        let err = resolve_roles_pinned("anthropic", "claude-haiku-4-5", &pins, false)
            .unwrap_err();
        assert!(err.to_string().contains("critic"), "{err}");
        assert!(err.to_string().contains("executor"), "{err}");

        // A critic from a third family resolves cleanly and is
        // carried on the resolved roles.
        let pins = RolePins {
            critic: Some(RoleConfig::new("google", "gemini-2.5-pro")),
            ..pins.clone()
        };
        // Verifier must also differ from the executor (openai):
        // google works for both slots.
        let roles = resolve_roles_pinned("anthropic", "claude-haiku-4-5", &pins, false).unwrap();
        assert_eq!(roles.critic.unwrap().model, "gemini-2.5-pro");
        assert!(roles.warnings.is_empty());
    }

    #[test]
    fn checkpoint_json_roundtrip() {
        let cp = Checkpoint {
            goal: "Add a health endpoint.".to_string(),
            owned_paths: vec!["src/main.rs".to_string()],
            interfaces: vec!["GET /health".to_string()],
            test_results: vec!["cargo test: pass".to_string()],
            next_action: "Run oah verify, then ship.".to_string(),
        };
        let json = cp.to_json().unwrap();
        let back = Checkpoint::from_json(&json).unwrap();
        assert_eq!(back, cp);
        assert!(json.contains("next_action"));
    }

    #[test]
    fn demo_script_is_one_read_one_bash_one_finish() {
        let steps: Vec<crate::providers::fake::ScriptStep> =
            serde_json::from_str(DEMO_SCRIPT_JSON).unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].tool_calls.len(), 1);
        assert_eq!(steps[0].tool_calls[0].name, "read");
        assert_eq!(steps[1].tool_calls.len(), 1);
        assert_eq!(steps[1].tool_calls[0].name, "bash");
        assert!(steps[2].tool_calls.is_empty());
        assert!(steps[2].text.as_deref().unwrap().contains("PASS"));
    }
}
