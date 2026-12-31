//! The agent loop: model → tool calls → results → repeat, with the
//! harness-engineering controls built in rather than bolted on:
//!
//! - **Attempt limits**: a hard cap on steps.
//! - **Circuit breaker**: stops after N consecutive failing steps, or
//!   when the *same* failure signature occurs N times in a run. A
//!   degenerate-output breaker also stops the run when the same tool
//!   call (same name, same input) returns the identical output N
//!   times in a row, success or failure — the loop is going in
//!   circles and further turns only burn budget.
//! - **Budgets**: per-run token and cost caps that stop the loop.
//! - **Context compaction**: when the context passes a configurable
//!   cap, older messages are replaced by a deterministic extractive
//!   summary (files touched, commands run, tools used). The
//!   accounting counts an incoming prompt's estimated size before
//!   the step it arrived for, so a large prompt on a long
//!   conversation compacts preventively instead of overflowing
//!   first. Subagents get
//!   a smaller cap than the parent. A compaction governor stops the
//!   run when compactions keep happening with no novel tool call
//!   between them — compaction discarding what the next step needs,
//!   the re-read triggering another compaction, and so on.
//! - **Spec gate**: a run can refuse to start without a spec.
//! - **Cross-family critic**: an optional second-model review whose
//!   configuration is rejected when builder and critic share a model
//!   family.
//! - **Subagents**: the model can call the `task` tool to spawn a
//!   child run with its own caps; the child's trace nests in the
//!   parent's trace.
//! - Every step is recorded in an OpenAgentEval-compatible trace and,
//!   optionally, a JSONL session file.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::economics::{
    limit_reached, DelegationEntry, DelegationLog, ProjectedStep, QueryBudget, SpendEntry,
    SpendLedger, StepKind,
};
use crate::hooks::HookRunner;
use crate::humanwait::{
    classify_human_block, HumanBlock, HumanWaitPrompter, WaitDecision, MAX_WAIT_ATTEMPTS,
};
use crate::memory::{recall_for_task, MemoryStore};
use crate::orchestrator::Checkpoint;
use crate::provider::Provider;
use crate::session::{SessionEvent, SessionWriter};
use crate::skills::SKILL_TOOL_NAME;
use crate::team::{Delivery, MessageKind, Team, TeamMessage};
use crate::tools::{
    Approval, ApprovalRequest, ApprovalWriteScope, ToolContext, ToolOutput, ToolRegistry,
};
use crate::trace::{Span, Trace, TraceBuilder};
use crate::types::*;

/// How context compaction summarizes the dropped middle of the
/// conversation (`[compaction] mode` in `oah.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompactionMode {
    /// Deterministic extractive summary (tools used, files
    /// touched, commands run). The default; costs nothing and
    /// cannot hallucinate.
    #[default]
    Extractive,
    /// The run's own model writes the summary, under a hard
    /// output-token cap, and the call is ledgered like any other.
    /// A failed, errored, or empty summary call falls back to
    /// extractive for that compaction — recorded, never silent.
    Model,
}

/// The compaction governor: stops a run whose compactions have
/// stopped producing novelty. Compaction can discard exactly the
/// file or result the next step needs; the model re-reads it, the
/// context passes the cap again, compaction discards it again —
/// and the loop forwards tokens without getting anywhere. The
/// governor counts compactions since the last externally visible
/// progress, where progress is a *novel* tool call: a tool name +
/// input combination never seen in this run. A novel call resets
/// the counter; a repeat call (the re-read of the same file with
/// the same arguments) does not. Past the limit the run stops and
/// reports instead of compacting again.
///
/// Honest limit: signature novelty is a proxy for progress, not
/// progress itself. A novel-but-useless call resets the counter,
/// and a genuinely productive repeat (re-running a test after an
/// edit elsewhere) does not. The limit is small and the stop is
/// reported, so a false trip costs a restart with a clearer
/// picture, not silent work.
///
/// A limit of 0 disables the governor entirely: nothing is
/// tracked and it never trips.
#[derive(Debug, Clone)]
pub struct CompactionGovernor {
    limit: usize,
    seen: HashSet<String>,
    compactions_since_progress: usize,
}

impl CompactionGovernor {
    pub fn new(limit: usize) -> Self {
        CompactionGovernor {
            limit,
            seen: HashSet::new(),
            compactions_since_progress: 0,
        }
    }

    /// The configured limit (0 = disabled).
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Compactions recorded since the last novel tool call.
    pub fn compactions_since_progress(&self) -> usize {
        self.compactions_since_progress
    }

    /// Record a tool call as it executes. Returns true when the
    /// call is novel (its signature was never seen in this run),
    /// which resets the compaction counter; a repeat returns
    /// false and leaves the counter where it was.
    pub fn record_tool_call(&mut self, name: &str, input: &Value) -> bool {
        if self.limit == 0 {
            return false;
        }
        let signature = format!("{name}\0{}", canonical_json(input));
        if self.seen.insert(signature) {
            self.compactions_since_progress = 0;
            true
        } else {
            false
        }
    }

    /// Record a compaction that dropped messages. Increments the
    /// counter and returns true when the limit is reached and
    /// the run should stop. Never trips when disabled.
    pub fn record_compaction(&mut self) -> bool {
        if self.limit == 0 {
            return false;
        }
        self.compactions_since_progress += 1;
        self.compactions_since_progress >= self.limit
    }
}

/// The degenerate-output breaker: stops a run that keeps making
/// the identical tool call and getting the identical result back.
/// The same-failure breaker only sees failures, and only by their
/// first output line; a model stuck re-reading the same file,
/// re-running the same passing command, or polling something that
/// never changes sails past it and burns turns until the step cap.
/// This breaker counts *consecutive* repeats of one signature —
/// tool name + canonical input + output + error flag — success or
/// failure. Any different call, or the same call returning
/// different output (legitimate polling of a changing value),
/// resets the count to one. Different inputs that happen to return
/// the same output never accumulate: the input is part of the
/// signature.
///
/// Only the signature's SHA-256 hash is kept, never the input or
/// output content, and the trip record carries the tool name, the
/// count, and a short hash prefix — enough to correlate with the
/// trace spans, which already hold the call itself, without
/// echoing content into events or stop reasons.
///
/// Honest limit: identical output is a proxy for no progress, not
/// proof of it. A deliberate wait loop (poll until a value flips)
/// trips this breaker if the value stays put for the whole limit;
/// raise the limit or set it to 0 for such runs. A limit of 0
/// disables the breaker entirely: nothing is tracked and it never
/// trips, restoring the pre-breaker behaviour exactly.
#[derive(Debug, Clone)]
pub struct DegenerateOutputBreaker {
    limit: usize,
    last_signature_hash: Option<String>,
    consecutive: usize,
}

/// One trip of the [`DegenerateOutputBreaker`]: counts, the tool
/// name, and a hash prefix only — never input or output content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DegenerateOutputTrip {
    pub tool: String,
    pub consecutive: usize,
    pub limit: usize,
    pub signature_hash_prefix: String,
    pub is_error: bool,
}

impl DegenerateOutputBreaker {
    pub fn new(limit: usize) -> Self {
        DegenerateOutputBreaker {
            limit,
            last_signature_hash: None,
            consecutive: 0,
        }
    }

    /// The configured limit (0 = disabled).
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Consecutive repeats of the current signature so far.
    pub fn consecutive(&self) -> usize {
        self.consecutive
    }

    /// Record one executed tool call and its (redacted) output.
    /// Returns the trip record when this call reaches the limit
    /// of consecutive identical signatures; `None` otherwise,
    /// and always `None` when disabled.
    pub fn record(
        &mut self,
        name: &str,
        input: &Value,
        output: &str,
        is_error: bool,
    ) -> Option<DegenerateOutputTrip> {
        if self.limit == 0 {
            return None;
        }
        let signature = format!(
            "{name}\0{}\0{}\0{output}",
            canonical_json(input),
            if is_error { "error" } else { "ok" }
        );
        let hash = crate::agentfiles::sha256_hex(signature.as_bytes());
        if self.last_signature_hash.as_deref() == Some(hash.as_str()) {
            self.consecutive += 1;
        } else {
            self.last_signature_hash = Some(hash.clone());
            self.consecutive = 1;
        }
        if self.consecutive >= self.limit {
            Some(DegenerateOutputTrip {
                tool: name.to_string(),
                consecutive: self.consecutive,
                limit: self.limit,
                signature_hash_prefix: hash.chars().take(12).collect(),
                is_error,
            })
        } else {
            None
        }
    }
}

/// The numbers behind one compaction decision, split so the
/// incoming prompt is visible in the accounting instead of
/// arriving uncounted. A large new prompt on top of a long
/// conversation can push a turn past the cap before the
/// post-step check (which reads the provider's usage for the
/// step just sent) ever sees it — the overflow then surfaces as
/// a provider error to recover from, instead of a compaction
/// that could have prevented it. So before a step whose prompt
/// just arrived, the decision counts existing conversation and
/// incoming prompt separately and compacts preventively when
/// their sum crosses the threshold.
///
/// Counts only, never content: this struct is recorded in the
/// `pre_compaction` event and the compaction span meta, and it
/// must never carry prompt text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactionAccounting {
    /// Estimated tokens of the conversation before the incoming
    /// prompt (for the post-step check: the context size the
    /// provider reported, or the estimate).
    pub existing_tokens: u64,
    /// Estimated tokens of the prompt that just arrived for this
    /// turn/step. Zero when no prompt arrived (the post-step
    /// check, or a step with nothing new incoming).
    pub incoming_prompt_tokens: u64,
    /// The context cap the threshold applies to (the subagent
    /// cap at depth > 0).
    pub cap_tokens: u64,
    /// Compact when the counted total exceeds cap * threshold.
    pub threshold: f64,
    /// True when this accounting drove a preventive, pre-step
    /// compaction (the incoming prompt was counted before the
    /// model call); false for the post-step check.
    pub preventive: bool,
}

impl CompactionAccounting {
    pub fn new(
        existing_tokens: u64,
        incoming_prompt_tokens: u64,
        cap_tokens: u64,
        threshold: f64,
        preventive: bool,
    ) -> Self {
        CompactionAccounting {
            existing_tokens,
            incoming_prompt_tokens,
            cap_tokens,
            threshold,
            preventive,
        }
    }

    /// Everything the next model call would carry, as counted.
    pub fn total_tokens(&self) -> u64 {
        self.existing_tokens
            .saturating_add(self.incoming_prompt_tokens)
    }

    /// The token count past which compaction fires.
    pub fn threshold_tokens(&self) -> f64 {
        self.cap_tokens as f64 * self.threshold
    }

    /// Whether the counted total crosses the threshold. With no
    /// incoming prompt this is exactly the pre-existing
    /// post-step rule; a small incoming prompt that keeps the
    /// total under the threshold changes nothing.
    pub fn should_compact(&self) -> bool {
        self.total_tokens() as f64 > self.threshold_tokens()
    }

    /// Counts-only JSON for the trace/event record. The
    /// `incoming_prompt_counted` flag states plainly whether an
    /// incoming prompt's size was part of this decision.
    pub fn to_json(&self) -> Value {
        json!({
            "existing_tokens": self.existing_tokens,
            "incoming_prompt_tokens": self.incoming_prompt_tokens,
            "incoming_prompt_counted": self.preventive,
            "total_tokens": self.total_tokens(),
            "cap_tokens": self.cap_tokens,
            "threshold_tokens": self.threshold_tokens(),
            "preventive": self.preventive,
        })
    }
}

/// Canonical JSON for tool-call signatures: object keys sorted
/// recursively, so the same input written with keys in a
/// different order is the same signature. (Whether `serde_json`
/// itself preserves insertion order depends on a cargo feature;
/// the governor must not.)
fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json(&map[*k])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

#[derive(Clone)]
pub struct CriticConfig {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    /// When true, a critic VERDICT: BLOCK fails the run.
    pub blocking: bool,
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub max_steps: usize,
    pub max_consecutive_errors: usize,
    pub max_same_failure: usize,
    /// Degenerate-output breaker (`max_same_output` in
    /// `oah.toml`): stop the run after this many *consecutive*
    /// identical tool calls returning identical output (same
    /// tool name, same input, same output and error flag),
    /// success or failure. A different call or a changed output
    /// resets the count, so polling a changing value never
    /// trips it. Default 3. 0 disables the breaker, restoring
    /// the pre-breaker behaviour exactly.
    pub max_same_output: usize,
    pub token_budget: Option<u64>,
    pub cost_budget_usd: Option<f64>,
    pub context_cap_tokens: u64,
    /// Compact when context exceeds cap * threshold.
    pub compact_threshold: f64,
    pub keep_recent_messages: usize,
    /// Compaction strategy (see [`CompactionMode`]). Default
    /// extractive — exactly the pre-existing behaviour.
    pub compaction_mode: CompactionMode,
    /// Hard output-token cap for a model-written compaction
    /// summary call (`[compaction] summary_max_tokens`).
    pub compaction_summary_max_tokens: u32,
    /// Compaction governor (`[compaction] max_without_progress`):
    /// stop the run after this many compactions with no novel
    /// tool call (a tool name + input combination never seen in
    /// this run) since the last one — the loop where compaction
    /// discards what the next step needs, the re-read triggers
    /// another compaction, and tokens keep forwarding without
    /// progress. Default 3. 0 disables the governor, restoring
    /// the pre-governor behaviour exactly.
    pub max_compactions_without_progress: usize,
    pub subagent_context_cap_tokens: u64,
    pub subagent_max_steps: usize,
    pub max_subagent_depth: usize,
    pub enable_subagents: bool,
    pub stream: bool,
    pub max_tokens: u32,
    pub system_prompt: Option<String>,
    /// The cheap skills listing (name + one-line description per
    /// skill, from `skills::SkillCatalog::listing`), appended to
    /// the system prompt. Full skill bodies are NOT here — the
    /// model loads them on demand with the `skill` tool.
    pub skills_prompt: Option<String>,
    /// The names of the skills available to this agent (the same
    /// set the listing above describes). Kept separately so
    /// records that must name the skills (team provisioning) do
    /// not have to parse the rendered listing.
    pub skills_available: Vec<String>,
    /// The rendered project-instructions section (AGENTS.md /
    /// CLAUDE.md / GEMINI.md, from `discover::instructions_section`),
    /// appended to the system prompt after the skills listing.
    pub instructions_prompt: Option<String>,
    /// The instruction file's name (`AGENTS.md`, …), recorded in
    /// the trace meta as `instructions_file`.
    pub instructions_source: Option<String>,
    /// The rendered "Lessons from past runs" section (established
    /// lessons only, from `lessons::LessonStore`), appended to the
    /// system prompt after the project instructions.
    pub lessons_prompt: Option<String>,
    /// When set, only these tool names are offered to the model
    /// (phase tool policy, orchestrator slice). None = all tools.
    pub tool_allowlist: Option<Vec<String>>,
    /// Prompt profile (see `lean.rs`): `Standard` assembles the
    /// system prompt from the parts below; `Lean` replaces the
    /// assembly with one short descriptive prompt. Set by
    /// `[prompt] profile` / `--lean`. Default `Standard`.
    pub prompt_profile: crate::lean::PromptProfile,
    /// Bash-only mode (see `lean.rs`): the model is offered the
    /// `bash` tool and nothing else (setup pairs this with a
    /// `tool_allowlist` of exactly `["bash"]`), and the loop
    /// refuses any other tool call — everything else is done
    /// through the shell. The gate, sandbox and write-scope
    /// protections are untouched. Set by `[tools] mode =
    /// "bash-only"` / `--bash-only`. Default off.
    pub bash_only: bool,
    /// The session scratchpad file (see `scratchpad.rs`): when
    /// set, its contents ride in the system prompt at every step
    /// and the model can rewrite them with the `scratchpad` tool.
    /// The path is derived from the session file by the caller, so
    /// a resumed session finds its notes. Subagents never inherit
    /// it. Default `None` (no scratchpad).
    pub scratchpad: Option<PathBuf>,
    /// Model-managed context (see `selfcontext.rs`): when true,
    /// every step's system prompt carries a one-line context
    /// meter and the model is offered the `prune_context` tool
    /// to drop stale tool-result contents itself, instead of
    /// waiting for threshold compaction. Set by `[context]
    /// self_manage` / `--self-manage`. Subagents never inherit
    /// it. Default off.
    pub self_manage_context: bool,
    /// The session tool-output index file (see `toolindex.rs`):
    /// when set, the loop appends every tool result to the index
    /// and offers the `search_outputs` tool so the model can find
    /// earlier outputs instead of re-running commands. The path
    /// is derived from the session file by the caller. Subagents
    /// never inherit it. Default `None` (no index).
    pub tool_index: Option<PathBuf>,
    /// Plan mode: explore read-only and produce a plan; every
    /// non-read-only tool call is refused by the loop itself (not
    /// merely unoffered), and the system prompt asks for a plan.
    /// Set by `oah run --plan` / chat `/plan`.
    pub plan_mode: bool,
    pub spec: Option<String>,
    pub require_spec: bool,
    /// Model routing: after this many *consecutive provider
    /// errors*, the loop switches to the agent's fallback model for
    /// the rest of the run (see `Agent::fallback`). 0 = routing
    /// disabled (the default; behaviour is then exactly the
    /// pre-routing behaviour). Tool errors never count.
    pub escalate_after_failures: usize,
    /// `--single-model`: builder and critic/verifier share a model
    /// family. The critic is then advisory-only, not an independent
    /// check; runs must print a visible warning (see main.rs).
    pub single_model: bool,
    /// A model decision made by the CALLER before this run starts
    /// (chat per-turn routing, a `/model` manual pin, or a parent
    /// agent routing a subagent's subtask). When set, the run
    /// records it instead of deciding itself, and the caller is
    /// responsible for having pointed the agent at the pick. `None`
    /// (the default) = the run decides from `Agent::router` when a
    /// pool is attached, or records no decision at all.
    pub model_decision: Option<crate::router::ModelDecision>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        AgentConfig {
            max_steps: 50,
            max_consecutive_errors: 3,
            max_same_failure: 3,
            max_same_output: 3,
            token_budget: None,
            cost_budget_usd: None,
            context_cap_tokens: 200_000,
            compact_threshold: 0.8,
            keep_recent_messages: 6,
            compaction_mode: CompactionMode::Extractive,
            compaction_summary_max_tokens: 1024,
            max_compactions_without_progress: 3,
            subagent_context_cap_tokens: 100_000,
            subagent_max_steps: 20,
            max_subagent_depth: 1,
            enable_subagents: true,
            stream: false,
            max_tokens: 4096,
            system_prompt: None,
            skills_prompt: None,
            skills_available: Vec::new(),
            instructions_prompt: None,
            instructions_source: None,
            lessons_prompt: None,
            tool_allowlist: None,
            prompt_profile: crate::lean::PromptProfile::Standard,
            bash_only: false,
            scratchpad: None,
            self_manage_context: false,
            tool_index: None,
            plan_mode: false,
            spec: None,
            require_spec: false,
            escalate_after_failures: 0,
            single_model: false,
            model_decision: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStop {
    Completed,
    MaxSteps,
    CircuitBreaker(String),
    TokenBudget,
    CostBudget,
    CriticBlocked(String),
    ProviderError(String),
    /// The provider answered successfully but stopped for a
    /// reason that does not vouch for the response — an
    /// unrecognized stop reason, or the output-token limit —
    /// while still carrying tool calls. Those calls were
    /// refused, none executed: a response that did not finish
    /// cleanly may carry partial or invalid tool input, and
    /// executing it would act on input nobody validated.
    /// Carries the refusal explanation (stop reason, refused
    /// tool names, count — never tool input contents).
    ProviderStop(String),
    /// Stopped by a team stop message (agent teams): the run ended
    /// at a step boundary because the lead, a teammate, or the user
    /// asked this agent to stop.
    Stopped,
    /// Paused on a human action (see `humanwait.rs`): a step is
    /// blocked on something only a human can do outside the
    /// harness — an interactive sign-in — and no human was at
    /// this terminal to do it (run / loop / orchestrate mode),
    /// or the human's retries kept hitting the same block. NOT
    /// a failure: the session records the blocked step, and a
    /// resume retries it once the human has acted. Carries the
    /// human instructions (what the human should run).
    WaitingHuman(String),
}

impl AgentStop {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentStop::Completed => "completed",
            AgentStop::MaxSteps => "max_steps",
            AgentStop::CircuitBreaker(_) => "circuit_breaker",
            AgentStop::TokenBudget => "token_budget",
            AgentStop::CostBudget => "cost_budget",
            AgentStop::CriticBlocked(_) => "critic_blocked",
            AgentStop::ProviderError(_) => "provider_error",
            AgentStop::ProviderStop(_) => "provider_stop",
            AgentStop::Stopped => "stopped",
            AgentStop::WaitingHuman(_) => crate::humanwait::WAITING_HUMAN_STATUS,
        }
    }
    pub fn trace_status(&self) -> &'static str {
        match self {
            AgentStop::Completed => "completed",
            AgentStop::ProviderError(_)
            | AgentStop::ProviderStop(_)
            | AgentStop::CriticBlocked(_) => "failed",
            // A paused run is its own trace status, never folded
            // into "failed" or "incomplete": every downstream
            // record (artifacts meta.json, outcomes) inherits it.
            AgentStop::WaitingHuman(_) => crate::humanwait::WAITING_HUMAN_STATUS,
            _ => "incomplete",
        }
    }
    /// The human-readable detail carried by stops that have one —
    /// the provider's error text, the circuit-breaker trip reason, or
    /// the critic's block reason. Callers surface this to the user so
    /// a stop label is never the only explanation.
    pub fn detail(&self) -> Option<&str> {
        match self {
            AgentStop::CircuitBreaker(s)
            | AgentStop::CriticBlocked(s)
            | AgentStop::ProviderError(s)
            | AgentStop::ProviderStop(s)
            | AgentStop::WaitingHuman(s) => Some(s),
            _ => None,
        }
    }
}

/// One mid-run model switch (routing). Recorded in the session
/// file, in `trace.meta.model_switches`, and on the run outcome so
/// callers (chat) can keep later turns on the new model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSwitch {
    pub from_provider: String,
    pub from_model: String,
    pub to_provider: String,
    pub to_model: String,
    /// What triggered the switch: `"provider_errors"` (the
    /// consecutive-provider-error threshold was reached) or
    /// `"critic_rejected"` (the critic returned VERDICT: BLOCK).
    pub reason: String,
}

impl ModelSwitch {
    pub fn to_json(&self) -> Value {
        json!({
            "from_provider": self.from_provider,
            "from_model": self.from_model,
            "to_provider": self.to_provider,
            "to_model": self.to_model,
            "reason": self.reason,
        })
    }
}

/// Make a provider-supplied stop-reason string safe to record in
/// warnings, trace events, and stop details: control and
/// invisible formatting characters are dropped (they could
/// reorder or hide text in a log a human reads) and the result
/// is capped, so a hostile or broken provider cannot bloat the
/// record. Ordinary stop reasons pass through unchanged.
fn sanitize_stop_reason(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{00ad}'
                        | '\u{061c}'
                        | '\u{180e}'
                        | '\u{200b}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2060}'..='\u{2064}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{feff}'
                )
        })
        .take(120)
        .collect();
    if cleaned.is_empty() {
        "(empty)".to_string()
    } else {
        cleaned
    }
}

/// Record a model switch everywhere it must be visible: the
/// session file, the trace-meta switch list, a user-facing notice,
/// and the run's warnings. A switch is never silent.
fn record_model_switch(
    switch: &ModelSwitch,
    session: &mut Option<&mut SessionWriter>,
    events: &mut dyn EventSink,
    switches: &mut Vec<Value>,
    warnings: &mut Vec<String>,
) {
    switches.push(switch.to_json());
    if let Some(w) = session.as_deref_mut() {
        let _ = w.write_event(&SessionEvent::ModelSwitched {
            from_provider: switch.from_provider.clone(),
            from_model: switch.from_model.clone(),
            to_provider: switch.to_provider.clone(),
            to_model: switch.to_model.clone(),
            reason: switch.reason.clone(),
        });
    }
    events.notice(&format!(
        "model switched: {}/{} -> {}/{} ({})",
        switch.from_provider, switch.from_model, switch.to_provider, switch.to_model,
        switch.reason
    ));
    warnings.push(format!(
        "model switched to fallback {}/{} ({})",
        switch.to_provider, switch.to_model, switch.reason
    ));
}

#[derive(Debug)]
pub struct RunOutcome {
    pub final_text: String,
    pub stop: AgentStop,
    pub steps: usize,
    pub usage: Usage,
    /// Total cost, or None when any call's price was unknown.
    pub cost_usd: Option<f64>,
    /// Per-step spend ledger (token economics): the source of truth
    /// for spend; it must agree with `usage` / `cost_usd`.
    pub spend_ledger: SpendLedger,
    pub trace: Trace,
    pub critic_review: Option<String>,
    pub warnings: Vec<String>,
    pub compactions: usize,
    /// Set when routing switched this run to the fallback model.
    /// For a provider-error switch the run already continued on the
    /// fallback; for a critic rejection the run was over, and this
    /// tells the caller (chat) to use the fallback from the next
    /// turn on.
    pub model_switched: Option<ModelSwitch>,
    /// Model decisions recorded for this run (router picks and
    /// caller-seeded manual picks), mirroring
    /// `trace.meta.model_decisions`. Empty in manual mode.
    pub model_decisions: Vec<crate::router::ModelDecision>,
    /// The full conversation at the end of the run (for chat resume).
    pub messages: Vec<Message>,
    /// Subjects of tool calls the human-only gate denied during
    /// this run (e.g. `bash: git push origin main`), in the order
    /// first attempted, deduplicated. Empty when nothing was
    /// denied. Callers that retry work in cycles (`oah loop`) use
    /// this to stop instead of circling a gate only a human can
    /// open.
    pub human_only_blocks: Vec<String>,
    /// The step this run is paused on, when it stopped with
    /// `AgentStop::WaitingHuman`: the blocked command and the
    /// human action that unblocks it. Callers (CLI, `oah loop`,
    /// orchestrate) surface it so the pause is actionable, and
    /// the session file carries the same block for the resume.
    /// `None` for every other stop.
    pub human_wait: Option<HumanBlock>,
}

/// Live events for front ends (CLI printing). All methods default to
/// no-ops.
pub trait EventSink: Send {
    fn text_delta(&mut self, _s: &str) {}
    fn tool_call(&mut self, _name: &str, _input: &Value) {}
    fn tool_result(&mut self, _name: &str, _is_error: bool) {}
    fn notice(&mut self, _s: &str) {}
}

pub struct NullEvents;
impl EventSink for NullEvents {}

/// Tools usable in plan mode: read-only exploration plus the
/// `skill` tool (loading instructions changes nothing on disk).
pub const PLAN_MODE_TOOLS: &[&str] = &["read", "grep", "glob", "ls", "skill"];

/// The system-prompt note plan mode adds, whichever prompt
/// profile assembled the prompt.
pub const PLAN_MODE_NOTE: &str = "You are in PLAN MODE. Explore the workspace read-only and produce a concrete plan; do not attempt to change anything — write, edit, and shell tools are disabled and calls to them will be refused. End your turn with the plan: the goal restated, the files involved, the steps in order, the checks that will prove it worked, and any open questions for the human.";

const TASK_TOOL_NAME: &str = "task";

pub const TEAM_TOOL_NAME: &str = "team";
pub const CONTEXT_TOOL_NAME: &str = "context";

fn team_tool_def() -> ToolDef {
    ToolDef {
        name: TEAM_TOOL_NAME.to_string(),
        description: "Work with your agent team. Verbs: spawn (lead only: start a named agent on a task), message (note/follow_up/stop to an agent; a follow_up wakes an idle agent), ask (ask an agent a question and BLOCK for its reply), board (the shared task board: list/add/claim/complete/block), context (the shared blackboard: read/write/list), status (roster + board + blackboard summary), stop (stop an agent). Team agents are persistent: they keep their conversation and can be resumed with follow-ups and questions.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "verb": {"type": "string", "enum": ["spawn", "message", "ask", "board", "context", "status", "stop"], "description": "What to do."},
                "name": {"type": "string", "description": "Agent name (spawn: optional, auto-named agent-N; stop: required)."},
                "role": {"type": "string", "description": "spawn: the new agent's role/purpose."},
                "task": {"type": "string", "description": "spawn: the new agent's task."},
                "model": {"type": "string", "description": "spawn: optional '<provider>:<model>' pin for the new agent."},
                "to": {"type": "string", "description": "message/ask: recipient agent name."},
                "text": {"type": "string", "description": "message/ask: the message or question text."},
                "kind": {"type": "string", "enum": ["note", "follow_up", "stop"], "description": "message: kind (default note)."},
                "timeout_secs": {"type": "integer", "description": "ask: seconds to wait for the reply (default 120)."},
                "action": {"type": "string", "description": "board: list/add/claim/complete/block. context: read/write/list."},
                "id": {"type": "integer", "description": "board: task id (claim/complete/block)."},
                "title": {"type": "string", "description": "board add: task title."},
                "note": {"type": "string", "description": "board complete: result note. board block: reason."},
                "blocked_by": {"type": "string", "description": "board add: optional name of what this waits on."},
                "key": {"type": "string", "description": "context: blackboard key (read/write)."},
                "value": {"type": "string", "description": "context write: the note text."}
            },
            "required": ["verb"]
        }),
    }
}

fn context_tool_def() -> ToolDef {
    ToolDef {
        name: CONTEXT_TOOL_NAME.to_string(),
        description: "The team blackboard: shared notes every team member can read and write. Actions: write (key + value; last writer wins), read (key), list (digest of keys + first lines). When you finish your run, your final text is posted automatically as result:<your-name>.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["read", "write", "list"], "description": "What to do."},
                "key": {"type": "string", "description": "Blackboard key (read/write)."},
                "value": {"type": "string", "description": "write: the note text."}
            },
            "required": ["action"]
        }),
    }
}

fn task_tool_def() -> ToolDef {
    ToolDef {
        name: TASK_TOOL_NAME.to_string(),
        description: "Spawn a subagent to handle a self-contained sub-task and return its final answer. The subagent has its own smaller context and step budget. Use for independent research or implementation chunks.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "task": {"type": "string", "description": "The complete, self-contained task for the subagent."}
            },
            "required": ["task"]
        }),
    }
}

/// Validate the cross-family critic invariant: builder and critic must
/// be from different model families. Returns Err when they match and
/// the caller has not explicitly overridden the rule.
pub fn validate_critic(
    builder_provider: &str,
    builder_model: &str,
    critic_provider: &str,
    critic_model: &str,
    allow_same_family: bool,
) -> Result<()> {
    let bf = crate::spec::model_family(builder_provider, builder_model);
    let cf = crate::spec::model_family(critic_provider, critic_model);
    if bf == cf && !allow_same_family {
        return Err(anyhow!(
            "cross-family critic invariant violated: builder ({builder_provider}/{builder_model}) and critic ({critic_provider}/{critic_model}) are both family '{bf}'. Configure a critic from a different model family, or pass allow_same_family_critic to override explicitly."
        ));
    }
    Ok(())
}

pub struct Agent {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    pub tools: Arc<ToolRegistry>,
    pub tool_ctx: ToolContext,
    pub config: AgentConfig,
    pub critic: Option<CriticConfig>,
    pub depth: usize,
    /// Model routing fallback: (provider, model) to switch to when
    /// `config.escalate_after_failures` consecutive provider errors
    /// occur, or when the critic rejects the run's work. `None` =
    /// no fallback configured; routing is then inert.
    pub fallback: Option<(Arc<dyn Provider>, String)>,
    /// Auto-decision (model router): when a pool is attached, the
    /// run classifies its task and starts on the pool's pick
    /// instead of the configured model; subagent delegations are
    /// classified and routed per subtask. `None` (the default) =
    /// manual mode, exactly the pre-router behaviour. The
    /// failure-triggered `fallback` above still applies on top of a
    /// router pick.
    pub router: Option<crate::router::RouterPool>,
    /// Lifecycle event hooks (see `hooks.rs`): the loop emits
    /// events into the trace and fires the user's configured shell
    /// hooks for them. An empty runner (the default) still records
    /// the event spans; it just runs no commands.
    pub hooks: Arc<HookRunner>,
    /// Agent teams (see `team.rs`): the session's team, when
    /// `[team] enabled = true`. The lead and every member carry
    /// it (it powers the `team` / `context` tools); `None`
    /// (the default) = teams off, behaviour unchanged.
    pub team: Option<Arc<Team>>,
    /// Set only on team *member* agents: this agent's name and
    /// live inbox. The lead has `team` but no link — that is also
    /// how the loop knows who may spawn.
    pub team_link: Option<TeamLink>,
    /// The human-wait prompter (see `humanwait.rs`): consulted
    /// when a step blocks on an out-of-band human action. Only
    /// interactive fronts set it (chat). `None` — run, loop,
    /// orchestrate, team members — means no human is at this
    /// terminal, so a blocked step pauses the run as
    /// `waiting_human` instead of hanging on a prompt nobody
    /// will answer.
    pub human_wait: Option<Arc<dyn HumanWaitPrompter>>,
}

/// A team member's identity + live inbox, carried by its `Agent`.
/// Messages are delivered at step boundaries: the loop drains the
/// inbox before each model call.
pub struct TeamLink {
    pub name: String,
    pub team: Arc<Team>,
    pub inbox: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<TeamMessage>>>,
}

struct SinkAdapter<'a> {
    events: &'a mut dyn EventSink,
}

#[async_trait::async_trait]
impl StreamSink for SinkAdapter<'_> {
    async fn on_event(&mut self, event: StreamEvent) {
        if let StreamEvent::TextDelta(t) = event {
            self.events.text_delta(&t);
        }
    }
}

impl Agent {
    pub fn new(
        provider: Arc<dyn Provider>,
        model: impl Into<String>,
        tools: Arc<ToolRegistry>,
        config: AgentConfig,
    ) -> Self {
        Agent {
            provider,
            model: model.into(),
            tools,
            tool_ctx: ToolContext::default(),
            config,
            critic: None,
            depth: 0,
            fallback: None,
            router: None,
            hooks: Arc::new(HookRunner::default()),
            team: None,
            team_link: None,
            human_wait: None,
        }
    }

    /// The names of the tools this agent is actually offered —
    /// its effective allowlist (registry tools + loop-added tools,
    /// after any allowlist filtering). Used by records that must
    /// state the agent's scope (team provisioning).
    pub fn offered_tool_names(&self) -> Vec<String> {
        self.tool_defs().into_iter().map(|d| d.name).collect()
    }

    fn tool_defs(&self) -> Vec<ToolDef> {
        let mut defs = self.tools.defs();
        if self.config.enable_subagents && self.depth < self.config.max_subagent_depth {
            defs.push(task_tool_def());
        }
        // Agent teams: the lead and members get the team and
        // blackboard tools. Absent when teams are off — the defs
        // (and the tools' existence) are exactly as before.
        if self.team.is_some() {
            defs.push(team_tool_def());
            defs.push(context_tool_def());
        }
        // The session scratchpad tool (scratchpad.rs): offered
        // when a scratchpad is attached to this session. Pushed
        // before the allowlist filter below, so plan mode and
        // bash-only mode unoffer it like everything else — in
        // bash-only mode the model edits the file through the
        // shell instead, which the prompt section tells it.
        if self.config.scratchpad.is_some() {
            defs.push(crate::scratchpad::scratchpad_tool_def());
        }
        // The tool-output index search tool (toolindex.rs):
        // offered when an index is attached to this session, on
        // the same terms as the scratchpad tool.
        if self.config.tool_index.is_some() {
            defs.push(crate::toolindex::tool_index_tool_def());
        }
        // The prune tool (selfcontext.rs): offered when the model
        // manages its own context, on the same terms as the
        // scratchpad tool — pushed before the allowlist filter,
        // so plan mode and bash-only mode unoffer it (and the
        // loop refuses it there too; see the dispatch below).
        if self.config.self_manage_context {
            defs.push(crate::selfcontext::prune_tool_def());
        }
        // Phase tool policy (orchestrator slice): when an allowlist
        // is set, the model is only offered the allowed tools — a
        // planner never sees `write`, so it cannot waste a step on
        // a denial for it. The per-phase registry's human-only
        // denial stays as a second layer.
        if let Some(allowed) = &self.config.tool_allowlist {
            defs.retain(|d| allowed.iter().any(|a| a == &d.name));
        }
        defs
    }

    fn system_prompt(&self) -> Option<String> {
        // The scratchpad section is read fresh on every call —
        // and this is called at every step — so the model's own
        // edits to its working context land in the next request.
        let scratchpad = self
            .config
            .scratchpad
            .as_deref()
            .and_then(crate::scratchpad::render_section);
        // Lean profile (lean.rs): one short descriptive prompt
        // instead of the assembly below. A governing spec, the
        // scratchpad and the plan-mode note still ride along —
        // they are the user's own instructions for this run, not
        // harness scaffolding.
        if self.config.prompt_profile == crate::lean::PromptProfile::Lean {
            let mut parts = vec![crate::lean::LEAN_PROMPT.to_string()];
            if let Some(spec) = &self.config.spec {
                parts.push(format!(
                    "The following spec governs this task. Follow it; do not break what it says must not break.\n\n{spec}"
                ));
            }
            if let Some(section) = scratchpad {
                parts.push(section);
            }
            if self.config.plan_mode {
                parts.push(PLAN_MODE_NOTE.to_string());
            }
            return Some(parts.join("\n\n"));
        }
        let mut parts = Vec::new();
        if let Some(s) = &self.config.system_prompt {
            parts.push(s.clone());
        }
        if let Some(spec) = &self.config.spec {
            parts.push(format!(
                "The following spec governs this task. Follow it; do not break what it says must not break.\n\n{spec}"
            ));
        }
        if let Some(listing) = &self.config.skills_prompt {
            parts.push(format!(
                "Available skills. Each skill is a set of instructions for a kind of task. When a skill matches the task, load its full instructions with the `skill` tool before following it.\n\n{listing}"
            ));
        }
        if let Some(instructions) = &self.config.instructions_prompt {
            parts.push(instructions.clone());
        }
        if let Some(lessons) = &self.config.lessons_prompt {
            parts.push(lessons.clone());
        }
        if let Some(section) = scratchpad {
            parts.push(section);
        }
        if self.config.plan_mode {
            parts.push(PLAN_MODE_NOTE.to_string());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }

    pub async fn run(
        &self,
        task_id: &str,
        initial_messages: Vec<Message>,
        mut session: Option<&mut SessionWriter>,
        events: &mut dyn EventSink,
    ) -> Result<RunOutcome> {
        // Spec gate: refuse to start when a spec is required but absent.
        if self.config.require_spec
            && self
                .config
                .spec
                .as_deref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
        {
            return Err(anyhow!(
                "spec gate: this run requires a spec (require_spec is set) but none was provided. Write the spec first — what the change does, how you will know it works, what it must not break — then run again."
            ));
        }
        // Hook advisory accounting is per top-level run: reset it
        // here so each distinct hook warning shows once in this
        // run. Subagents and team members share the runner (and
        // this accounting) instead of resetting it mid-run, so
        // their repeats land in the top-level run's summary.
        // Repeats that fired after the previous run's summary —
        // a team member still running, a post-run event — come
        // back as carried lines and join this run's warnings
        // below, never silently dropped.
        let carried_hook_summaries = if self.depth == 0 {
            self.hooks.begin_run()
        } else {
            Vec::new()
        };
        let mut messages = initial_messages;
        let task_text = messages
            .iter()
            .find(|m| m.role == Role::User)
            .map(|m| m.text())
            .unwrap_or_default();
        // The prompt that just arrived for this turn: the
        // trailing user message, when there is one. Its size is
        // counted separately in the preventive compaction
        // accounting before the first step (see
        // CompactionAccounting); team inbox messages drained
        // before a step add to the count for that step. A run
        // resumed with no new prompt (trailing assistant
        // message) counts zero incoming and behaves exactly as
        // before.
        let mut incoming_prompt_messages = if messages
            .last()
            .map(|m| m.role == Role::User)
            .unwrap_or(false)
        {
            1
        } else {
            0
        };

        // Auto-decision (model router): decide which model STARTS
        // this run before anything is recorded, so the session
        // start, the trace, and the spend ledger all name the model
        // that actually ran. Three cases: the caller pre-decided
        // (chat per-turn routing, a /model pin, a parent routing a
        // subtask) — record their decision; a router pool is
        // attached — classify and pick here; neither — manual mode,
        // no decision is recorded and nothing changes.
        let mut start_provider = self.provider.clone();
        let mut start_model = self.model.clone();
        let mut model_decisions: Vec<crate::router::ModelDecision> = Vec::new();
        if let Some(md) = &self.config.model_decision {
            model_decisions.push(md.clone());
        } else if let Some(pool) = &self.router {
            if !pool.candidates.is_empty() {
                let prompt_tokens = crate::types::estimate_tokens(&messages);
                if let Some(decision) = crate::router::decide_with_outcomes(
                    &task_text,
                    prompt_tokens,
                    &pool.specs(),
                    pool.budget_per_task,
                    pool.outcomes.as_ref(),
                ) {
                    if let Some(p) =
                        pool.provider_for(&decision.chosen_provider, &decision.chosen_model)
                    {
                        start_provider = p;
                        start_model = decision.chosen_model.clone();
                    }
                    model_decisions.push(decision);
                }
            }
        }

        let mut builder = TraceBuilder::new(task_id, &start_model);
        builder.trace.meta["provider"] = json!(start_provider.id());
        builder.trace.meta["depth"] = json!(self.depth);
        // Single-model runs are recorded in the trace: a graded trace
        // must show the critic was same-family, not independent.
        builder.trace.meta["single_model"] = json!(self.config.single_model);
        if !model_decisions.is_empty() {
            builder.trace.meta["model_decisions"] = json!(model_decisions);
        }
        // Which project instruction file (if any) was loaded into
        // this run's system prompt — recorded so a graded trace
        // shows the run's instruction provenance.
        if let Some(src) = &self.config.instructions_source {
            builder.trace.meta["instructions_file"] = json!(src);
        }
        // The run's prompt/tool surface (lean.rs, scratchpad.rs):
        // recorded so a graded trace shows the shape the model
        // actually worked under, not the default shape.
        builder.trace.meta["prompt_profile"] = json!(match self.config.prompt_profile {
            crate::lean::PromptProfile::Standard => "standard",
            crate::lean::PromptProfile::Lean => "lean",
        });
        builder.trace.meta["bash_only"] = json!(self.config.bash_only);
        if self.config.scratchpad.is_some() {
            builder.trace.meta["scratchpad"] = json!(true);
        }
        if self.config.tool_index.is_some() {
            builder.trace.meta["tool_index"] = json!(true);
        }
        if self.config.self_manage_context {
            builder.trace.meta["self_manage_context"] = json!(true);
        }
        let mut total_usage = Usage::default();
        let mut total_cost: Option<f64> = Some(0.0);
        // Token economics: per-step ledger + the mechanical gate.
        // The ledger is the source of truth for spend; total_usage /
        // total_cost stay as the running accumulators and must agree
        // with ledger.totals() at the end of the run.
        let mut ledger = SpendLedger::new();
        let mut query_budget = QueryBudget::from_agent_config(&self.config);
        // The loop's own max_steps check owns the step cap; the gate
        // must not convert a finished final step into a budget stop.
        query_budget.max_steps = None;
        let mut subagents_spawned = 0usize;
        let mut warnings = carried_hook_summaries;
        if self.config.cost_budget_usd.is_some() {
            warnings.push(
                "a cost budget is set; it can only be enforced for models with known prices"
                    .to_string(),
            );
        }
        let mut steps = 0usize;
        let mut error_streak = 0usize;
        let mut failure_sigs: HashMap<String, usize> = HashMap::new();
        let mut compactions = 0usize;
        // Compaction governor: novel tool calls reset it, repeats
        // do not; past the limit a compaction stops the run
        // instead of forwarding more tokens into the same loop.
        let mut compaction_governor =
            CompactionGovernor::new(self.config.max_compactions_without_progress);
        // Degenerate-output breaker: consecutive identical tool
        // calls returning identical output (success or failure)
        // stop the run instead of burning turns to the step cap.
        let mut degenerate_breaker =
            DegenerateOutputBreaker::new(self.config.max_same_output);
        let mut stop = AgentStop::Completed;
        let mut final_text = String::new();
        // Subjects the human-only gate denied, first-attempt order
        // (see RunOutcome::human_only_blocks).
        let mut human_only_blocks: Vec<String> = Vec::new();
        // Human waits (see humanwait.rs): a step that ends the
        // run paused (or aborted by the human) records its stop
        // here, applied once the step's results are written —
        // and the block itself, carried on the outcome.
        let mut wait_stop: Option<AgentStop> = None;
        let mut human_wait_block: Option<HumanBlock> = None;
        // Model routing state: the active provider/model start as
        // the decided ones (the router pick, or the configured ones
        // in manual mode) and change only on a recorded switch.
        let mut active_provider = start_provider.clone();
        let mut active_model = start_model.clone();
        let mut provider_error_streak = 0usize;
        let mut model_switched: Option<ModelSwitch> = None;
        let mut model_switch_events: Vec<Value> = Vec::new();

        // Memory recall (design doc §9, paper §4): before planning,
        // query the memory store for this task and put the shortlist
        // in context. Failures rank first — they teach more. A missing
        // or unreadable store must never fail a run: recall is advisory.
        // Placed before the session write so the brief is persisted.
        if !task_text.trim().is_empty() {
            if let Ok(store) = MemoryStore::open() {
                // Standing context first: active constraints and
                // intentions coming due are served whether or not
                // they match the task text — a rule the task never
                // mentions is exactly the one a run can violate.
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                // Scope partition: the workspace directory name.
                // Global memories apply everywhere; another
                // project's scoped memories never steer this run.
                let scope = self
                    .tool_ctx
                    .cwd
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                let standing = store.standing_brief_scoped(now, 7.0, 8, scope.as_deref());
                if !standing.is_empty() {
                    let ids: Vec<&str> = standing.iter().map(|r| r.id.as_str()).collect();
                    builder.trace.meta["standing_memory_ids"] = json!(ids);
                    let brief = standing
                        .iter()
                        .map(|r| format!("- [{}] {}", r.kind.as_str(), r.summary))
                        .collect::<Vec<_>>()
                        .join("\n");
                    messages.insert(
                        1.min(messages.len()),
                        Message::user_text(format!(
                            "[standing memory — constraints that must hold and intentions coming due; honor constraints, surface due intentions]\n{brief}"
                        )),
                    );
                }
                let recalled = store.recall_for_task_scoped(&task_text, 5, scope.as_deref());
                if !recalled.is_empty() {
                    let ids: Vec<&str> =
                        recalled.iter().map(|h| h.record.id.as_str()).collect();
                    builder.trace.meta["memory_ids"] = json!(ids);
                    let brief = recalled
                        .iter()
                        .map(|h| {
                            format!(
                                "- [{} · score {:.2}] {} (run {}, verdict {:?})",
                                h.record.kind.as_str(),
                                h.score,
                                h.record.summary,
                                h.record.source_run,
                                h.record.verdict
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    messages.insert(
                        1.min(messages.len()),
                        Message::user_text(format!(
                            "[memory brief — relevant lessons from earlier runs; a rejected run is shown because its failure is instructive]\n{brief}"
                        )),
                    );
                }
            }
        }

        // Agent teams: the lead drains its team inbox before the
        // run starts, so notes/follow-ups/replies addressed to the
        // lead land in this run's context. Members have a link and
        // drain at step boundaries instead (below).
        if let (Some(team), None) = (&self.team, &self.team_link) {
            for m in team.lead_inbox_drain() {
                messages.push(Message::user_text(m.render()));
                // Incoming for the first step, counted with the
                // prompt in the preventive accounting.
                incoming_prompt_messages += 1;
            }
        }

        if let Some(w) = session.as_deref_mut() {
            let _ = w.write_event(&SessionEvent::SessionStart {
                session_id: task_id.to_string(),
                provider: start_provider.id().to_string(),
                model: start_model.clone(),
                started_at: builder.trace.started_at,
            });
            for m in &messages {
                let _ = w.write_event(&SessionEvent::Message { message: m.clone() });
            }
            for d in &model_decisions {
                let _ = w.write_event(&SessionEvent::ModelSelected { decision: d.clone() });
            }
        }
        for d in &model_decisions {
            events.notice(&d.notice_line());
        }

        // Lifecycle event: the run has started (hooks + trace span).
        self.emit_event(
            &mut builder,
            "run_started",
            json!({
                "task": task_text,
                "provider": start_provider.id(),
                "model": start_model.clone(),
                "depth": self.depth,
            }),
            &mut warnings,
            start_provider.id(),
            &start_model,
        );
        // Set once the run crosses 80% of a known cost budget.
        let mut budget_warned = false;

        loop {
            if steps >= self.config.max_steps {
                stop = AgentStop::MaxSteps;
                break;
            }
            steps += 1;
            // Agent teams: a member's inbox is drained at the step
            // boundary — notes, follow-ups, questions, and replies
            // land in the conversation before the next model call,
            // and a stop message ends the run here.
            if let Some(link) = &self.team_link {
                link.team.set_progress(&link.name, steps, "working");
                let (incoming, stop_req) = drain_team_inbox(link).await;
                for m in &incoming {
                    if m.kind == MessageKind::Ask {
                        if let Some(corr) = &m.correlation_id {
                            link.team.add_pending_ask(&link.name, corr, &m.from);
                        }
                    }
                    let rendered = Message::user_text(m.render());
                    messages.push(rendered.clone());
                    // Incoming for this step, counted in the
                    // preventive accounting below.
                    incoming_prompt_messages += 1;
                    if let Some(w) = session.as_deref_mut() {
                        let _ = w.write_event(&SessionEvent::Message {
                            message: rendered,
                        });
                    }
                }
                if stop_req {
                    stop = AgentStop::Stopped;
                    break;
                }
            }
            // Preventive compaction: when a prompt just arrived
            // for this turn/step, count its estimated size
            // alongside the existing conversation BEFORE the
            // model call. Without this, a large incoming prompt
            // on a long conversation goes out uncounted — the
            // post-step check only reads usage for a step
            // already sent — and the turn can overflow instead
            // of compacting first. No incoming prompt (or a
            // small one that keeps the total under the
            // threshold) changes nothing: the post-step check
            // remains the only compaction path, as before.
            if incoming_prompt_messages > 0 {
                let incoming_count = incoming_prompt_messages.min(messages.len());
                let split = messages.len() - incoming_count;
                let cap = if self.depth > 0 {
                    self.config.subagent_context_cap_tokens
                } else {
                    self.config.context_cap_tokens
                };
                let accounting = CompactionAccounting::new(
                    crate::types::estimate_tokens(&messages[..split]),
                    crate::types::estimate_tokens(&messages[split..]),
                    cap,
                    self.config.compact_threshold,
                    true,
                );
                // The incoming prompt itself is never summarized
                // away: keep at least the incoming messages in
                // the recent tail, even when keep_recent is
                // configured smaller.
                let keep_recent = self.config.keep_recent_messages.max(incoming_count);
                if accounting.should_compact() && messages.len() > keep_recent + 2 {
                    let governor_tripped = self
                        .run_compaction(
                            &mut messages,
                            &accounting,
                            keep_recent,
                            &mut session,
                            &mut builder,
                            &mut warnings,
                            events,
                            &mut ledger,
                            &mut total_usage,
                            &mut total_cost,
                            &mut compactions,
                            &mut compaction_governor,
                            &active_provider,
                            &active_model,
                        )
                        .await;
                    if governor_tripped {
                        stop = AgentStop::CircuitBreaker(format!(
                            "compaction loop: {} compactions with no novel tool call since last progress — context keeps discarding what the next step needs",
                            compaction_governor.compactions_since_progress()
                        ));
                        break;
                    }
                }
                // Counted for this step; later steps start from
                // zero unless new messages arrive.
                incoming_prompt_messages = 0;
            }
            // Thinking level follows the task class (the recorded
            // decision's, or a fresh classification in manual
            // mode) and escalates to xhigh only after a recorded
            // model switch. Models that do not take the field
            // never see it (spec::thinking_level_for_model).
            let task_class = model_decisions
                .first()
                .map(|d| d.task_class)
                .unwrap_or_else(|| {
                    crate::router::classify(
                        &task_text,
                        crate::types::estimate_tokens(&messages),
                    )
                    .class
                });
            let thinking_level = crate::spec::thinking_level_for_model(
                &active_model,
                crate::router::thinking_level_for(task_class, model_switched.is_some()),
            )
            .map(|s| s.to_string());
            // Model-managed context (selfcontext.rs): the meter
            // is runtime data appended to the assembled prompt
            // each step — lean and standard profiles alike; it
            // is not part of either prompt's constant text. The
            // estimate covers the conversation plus the prompt
            // it rides on.
            let system = {
                let base = self.system_prompt();
                if self.config.self_manage_context {
                    let entries = crate::selfcontext::prunable_entries(
                        &messages,
                        self.config.keep_recent_messages,
                    );
                    let meter = crate::selfcontext::render_meter(&crate::selfcontext::Meter {
                        estimated_tokens: crate::types::estimate_tokens(&messages)
                            + base
                                .as_deref()
                                .map(crate::types::estimate_text_tokens)
                                .unwrap_or(0),
                        cap_tokens: self.config.context_cap_tokens,
                        step: steps,
                        cost_usd: total_cost,
                        prunable_entries: entries.len(),
                        prunable_chars: entries.iter().map(|e| e.chars).sum(),
                    });
                    Some(match base {
                        Some(base) => format!("{base}\n\n{meter}"),
                        None => meter,
                    })
                } else {
                    base
                }
            };
            let req = ChatRequest {
                model: active_model.clone(),
                system,
                messages: messages.clone(),
                tools: self.tool_defs(),
                max_tokens: self.config.max_tokens,
                temperature: None,
                thinking_level,
            };
            let started = std::time::Instant::now();
            let resp = if self.config.stream && active_provider.supports_streaming() {
                let mut adapter = SinkAdapter { events };
                active_provider.chat_stream(&req, &mut adapter).await
            } else {
                active_provider.chat(&req).await
            };
            let resp = match resp {
                Ok(r) => {
                    provider_error_streak = 0;
                    r
                }
                Err(e) => {
                    provider_error_streak += 1;
                    let mut span = Span::new("llm", "chat");
                    span.error = Some(e.to_string());
                    span.latency_ms = started.elapsed().as_secs_f64() * 1000.0;
                    // The request still metered: which model was
                    // asked, cost unknown (never $0-as-free).
                    span.meta = crate::trace::request_meta(
                        active_provider.id(),
                        &active_model,
                        None,
                    );
                    builder.push(span);
                    // The failed request is recorded in the
                    // session as a typed error — never as a
                    // neutral completion, and even when routing
                    // retries or switches models below: each
                    // failed attempt is a fact of the run.
                    if let Some(w) = session.as_deref_mut() {
                        let _ = w.write_event(&SessionEvent::request_error(
                            active_provider.id(),
                            &active_model,
                            "executor",
                            &e.to_string(),
                        ));
                    }
                    // Model routing: while routing is active
                    // (threshold set + fallback configured + not
                    // yet switched), a provider error is retried on
                    // the primary — errors only count "in a row" if
                    // the loop survives them. When the streak
                    // reaches the threshold, the loop switches to
                    // the fallback for the rest of the run. Tool
                    // errors never reach this path. With routing
                    // inactive, a provider error stops the run,
                    // exactly as before routing existed.
                    let routing_active = model_switched.is_none()
                        && self.config.escalate_after_failures > 0
                        && self.fallback.is_some();
                    if routing_active
                        && provider_error_streak < self.config.escalate_after_failures
                    {
                        warnings.push(format!(
                            "provider error {}/{} before fallback switch: {e}",
                            provider_error_streak, self.config.escalate_after_failures
                        ));
                        continue;
                    }
                    if routing_active {
                        let (fb_provider, fb_model) = self.fallback.clone().unwrap();
                        let switch = ModelSwitch {
                            from_provider: active_provider.id().to_string(),
                            from_model: active_model.clone(),
                            to_provider: fb_provider.id().to_string(),
                            to_model: fb_model.clone(),
                            reason: "provider_errors".to_string(),
                        };
                        record_model_switch(
                            &switch,
                            &mut session,
                            events,
                            &mut model_switch_events,
                            &mut warnings,
                        );
                        self.emit_event(
                            &mut builder,
                            "model_switched",
                            switch.to_json(),
                            &mut warnings,
                            fb_provider.id(),
                            &fb_model,
                        );
                        active_provider = fb_provider;
                        active_model = fb_model;
                        provider_error_streak = 0;
                        model_switched = Some(switch);
                        continue;
                    }
                    stop = AgentStop::ProviderError(e.to_string());
                    break;
                }
            };
            let latency = started.elapsed().as_secs_f64() * 1000.0;
            total_usage.add(&resp.usage);
            match (total_cost, resp.cost_usd) {
                (Some(acc), Some(c)) => total_cost = Some(acc + c),
                _ => total_cost = None,
            }
            // Record this step in the economics ledger. Kind is
            // Executor for the main loop; the critic call below
            // records StepKind::Critic, subagent runs record
            // StepKind::Subagent in the task-tool arm below.
            ledger.record(SpendEntry::new(
                active_provider.id(),
                &active_model,
                StepKind::Executor,
                &resp.usage,
                resp.cost_usd,
                latency,
            ));
            // Lifecycle event: crossing 80% of a *known* cost budget
            // warns once, before the budget actually stops the run.
            if !budget_warned {
                if let (Some(budget), Some(spent)) =
                    (self.config.cost_budget_usd, ledger.spent_usd())
                {
                    if budget > 0.0 && spent >= 0.8 * budget {
                        budget_warned = true;
                        self.emit_event(
                            &mut builder,
                            "budget_warning",
                            json!({
                                "spent_usd": spent,
                                "budget_usd": budget,
                                "fraction": spent / budget,
                            }),
                            &mut warnings,
                            active_provider.id(),
                            &active_model,
                        );
                    }
                }
            }
            let mut llm_span = Span::new("llm", "chat");
            llm_span.tokens_in = resp.usage.input_tokens;
            llm_span.tokens_out = resp.usage.output_tokens;
            llm_span.cost_usd = resp.cost_usd.unwrap_or(0.0);
            llm_span.latency_ms = latency;
            llm_span.meta = crate::trace::request_meta_usage(
                active_provider.id(),
                &active_model,
                resp.cost_usd,
                Some(&resp.usage),
            );
            if let Some(w) = session.as_deref_mut() {
                let _ = w.write_event(&SessionEvent::Usage {
                    provider: active_provider.id().to_string(),
                    model: active_model.clone(),
                    canonical_model: crate::spec::canonical_model_name(&active_model),
                    usage: resp.usage.clone(),
                    cost_usd: resp.cost_usd,
                    latency_ms: latency,
                    kind: "executor".to_string(),
                });
            }
            llm_span.outputs = json!({"text": resp.message.text()});
            builder.push(llm_span);

            messages.push(resp.message.clone());
            if let Some(w) = session.as_deref_mut() {
                let _ = w.write_event(&SessionEvent::Message {
                    message: resp.message.clone(),
                });
            }
            final_text = resp.message.text();

            let tool_uses = resp.message.tool_uses();

            // Stop-reason gate, before any tool runs and before
            // the budget checks: a successful response whose stop
            // reason is unrecognized, or that hit the output-token
            // limit, does not vouch for the tool calls it carries
            // — the input may be partial or may have failed a
            // provider-side check the harness cannot see. Refuse
            // every call in such a response and stop the run
            // honestly (never "completed"). `ToolUse` executes as
            // always, and so does `EndTurn` carrying tool blocks:
            // some providers report a normal finish alongside
            // complete tool calls (others already rewrite that
            // shape to `ToolUse` while parsing), so refusing it
            // would break working providers. Usage and cost for
            // the refused response were counted above and stay
            // counted — a billed refusal is a real cost line.
            if !tool_uses.is_empty() {
                let refused_reason = match &resp.stop_reason {
                    StopReason::Other(reason) => Some(sanitize_stop_reason(reason)),
                    StopReason::MaxTokens => Some("max_tokens".to_string()),
                    StopReason::EndTurn | StopReason::ToolUse => None,
                };
                if let Some(reason) = refused_reason {
                    let names: Vec<&str> =
                        tool_uses.iter().map(|(_, name, _)| name.as_str()).collect();
                    let cost_note = match resp.cost_usd {
                        Some(c) => {
                            format!("; the refused response still cost ${c:.4} and stays counted")
                        }
                        None => "; its usage stays counted".to_string(),
                    };
                    let msg = format!(
                        "provider stopped with stop_reason '{reason}' but returned {} tool call(s) ({}); refused to execute any of them — a response that did not finish cleanly may carry partial or invalid tool input{cost_note}",
                        tool_uses.len(),
                        names.join(", ")
                    );
                    warnings.push(msg.clone());
                    events.notice(&msg);
                    self.emit_event(
                        &mut builder,
                        "tool_calls_refused",
                        json!({
                            "stop_reason": reason,
                            "refused_tool_calls": tool_uses.len(),
                            "tools": names,
                            "cost_usd": resp.cost_usd,
                        }),
                        &mut warnings,
                        active_provider.id(),
                        &active_model,
                    );
                    stop = AgentStop::ProviderStop(msg);
                    break;
                }
            }

            // Budgets are checked before any tool runs.
            if let Some(budget) = self.config.token_budget {
                if total_usage.total() > budget {
                    stop = AgentStop::TokenBudget;
                    break;
                }
            }
            if let (Some(budget), Some(cost)) = (self.config.cost_budget_usd, total_cost) {
                if cost > budget {
                    stop = AgentStop::CostBudget;
                    break;
                }
            }

            if tool_uses.is_empty() {
                stop = AgentStop::Completed;
                break;
            }

            // Prospective gate (token economics §3): refuse the NEXT
            // step before any tool executes when its projected cost
            // would exceed the remaining budget. It runs only when
            // there are tool calls to make — a run that finished
            // needs no gate, and a completed final step must never
            // be converted into a budget stop.
            if query_budget.max_cost_usd.is_some() || query_budget.max_tokens.is_some() {
                let spawns_subagent =
                    tool_uses.iter().any(|(_, name, _)| name == TASK_TOOL_NAME)
                        && self.config.enable_subagents
                        && self.depth < self.config.max_subagent_depth;
                let mut projected = ProjectedStep::new(
                    active_provider.id(),
                    &active_model,
                    StepKind::Executor,
                );
                projected.estimated_input_tokens = crate::types::estimate_tokens(&messages);
                projected.estimated_output_tokens = self.config.max_tokens as u64;
                let (spent_usage, spent_cost) = ledger.totals();
                projected.tokens_spent_so_far = spent_usage.total();
                projected.cost_spent_so_far = spent_cost;
                projected.steps_so_far = steps;
                projected.subagents_so_far = subagents_spawned;
                projected.spawns_subagent = spawns_subagent;
                if let Err(e) = query_budget.check_before_step(&projected) {
                    // A gate refusal is a budget stop, not a crash:
                    // record it observably (see the spend-limit block
                    // before the critic) and break.
                    stop = if query_budget.max_cost_usd.is_some()
                        && (e.to_string().contains("cost budget")
                            || e.to_string().contains("unknown price"))
                    {
                        AgentStop::CostBudget
                    } else {
                        AgentStop::TokenBudget
                    };
                    warnings.push(format!("budget gate stopped the run: {e}"));
                    break;
                }
            }

            // Execute the step's tool calls.
            let mut results = Vec::new();
            let mut step_had_error = false;
            let mut step_had_success = false;
            for (id, name, input) in &tool_uses {
                events.tool_call(name, input);
                // Governor bookkeeping: a novel tool call is the
                // progress signal that resets the compaction
                // counter; a repeat (re-reading what compaction
                // discarded) is not.
                compaction_governor.record_tool_call(name, input);
                if let Some(link) = &self.team_link {
                    link.team
                        .set_progress(&link.name, steps, &format!("tool: {name}"));
                }
                let t0 = std::time::Instant::now();
                // Lifecycle event: pre_tool. A pre_tool hook exiting
                // with code 2 denies this call — the same semantics
                // as the human-only gate: the model sees a denial
                // result and the run continues.
                let pre = self.emit_event(
                    &mut builder,
                    "pre_tool",
                    json!({"tool": name, "input": input}),
                    &mut warnings,
                    active_provider.id(),
                    &active_model,
                );
                let (output, is_error, child_trace) = if pre.deny {
                    (
                        format!(
                            "tool call denied by a pre_tool hook: {}",
                            pre.deny_reason
                                .clone()
                                .unwrap_or_else(|| "denied".to_string())
                        ),
                        true,
                        None,
                    )
                } else if self.config.plan_mode && !PLAN_MODE_TOOLS.contains(&name.as_str()) {
                    // Plan mode is enforced here, in the loop, not
                    // just by unoffering the tools: a model that
                    // calls a mutating tool anyway gets a refusal,
                    // in interactive sessions too (where the
                    // registry's human-only layer would only ask).
                    (
                        format!(
                            "plan mode: the '{name}' tool is disabled. Explore read-only (read, grep, glob, ls) and finish with a plan; a human will approve it before any change is made."
                        ),
                        true,
                        None,
                    )
                } else if self.config.bash_only && name != "bash" {
                    // Bash-only mode is enforced here, in the
                    // loop, not just by unoffering the tools —
                    // the same reasoning as plan mode above: a
                    // hallucinated call to anything but the shell
                    // is refused, and the model is pointed at
                    // `bash` instead. The gate, sandbox and
                    // write-scope checks on the shell itself are
                    // unchanged; only the surface shrank.
                    (
                        format!(
                            "bash-only mode: the '{name}' tool is not available in this run. The shell is the only tool — do it with `bash`."
                        ),
                        true,
                        None,
                    )
                } else if name == TASK_TOOL_NAME
                    && self.config.enable_subagents
                    && self.depth < self.config.max_subagent_depth
                {
                    let sub_task = input
                        .get("task")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string();
                    match self
                        .run_delegated(task_id, &sub_task, "task tool delegation", events)
                        .await
                    {
                        Ok(delegated) => {
                            let (text, trace, child_usage, child_cost) = (
                                delegated.text,
                                delegated.trace,
                                delegated.usage,
                                delegated.cost_usd,
                            );
                            subagents_spawned += 1;
                            // Delegated spend belongs to this run's
                            // totals: the parent's ledger and usage
                            // both include it, so they stay in
                            // agreement (see the debug_assert below).
                            total_usage.add(&child_usage);
                            match (total_cost, child_cost) {
                                (Some(acc), Some(c)) => total_cost = Some(acc + c),
                                _ => total_cost = None,
                            }
                            // Delegated spend is attributed to the
                            // model that actually ran the child —
                            // its trace's provider/model — not the
                            // parent's, so spend-by-model stays true
                            // under routing. Identical to the old
                            // attribution when nothing was routed.
                            let sub_provider = trace
                                .meta
                                .get("provider")
                                .and_then(|v| v.as_str())
                                .unwrap_or_else(|| self.provider.id())
                                .to_string();
                            ledger.record(SpendEntry::new(
                                &sub_provider,
                                &trace.model,
                                StepKind::Subagent,
                                &child_usage,
                                child_cost,
                                0.0, // child latency is inside its own spans
                            ));
                            (text, false, Some(trace))
                        }
                        Err(e) => {
                            // run_delegated already wrote the
                            // failure entry to the delegation log.
                            subagents_spawned += 1;
                            (format!("subagent failed: {e}"), true, None)
                        }
                    }
                } else if name == TEAM_TOOL_NAME && self.team.is_some() {
                    // Agent teams: executed by the loop (like the
                    // `task` tool) because verbs spawn agents and
                    // block on replies — but gated and budgeted
                    // exactly like a registry tool.
                    let out = self.exec_team_tool(input).await;
                    (
                        crate::tools::cap_result(&out.content, self.tools.result_max_chars),
                        out.is_error,
                        None,
                    )
                } else if name == CONTEXT_TOOL_NAME && self.team.is_some() {
                    let out = self.exec_context_tool(input);
                    (
                        crate::tools::cap_result(&out.content, self.tools.result_max_chars),
                        out.is_error,
                        None,
                    )
                } else if name == crate::scratchpad::SCRATCHPAD_TOOL_NAME
                    && self.config.scratchpad.is_some()
                {
                    // The session scratchpad (scratchpad.rs):
                    // executed by the loop, like the team tools,
                    // because the file belongs to the session, not
                    // the workspace registry.
                    let out = self.exec_scratchpad_tool(input);
                    (
                        crate::tools::cap_result(&out.content, self.tools.result_max_chars),
                        out.is_error,
                        None,
                    )
                } else if name == crate::toolindex::TOOL_INDEX_TOOL_NAME
                    && self.config.tool_index.is_some()
                {
                    // The tool-output index (toolindex.rs):
                    // executed by the loop, like the scratchpad,
                    // because the store belongs to the session,
                    // not the workspace registry. Its own results
                    // are not indexed (see the recording below).
                    let out = self.exec_tool_index_tool(input);
                    (
                        crate::tools::cap_result(&out.content, self.tools.result_max_chars),
                        out.is_error,
                        None,
                    )
                } else if name == crate::selfcontext::PRUNE_TOOL_NAME
                    && self.config.self_manage_context
                {
                    // Model-managed context (selfcontext.rs):
                    // executed by the loop against the live
                    // conversation — `drop` replaces stale
                    // tool-result contents in place, so the next
                    // request is smaller. Plan mode and bash-only
                    // mode refuse it above, like every other
                    // non-shell / mutating tool.
                    let out = crate::selfcontext::execute(
                        &mut messages,
                        self.config.keep_recent_messages,
                        input,
                    );
                    (
                        crate::tools::cap_result(&out.content, self.tools.result_max_chars),
                        out.is_error,
                        None,
                    )
                } else {
                    let out = self.tools.execute(&self.tool_ctx, name, input).await;
                    // Human waits: a registry result that is
                    // really a blocked-on-a-human step (an
                    // interactive sign-in wall) is resolved here
                    // — paused, prompted, retried, or skipped —
                    // before the model ever sees it as a result.
                    let (content, is_error) = self
                        .resolve_human_block(
                            name,
                            input,
                            out,
                            &mut session,
                            &mut builder,
                            events,
                            &mut warnings,
                            &mut wait_stop,
                            &mut human_wait_block,
                            active_provider.id(),
                            &active_model,
                        )
                        .await;
                    (content, is_error, None)
                };
                // Secret redaction, once, right after execution:
                // every tool path (registry, subagent, team,
                // scratchpad, index, prune, and the loop's own
                // denials) converges here, so redacting `output`
                // at this point covers everything downstream —
                // the model, the session file, the trace span,
                // the post_tool event, the tool-output index, and
                // the failure signature. Files on disk are
                // untouched; only what the harness forwards
                // changes. The human-only denial marker and error
                // text survive: redaction replaces secret values,
                // never the surrounding words.
                let output = crate::memory::redact_secrets(&output);
                // Human-only denials are recorded structurally on
                // the outcome (not just as tool-result text), so a
                // caller cycling work (`oah loop`) can stop at the
                // gate instead of retrying around it.
                if is_error {
                    if let Some(subject) = human_only_subject(&output) {
                        if !human_only_blocks.contains(&subject) {
                            human_only_blocks.push(subject);
                        }
                    }
                }
                // Lifecycle events: a successful skill load is its
                // own event (so hooks and evals can see which skills
                // a run actually used), then post_tool for the call.
                if name == SKILL_TOOL_NAME && !is_error {
                    self.emit_event(
                        &mut builder,
                        "skill_loaded",
                        json!({"name": input.get("name").cloned().unwrap_or(Value::Null)}),
                        &mut warnings,
                        active_provider.id(),
                        &active_model,
                    );
                }
                self.emit_event(
                    &mut builder,
                    "post_tool",
                    json!({
                        "tool": name,
                        "is_error": is_error,
                        "output": output.chars().take(500).collect::<String>(),
                    }),
                    &mut warnings,
                    active_provider.id(),
                    &active_model,
                );
                events.tool_result(name, is_error);
                // Tool-output index (toolindex.rs): every result
                // is appended as it lands, so a later step can
                // search it instead of re-running the command.
                // The search tool's own results are not indexed —
                // they quote the index, and indexing them would
                // feed the store its own excerpts. Recording is
                // best-effort and never fails the run.
                if let Some(index_path) = &self.config.tool_index {
                    if name != crate::toolindex::TOOL_INDEX_TOOL_NAME {
                        crate::toolindex::record(index_path, name, input, &output, is_error);
                    }
                }
                // Degenerate-output breaker: the identical call
                // returning the identical (redacted) output,
                // success or failure, this many times in a row
                // means the loop is going in circles. The event
                // and stop reason carry counts, the tool name,
                // and a signature hash prefix only — never input
                // or output content. The first breaker to trip
                // in a step owns the stop reason; the step's
                // remaining calls still execute and are recorded,
                // exactly as with the same-failure breaker below,
                // and the run breaks after the step's results.
                if let Some(trip) = degenerate_breaker.record(name, input, &output, is_error) {
                    if !matches!(stop, AgentStop::CircuitBreaker(_)) {
                        let msg = format!(
                            "degenerate output: tool '{}' returned identical output for the same input {} times in a row (max_same_output={}, signature {}) — stopping instead of burning more turns",
                            trip.tool, trip.consecutive, trip.limit, trip.signature_hash_prefix
                        );
                        warnings.push(msg.clone());
                        self.emit_event(
                            &mut builder,
                            "degenerate_output_breaker",
                            json!({
                                "tool": trip.tool,
                                "consecutive_same_output": trip.consecutive,
                                "max_same_output": trip.limit,
                                "signature_hash_prefix": trip.signature_hash_prefix,
                                "is_error": trip.is_error,
                            }),
                            &mut warnings,
                            active_provider.id(),
                            &active_model,
                        );
                        stop = AgentStop::CircuitBreaker(msg);
                    }
                }
                if is_error {
                    step_had_error = true;
                    let sig = format!("{}:{}", name, output.lines().next().unwrap_or(""));
                    let count = {
                        let e = failure_sigs.entry(sig).or_insert(0);
                        *e += 1;
                        *e
                    };
                    if count >= self.config.max_same_failure
                        && !matches!(stop, AgentStop::CircuitBreaker(_))
                    {
                        stop = AgentStop::CircuitBreaker(format!(
                            "same failure occurred {count} times: {name}"
                        ));
                    }
                } else {
                    step_had_success = true;
                }
                let mut span = Span::new("tool", name);
                span.inputs = input.clone();
                span.outputs = json!(output);
                span.error = if is_error { Some(output.clone()) } else { None };
                span.latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if let Some(child) = child_trace {
                    let mut agent_span = Span::new("agent", "subagent");
                    agent_span.tokens_in = child.spans.iter().map(|s| s.tokens_in).sum();
                    agent_span.tokens_out = child.spans.iter().map(|s| s.tokens_out).sum();
                    agent_span.children = child.spans;
                    span.children.push(agent_span);
                }
                builder.push(span);
                results.push(Content::ToolResult {
                    tool_use_id: id.clone(),
                    content: output,
                    is_error,
                });
            }
            let result_msg = Message::tool_results(results);
            messages.push(result_msg.clone());
            if let Some(w) = session.as_deref_mut() {
                let _ = w.write_event(&SessionEvent::Message { message: result_msg });
            }

            // A human wait ends the run here: paused as
            // waiting_human, or stopped by the human's abort.
            // This is applied before — and wins over — the
            // circuit breakers below: a pause is not a failure
            // streak, and an abort is not an error.
            if let Some(ws) = wait_stop.take() {
                stop = ws;
                break;
            }
            if matches!(stop, AgentStop::CircuitBreaker(_)) {
                break;
            }
            // Circuit breaker on consecutive failing steps.
            if step_had_error && !step_had_success {
                error_streak += 1;
                if error_streak >= self.config.max_consecutive_errors {
                    stop = AgentStop::CircuitBreaker(format!(
                        "{error_streak} consecutive failing steps"
                    ));
                    break;
                }
            } else {
                error_streak = 0;
            }

            // Compaction: use the provider's own input-token count
            // when available, else the estimate. No prompt arrived
            // for this check — the tool results are already part
            // of the conversation — so the incoming count is zero
            // and the rule is exactly the pre-existing one.
            let context_tokens = if resp.usage.input_tokens > 0 {
                resp.usage.input_tokens + resp.usage.output_tokens
            } else {
                crate::types::estimate_tokens(&messages)
            };
            let cap = if self.depth > 0 {
                self.config.subagent_context_cap_tokens
            } else {
                self.config.context_cap_tokens
            };
            let accounting = CompactionAccounting::new(
                context_tokens,
                0,
                cap,
                self.config.compact_threshold,
                false,
            );
            if accounting.should_compact()
                && messages.len() > self.config.keep_recent_messages + 2
            {
                let governor_tripped = self
                    .run_compaction(
                        &mut messages,
                        &accounting,
                        self.config.keep_recent_messages,
                        &mut session,
                        &mut builder,
                        &mut warnings,
                        events,
                        &mut ledger,
                        &mut total_usage,
                        &mut total_cost,
                        &mut compactions,
                        &mut compaction_governor,
                        &active_provider,
                        &active_model,
                    )
                    .await;
                if governor_tripped {
                    stop = AgentStop::CircuitBreaker(format!(
                        "compaction loop: {} compactions with no novel tool call since last progress — context keeps discarding what the next step needs",
                        compaction_governor.compactions_since_progress()
                    ));
                    break;
                }
            }
        }

        // Spend-limit observable (§3): if the run stopped on a
        // budget, put the event in trace meta so a capped run is
        // distinguishable from one that simply ended.
        if matches!(stop, AgentStop::CostBudget | AgentStop::TokenBudget) {
            // Lifecycle event: a budget stopped this run.
            self.emit_event(
                &mut builder,
                "budget_stopped",
                json!({
                    "stop": stop.as_str(),
                    "spent_vs_budget": ledger.spent_vs_budget(self.config.cost_budget_usd),
                }),
                &mut warnings,
                active_provider.id(),
                &active_model,
            );
            if let Some(budget) = self.config.cost_budget_usd {
                if let Some(event) = limit_reached(task_id, &ledger, budget) {
                    builder.trace.meta["spend_limit"] =
                        serde_json::from_str(&event.to_json()).unwrap_or_default();
                }
            }
            builder.trace.meta["spent_vs_budget"] =
                json!(ledger.spent_vs_budget(self.config.cost_budget_usd));
        }

        // Cross-family critic (advisory unless configured blocking).
        let mut critic_review = None;
        if let Some(critic) = &self.critic {
            if stop == AgentStop::Completed {
                match run_critic(critic, task_id, &final_text).await {
                    Ok((review, usage, cost)) => {
                        total_usage.add(&usage);
                        match (total_cost, cost) {
                            (Some(acc), Some(c)) => total_cost = Some(acc + c),
                            _ => total_cost = None,
                        }
                        ledger.record(SpendEntry::new(
                            critic.provider.id(),
                            &critic.model,
                            StepKind::Critic,
                            &usage,
                            cost,
                            0.0, // run_critic does not time the call
                        ));
                        let mut span = Span::new("llm", "critic");
                        span.tokens_in = usage.input_tokens;
                        span.tokens_out = usage.output_tokens;
                        span.cost_usd = cost.unwrap_or(0.0);
                        span.meta = crate::trace::request_meta_usage(
                            critic.provider.id(),
                            &critic.model,
                            cost,
                            Some(&usage),
                        );
                        if let Some(w) = session.as_deref_mut() {
                            let _ = w.write_event(&SessionEvent::Usage {
                                provider: critic.provider.id().to_string(),
                                model: critic.model.clone(),
                                canonical_model: crate::spec::canonical_model_name(
                                    &critic.model,
                                ),
                                usage: usage.clone(),
                                cost_usd: cost,
                                latency_ms: 0.0,
                                kind: "critic".to_string(),
                            });
                        }
                        span.outputs = json!(review);
                        builder.push(span);
                        let blocked_verdict =
                            review.to_uppercase().contains("VERDICT: BLOCK");
                        if critic.blocking && blocked_verdict {
                            stop = AgentStop::CriticBlocked(review.clone());
                        }
                        // Model routing on critic rejection: the
                        // critic judged this model's work wanting,
                        // so the fallback takes over. This run is
                        // finished — the switch is recorded here and
                        // carried on the outcome, and callers (chat)
                        // apply it from the next turn on.
                        if blocked_verdict && model_switched.is_none() {
                            if let Some((fb_provider, fb_model)) = &self.fallback {
                                if fb_provider.id() != active_provider.id()
                                    || fb_model != &active_model
                                {
                                    let switch = ModelSwitch {
                                        from_provider: active_provider.id().to_string(),
                                        from_model: active_model.clone(),
                                        to_provider: fb_provider.id().to_string(),
                                        to_model: fb_model.clone(),
                                        reason: "critic_rejected".to_string(),
                                    };
                                    record_model_switch(
                                        &switch,
                                        &mut session,
                                        events,
                                        &mut model_switch_events,
                                        &mut warnings,
                                    );
                                    self.emit_event(
                                        &mut builder,
                                        "model_switched",
                                        switch.to_json(),
                                        &mut warnings,
                                        active_provider.id(),
                                        &active_model,
                                    );
                                    model_switched = Some(switch);
                                }
                            }
                        }
                        critic_review = Some(review);
                    }
                    Err(e) => {
                        // Advisory, but still a failed request:
                        // record it typed, like the executor's.
                        if let Some(w) = session.as_deref_mut() {
                            let _ = w.write_event(&SessionEvent::request_error(
                                critic.provider.id(),
                                &critic.model,
                                "critic",
                                &e.to_string(),
                            ));
                        }
                        warnings.push(format!("critic call failed (advisory only): {e}"));
                    }
                }
            }
        }

        if let Some(w) = session.as_deref_mut() {
            let _ = w.write_event(&SessionEvent::Stop {
                reason: stop.as_str().to_string(),
            });
        }
        // Model routing: the switch record lands in trace meta so a
        // graded trace shows which model produced the end of the
        // run (and `final_model` names it directly).
        if !model_switch_events.is_empty() {
            builder.trace.meta["model_switches"] = json!(model_switch_events);
            builder.trace.meta["final_model"] = json!(active_model);
        }
        // Human wait: the block lands in trace meta so every
        // record derived from the trace — the outcomes ledger,
        // the artifact bundle's meta.json — carries the blocked
        // command and the human action next to the
        // `waiting_human` status.
        if let Some(block) = &human_wait_block {
            builder.trace.meta["human_wait"] = block.to_json();
        }
        debug_assert_eq!(ledger.totals().0, total_usage);
        debug_assert_eq!(ledger.spent_usd(), total_cost);
        // Lifecycle event: the run has finished. Emitted before the
        // trace is sealed so the span is part of the graded record.
        self.emit_event(
            &mut builder,
            "run_finished",
            json!({
                "stop": stop.as_str(),
                "steps": steps,
                "cost_usd": total_cost,
                "tokens": total_usage.total(),
            }),
            &mut warnings,
            active_provider.id(),
            &active_model,
        );
        // Repeated identical hook advisories were shown once and
        // counted after that; surface the counts with the run's
        // final warnings so no repeat is silently dropped. Only
        // the top-level run summarizes: a subagent's or team
        // member's warnings are not the record anyone reads, and
        // their firings share this runner's accounting.
        if self.depth == 0 {
            warnings.extend(self.hooks.take_repeated_warning_summaries());
        }
        let cost_unknown = total_cost.is_none();
        let trace = builder.finish(
            stop.trace_status(),
            json!(final_text),
            cost_unknown,
        );
        Ok(RunOutcome {
            final_text,
            stop,
            steps,
            usage: total_usage,
            cost_usd: total_cost,
            spend_ledger: ledger,
            trace,
            critic_review,
            warnings,
            compactions,
            model_switched,
            model_decisions,
            messages,
            human_only_blocks,
            human_wait: human_wait_block,
        })
    }

    /// Emit one lifecycle event (see `hooks.rs`): fire the user's
    /// hooks for it and append the event span to the trace (kind
    /// `"other"`, name = the event kind, payload in `inputs`, hook
    /// stdout in `outputs`), so evals can grade events like any
    /// other step. Hook warnings join the run's warnings. The hook
    /// outcome is returned so `pre_tool` can deny a tool call.
    /// Events are recorded even when no hooks are configured.
    /// `provider`/`model` name the model active for this event
    /// (a run can switch mid-flight); they land in the payload as
    /// model context for hooks and evals alike.
    fn emit_event(
        &self,
        builder: &mut TraceBuilder,
        kind: &str,
        mut payload: Value,
        warnings: &mut Vec<String>,
        provider: &str,
        model: &str,
    ) -> crate::hooks::HookOutcome {
        crate::hooks::enrich_with_model_context(&mut payload, provider, model);
        let outcome = self.hooks.fire(kind, &payload);
        warnings.extend(outcome.warnings.iter().cloned());
        let mut span = Span::new("other", kind);
        span.inputs = payload;
        if !outcome.outputs.is_empty() {
            span.outputs = json!(outcome
                .outputs
                .iter()
                .map(|o| o.to_json())
                .collect::<Vec<_>>());
        }
        if outcome.deny {
            span.error = outcome.deny_reason.clone();
        }
        builder.push(span);
        outcome
    }

    /// Execute one compaction the accounting already decided on:
    /// checkpoint, `pre_compaction` event, extractive or
    /// model-written summary (fallback recorded, never silent),
    /// session record, trace span, governor bookkeeping. Shared
    /// by the post-step check and the preventive pre-step check
    /// so both compact identically; only the accounting differs.
    /// Returns true when the compaction governor tripped and the
    /// caller must stop the run.
    #[allow(clippy::too_many_arguments)]
    async fn run_compaction(
        &self,
        messages: &mut Vec<Message>,
        accounting: &CompactionAccounting,
        keep_recent: usize,
        session: &mut Option<&mut SessionWriter>,
        builder: &mut TraceBuilder,
        warnings: &mut Vec<String>,
        events: &mut dyn EventSink,
        ledger: &mut SpendLedger,
        total_usage: &mut Usage,
        total_cost: &mut Option<f64>,
        compactions: &mut usize,
        compaction_governor: &mut CompactionGovernor,
        provider: &Arc<dyn Provider>,
        model: &str,
    ) -> bool {
        // Checkpoint before compaction (orchestrator slice):
        // persist where the run stands before older messages
        // are summarized away.
        if let Some(w) = session.as_deref_mut() {
            let _ = w.write_event(&SessionEvent::Checkpoint {
                checkpoint: checkpoint_from_messages(messages),
            });
        }
        // Lifecycle event: about to compact the context. The
        // accounting rides along — counts only, never prompt
        // content — so a hook or a graded trace can see whether
        // an incoming prompt's size was part of the decision.
        self.emit_event(
            builder,
            "pre_compaction",
            json!({
                "messages": messages.len(),
                "context_tokens": accounting.total_tokens(),
                "accounting": accounting.to_json(),
            }),
            warnings,
            provider.id(),
            model,
        );
        // Compaction strategy: extractive by default. In model
        // mode the run's own model writes the summary
        // (output-capped, ledgered like any other call); a
        // failed, errored, or empty summary falls back to
        // extractive for this compaction — recorded in the
        // span meta and the warnings, never silent, and the run
        // is never blocked by it.
        let mut compaction_meta = json!({
            "mode": match self.config.compaction_mode {
                CompactionMode::Extractive => "extractive",
                CompactionMode::Model => "model",
            },
            "accounting": accounting.to_json(),
        });
        let (compacted, summary, dropped) =
            if self.config.compaction_mode == CompactionMode::Model {
                match model_compact_messages(
                    provider,
                    model,
                    messages,
                    keep_recent,
                    self.config.compaction_summary_max_tokens,
                )
                .await
                {
                    Ok((compacted, summary, dropped, usage, cost, latency_ms)) => {
                        if dropped > 0 {
                            total_usage.add(&usage);
                            match (*total_cost, cost) {
                                (Some(acc), Some(c)) => *total_cost = Some(acc + c),
                                _ => *total_cost = None,
                            }
                            ledger.record(SpendEntry::new(
                                provider.id(),
                                model,
                                StepKind::Compaction,
                                &usage,
                                cost,
                                latency_ms,
                            ));
                        }
                        (compacted, summary, dropped)
                    }
                    Err(e) => {
                        // The fallback is recorded in the span
                        // meta below; the failed request itself
                        // is recorded typed in the session, like
                        // any other.
                        if let Some(w) = session.as_deref_mut() {
                            let _ = w.write_event(&SessionEvent::request_error(
                                provider.id(),
                                model,
                                "compaction",
                                &e.to_string(),
                            ));
                        }
                        warnings.push(format!(
                            "model compaction failed ({e}); fell back to extractive compaction"
                        ));
                        compaction_meta["fell_back"] = json!(true);
                        compaction_meta["fallback_reason"] = json!(e.to_string());
                        compact_messages(messages, keep_recent)
                    }
                }
            } else {
                compact_messages(messages, keep_recent)
            };
        if dropped == 0 {
            return false;
        }
        *compactions += 1;
        events.notice(&format!(
            "context compacted: {dropped} messages summarized"
        ));
        if let Some(w) = session.as_deref_mut() {
            let _ = w.write_event(&SessionEvent::Compaction {
                dropped_messages: dropped,
                summary: summary.clone(),
            });
        }
        let mut span = Span::new("other", "compaction");
        span.outputs = json!(summary);
        compaction_meta["dropped_messages"] = json!(dropped);
        // Governor state rides in the span meta on every
        // compaction, tripped or not, so a graded trace shows
        // the counter climbing.
        let governor_tripped = compaction_governor.record_compaction();
        compaction_meta["compactions_since_progress"] =
            json!(compaction_governor.compactions_since_progress());
        compaction_meta["limit"] = json!(compaction_governor.limit());
        span.meta = compaction_meta;
        builder.push(span);
        *messages = compacted;
        if governor_tripped {
            // Compaction has stopped producing novelty: stop and
            // report rather than forwarding more tokens into the
            // loop. This only adds a stop; no gate, sandbox, or
            // budget behaviour changes.
            let msg = format!(
                "compaction loop: {} compactions with no novel tool call since last progress — context keeps discarding what the next step needs",
                compaction_governor.compactions_since_progress()
            );
            warnings.push(msg.clone());
            events.notice(&msg);
        }
        governor_tripped
    }

    /// Human waits (see `humanwait.rs`): inspect one registry
    /// tool result; when it is a step blocked on an out-of-band
    /// human action, resolve the wait before the model sees the
    /// result. Returns the (content, is_error) the model should
    /// see. Three resolutions:
    ///
    /// - **No prompter** (run / loop / orchestrate / team
    ///   member): the result becomes the PAUSED text and
    ///   `wait_stop` is set to `WaitingHuman` — the caller ends
    ///   the run once the step's results are written.
    /// - **Prompter** (chat): the human is asked. Done → the
    ///   original call is re-executed through the registry and
    ///   its real output (prefixed with the retried note) is the
    ///   result; a retry that hits the same block re-presents,
    ///   up to [`MAX_WAIT_ATTEMPTS`], past which the run pauses
    ///   as `WaitingHuman` like the headless case. Skip → the
    ///   SKIPPED text, not an error. Abort → the STOPPED text
    ///   and `wait_stop` = `Stopped`.
    ///
    /// Every wait is recorded as it happens: a `human_wait`
    /// session event (the pending state a resume reads), a
    /// `human_wait` lifecycle event in the trace, and a
    /// resolution session event once the human answers. The
    /// harness never runs the human's sign-in itself and never
    /// handles credentials — it waits, then retries the work
    /// command.
    #[allow(clippy::too_many_arguments)]
    async fn resolve_human_block(
        &self,
        name: &str,
        input: &Value,
        out: ToolOutput,
        session: &mut Option<&mut SessionWriter>,
        builder: &mut TraceBuilder,
        events: &mut dyn EventSink,
        warnings: &mut Vec<String>,
        wait_stop: &mut Option<AgentStop>,
        wait_block: &mut Option<HumanBlock>,
        provider: &str,
        model: &str,
    ) -> (String, bool) {
        if name != "bash" || !out.is_error || wait_stop.is_some() {
            return (out.content, out.is_error);
        }
        let Some(mut block) = classify_human_block(name, input, &out.content) else {
            return (out.content, out.is_error);
        };
        // Record the wait before anything else: even if the
        // process dies at the panel, the session shows a pending
        // wait, not a mysterious stop.
        if let Some(w) = session.as_deref_mut() {
            let _ = w.write_event(&SessionEvent::HumanWait {
                block: block.clone(),
            });
        }
        self.emit_event(
            builder,
            "human_wait",
            json!({
                "command": block.command,
                "instructions": block.instructions,
                "reason": block.reason,
            }),
            warnings,
            provider,
            model,
        );
        events.notice(&format!(
            "waiting on a human: {} (blocked: {})",
            block.instructions, block.command
        ));

        let Some(prompter) = &self.human_wait else {
            // No human at this terminal: pause the run. The
            // model sees PAUSED, not a failure, and the stop is
            // applied by the caller after the step's results.
            *wait_block = Some(block.clone());
            *wait_stop = Some(AgentStop::WaitingHuman(block.instructions.clone()));
            return (crate::humanwait::paused_result(&block), true);
        };

        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match prompter.wait_for_human(&block, attempt) {
                WaitDecision::Done => {
                    events.notice("human wait: done — retrying the blocked command");
                    let retry = self.tools.execute(&self.tool_ctx, name, input).await;
                    if retry.is_error {
                        if let Some(block2) = classify_human_block(name, input, &retry.content) {
                            if attempt >= MAX_WAIT_ATTEMPTS {
                                // The same wall, again and
                                // again: pause the run rather
                                // than ask forever. The fresh
                                // block stays pending in the
                                // session for the resume.
                                if let Some(w) = session.as_deref_mut() {
                                    let _ = w.write_event(&SessionEvent::HumanWait {
                                        block: block2.clone(),
                                    });
                                }
                                self.emit_event(
                                    builder,
                                    "human_wait",
                                    json!({
                                        "command": block2.command,
                                        "instructions": block2.instructions,
                                        "reason": block2.reason,
                                        "attempt": attempt,
                                    }),
                                    warnings,
                                    provider,
                                    model,
                                );
                                *wait_block = Some(block2.clone());
                                *wait_stop =
                                    Some(AgentStop::WaitingHuman(block2.instructions.clone()));
                                return (
                                    crate::humanwait::still_blocked_result(&block2, attempt),
                                    true,
                                );
                            }
                            // Re-present with the fresh block.
                            block = block2;
                            if let Some(w) = session.as_deref_mut() {
                                let _ = w.write_event(&SessionEvent::HumanWait {
                                    block: block.clone(),
                                });
                            }
                            self.emit_event(
                                builder,
                                "human_wait",
                                json!({
                                    "command": block.command,
                                    "instructions": block.instructions,
                                    "reason": block.reason,
                                    "attempt": attempt,
                                }),
                                warnings,
                                provider,
                                model,
                            );
                            events.notice(&format!(
                                "waiting on a human: still blocked — {}",
                                block.instructions
                            ));
                            continue;
                        }
                    }
                    if let Some(w) = session.as_deref_mut() {
                        let _ = w.write_event(&SessionEvent::HumanWaitResolved {
                            resolution: "done".to_string(),
                        });
                    }
                    let content = format!(
                        "{}\n{}",
                        crate::humanwait::retried_note(&block),
                        retry.content
                    );
                    return (content, retry.is_error);
                }
                WaitDecision::Skip => {
                    if let Some(w) = session.as_deref_mut() {
                        let _ = w.write_event(&SessionEvent::HumanWaitResolved {
                            resolution: "skipped".to_string(),
                        });
                    }
                    events.notice("human wait: skipped by the human — continuing without it");
                    return (crate::humanwait::skipped_result(&block), false);
                }
                WaitDecision::Abort => {
                    if let Some(w) = session.as_deref_mut() {
                        let _ = w.write_event(&SessionEvent::HumanWaitResolved {
                            resolution: "aborted".to_string(),
                        });
                    }
                    events.notice("human wait: the human ended the run here");
                    *wait_stop = Some(AgentStop::Stopped);
                    return (crate::humanwait::aborted_result(&block), true);
                }
            }
        }
    }

    /// Run one delegated child task through the same machinery as
    /// the `task` tool — same caps (subagent step/context limits),
    /// same depth rules, same per-subtask routing — and record the
    /// delegation in the JSONL delegation log. This is the public
    /// entry point for programmatic fan-out (the swarm runner in
    /// `oah orchestrate`); the `task` tool arm calls it too, so
    /// both paths get identical bookkeeping. An `Err` means the
    /// child run itself failed to execute (the failure is logged);
    /// a child that ran and stopped — including on a budget — is
    /// an `Ok` whose `stop` says how it ended.
    pub async fn run_delegated(
        &self,
        task_id: &str,
        task: &str,
        reason: &str,
        events: &mut dyn EventSink,
    ) -> Result<DelegatedOutcome> {
        match self.run_subagent(task_id, task, events).await {
            Ok((text, trace, usage, cost, stop, steps)) => {
                if let Ok(log) = DelegationLog::open_default() {
                    let _ = log.log(&DelegationEntry {
                        task: task.to_string(),
                        parent_task_id: task_id.to_string(),
                        depth: self.depth + 1,
                        tokens_spent: usage.total(),
                        cost_usd: cost,
                        reason: reason.to_string(),
                        outcome: stop.as_str().to_string(),
                    });
                }
                // Outcome ledger: the subtask's own record — its
                // trace carries its provider/model and the routing
                // decision that chose them (or "unrouted").
                // Best-effort, like the delegation log above.
                let _ = crate::outcomes::record_trace(&trace, None);
                Ok(DelegatedOutcome {
                    text,
                    trace,
                    usage,
                    cost_usd: cost,
                    stop,
                    steps,
                })
            }
            Err(e) => {
                if let Ok(log) = DelegationLog::open_default() {
                    let _ = log.log(&DelegationEntry {
                        task: task.to_string(),
                        parent_task_id: task_id.to_string(),
                        depth: self.depth + 1,
                        tokens_spent: 0,
                        cost_usd: None, // unknown: the child never reported spend
                        reason: reason.to_string(),
                        outcome: format!("failed: {e}"),
                    });
                }
                Err(e)
            }
        }
    }

    async fn run_subagent(
        &self,
        task_id: &str,
        task: &str,
        events: &mut dyn EventSink,
    ) -> Result<(String, Trace, Usage, Option<f64>, AgentStop, usize)> {
        let mut child_config = self.config.clone();
        // The scratchpad belongs to the top-level session; a
        // subagent neither reads nor writes its parent's notes
        // (anything it needs is in its task text).
        child_config.scratchpad = None;
        // Same for the tool-output index: the child's outputs
        // belong to the child's own session, not the parent's.
        child_config.tool_index = None;
        // Model-managed context belongs to the top-level session
        // too — a child neither sees the meter nor prunes.
        child_config.self_manage_context = false;
        child_config.max_steps = self.config.subagent_max_steps;
        child_config.context_cap_tokens = self.config.subagent_context_cap_tokens;
        child_config.enable_subagents = self.depth + 1 < self.config.max_subagent_depth;
        // Auto-decision for the subtask: in router mode each
        // delegated task is classified and routed on its own — a
        // quick subtask does not inherit an expensive parent pick.
        // The decision is seeded into the child config so the child
        // records it in its own trace/session instead of deciding
        // twice. In manual mode the child config is explicitly
        // cleared, so a parent's seeded decision never leaks into a
        // child's record.
        let mut child_provider = self.provider.clone();
        let mut child_model = self.model.clone();
        child_config.model_decision = None;
        if let Some(pool) = &self.router {
            if !pool.candidates.is_empty() {
                let prompt_tokens = crate::types::estimate_text_tokens(task);
                if let Some(decision) = crate::router::decide_with_outcomes(
                    task,
                    prompt_tokens,
                    &pool.specs(),
                    pool.budget_per_task,
                    pool.outcomes.as_ref(),
                ) {
                    if let Some(p) =
                        pool.provider_for(&decision.chosen_provider, &decision.chosen_model)
                    {
                        child_provider = p;
                        child_model = decision.chosen_model.clone();
                    }
                    child_config.model_decision = Some(decision);
                }
            }
        }
        let child = Agent {
            provider: child_provider,
            model: child_model,
            tools: self.tools.clone(),
            tool_ctx: self.tool_ctx.clone(),
            config: child_config,
            critic: None,
            depth: self.depth + 1,
            // Subagents stay on the configured models (they do not
            // inherit a mid-run switch); routing applies per run.
            fallback: self.fallback.clone(),
            // The child routes its own delegations the same way.
            router: self.router.clone(),
            hooks: self.hooks.clone(),
            // One-shot `task` children are not team members: no
            // team tools, no inbox. (Team members are built by
            // `build_member_agent`, a separate path.)
            team: None,
            team_link: None,
            // A delegated child runs inside the parent's turn, in
            // front of the same human: it inherits the wait
            // prompter, so a subagent's blocked step pauses at
            // the same panel instead of dying as an error.
            human_wait: self.human_wait.clone(),
        };
        events.notice("subagent spawned");
        // Boxed: the subagent call makes `run` recursive.
        let outcome = Box::pin(child.run(
            &format!("{task_id}/subagent"),
            vec![Message::user_text(task)],
            None,
            events,
        ))
        .await?;
        Ok((
            outcome.final_text.clone(),
            outcome.trace,
            outcome.usage,
            outcome.cost_usd,
            outcome.stop,
            outcome.steps,
        ))
    }
}

/// Drain a member's live inbox without blocking: everything
/// queued so far, plus whether a stop was among it. Called at
/// step boundaries only.
async fn drain_team_inbox(link: &TeamLink) -> (Vec<TeamMessage>, bool) {
    let mut rx = link.inbox.lock().await;
    let mut msgs = Vec::new();
    let mut stop = false;
    while let Ok(m) = rx.try_recv() {
        if m.kind == MessageKind::Stop {
            stop = true;
        } else {
            msgs.push(m);
        }
    }
    (msgs, stop)
}

/// Extract the subject from a human-only denial message. Both
/// denial paths — the registry gate (`tools::ToolRegistry`) and
/// the loop's own gate for the team/context tools
/// (`Agent::gate_denial`) — produce the one format
/// `human-only action blocked: '<subject>' matches human-only
/// pattern '<pat>'. …`. `None` for any other tool output (a
/// `pre_tool` hook denial is a different mechanism and does not
/// match).
fn human_only_subject(output: &str) -> Option<String> {
    let rest = output.strip_prefix("human-only action blocked: '")?;
    let end = rest.find("' matches human-only pattern '")?;
    Some(rest[..end].to_string())
}

/// Character bound for the provisioning rendering injected into
/// a member's system prompt (see `Provisioning::render_compact`).
const PROVISIONING_RENDER_MAX: usize = 1_500;

/// The memory recall for a spawn task, as provisioning refs (id +
/// one-line title) — the same recall `Agent::run` performs before
/// planning (`recall_for_task`, top 5). Recall is advisory: a
/// missing or unreadable store yields an empty list, which the
/// provisioning record then states explicitly.
fn recall_memory_refs(task: &str) -> Vec<crate::team::MemoryRef> {
    if task.trim().is_empty() {
        return Vec::new();
    }
    let Ok(store) = MemoryStore::open() else {
        return Vec::new();
    };
    recall_for_task(&store, task, 5)
        .iter()
        .map(|h| crate::team::MemoryRef {
            id: h.record.id.clone(),
            title: crate::team::preview(
                h.record.summary.lines().next().unwrap_or("").trim(),
                120,
            ),
        })
        .collect()
}

/// Assemble a team member's three-pillars provisioning from the
/// member agent exactly as built (see `Provisioning` in
/// `team.rs`): ACCESS from its effective tool list, the registry's
/// human-only list, its workspace (worktree or shared directory)
/// and its budgets; KNOWLEDGE from the spawn-task recall passed
/// in, the blackboard keys visible now, and its available skills;
/// TOOLS from its final tool list, split by origin — registry
/// built-ins vs externally registered (MCP, plus the `skill`
/// tool) vs the loop-added `task`/`team`/`context` tools.
fn assemble_provisioning(
    member: &Agent,
    team: &Arc<Team>,
    name: &str,
    memories: Vec<crate::team::MemoryRef>,
) -> crate::team::Provisioning {
    use crate::team::{AccessProvision, KnowledgeProvision, Provisioning, ToolsProvision};
    let names = member.offered_tool_names();
    let registry_names: Vec<String> = member.tools.defs().into_iter().map(|d| d.name).collect();
    let external: Vec<String> = member.tools.external_names().to_vec();
    let is_registry = |n: &String| registry_names.contains(n);
    let is_external = |n: &String| external.contains(n);
    let builtin_count = names
        .iter()
        .filter(|n| is_registry(n) && !is_external(n))
        .count();
    let mcp_count = names
        .iter()
        .filter(|n| is_external(n) && n.as_str() != crate::skills::SKILL_TOOL_NAME)
        .count();
    let harness_count = names.iter().filter(|n| !is_registry(n)).count();
    let skill_tool = names.iter().any(|n| n == crate::skills::SKILL_TOOL_NAME);
    let snap = team.snapshot(name);
    let worktree = team.worktree_path(name);
    let mut blackboard_keys: Vec<String> =
        team.bb_list().into_iter().map(|(k, _)| k).collect();
    blackboard_keys.sort();
    Provisioning {
        access: AccessProvision {
            tools_allowed: names.clone(),
            human_only: member.tools.human_only.clone(),
            workspace: member.tool_ctx.cwd.display().to_string(),
            isolated: worktree.is_some(),
            worktree_path: worktree.as_ref().map(|p| p.display().to_string()),
            branch: snap.as_ref().and_then(|s| s.branch.clone()),
            token_budget: member.config.token_budget,
            max_steps: member.config.max_steps,
        },
        knowledge: KnowledgeProvision {
            memories,
            blackboard_keys,
            skills: member.config.skills_available.clone(),
        },
        tools: ToolsProvision {
            names,
            builtin_count,
            mcp_count,
            harness_count,
            skill_tool,
        },
    }
}

/// The system prompt for a team member: its role, the team rules,
/// and the current blackboard digest (bounded — keys + first
/// lines, never the whole store).
fn member_system_prompt(name: &str, role: &str, digest: &str, branch: Option<&str>) -> String {
    let role = if role.trim().is_empty() {
        "team agent"
    } else {
        role
    };
    let worktree_line = match branch {
        Some(b) => format!(
            " You are working in your own git worktree on branch '{b}' — your files and bash start there, isolated from your teammates' worktrees. Commit finished work on your branch; the lead reviews and merges branches, you do not merge or push.\n"
        ),
        None => String::new(),
    };
    format!(
        "You are '{name}', a member of an agent team led by the lead agent. Your role: {role}.\n\
         You share a blackboard with the team: use the `context` tool to read what teammates found and to publish what you learn. \
         Use the `team` tool to message teammates (verbs: message, ask, board, context, status) and to claim board tasks. \
         You cannot spawn new team agents — only the lead can.\n{worktree_line}\
         When you finish, your final reply is posted to the blackboard as result:{name} automatically.\n\n\
         Team blackboard so far:\n{digest}"
    )
}

/// The runner for one team member: executes the member's run with
/// its own session file, then hands the outcome to the team for
/// bookkeeping (state, cumulative spend, blackboard result post,
/// ask replies, trace/ledger rollup). Spawned as a tokio task —
/// cooperative async on one process, like the swarm workers.
async fn run_team_member(team: Arc<Team>, name: String, agent: Agent, messages: Vec<Message>) {
    let session_path = team.session_file_for(&name);
    let mut writer = match SessionWriter::create(&session_path) {
        Ok(w) => Some(w),
        Err(_) => None,
    };
    let mut events = NullEvents;
    let task_id = format!("{}/team/{}", team.session_id, name);
    let result = agent
        .run(&task_id, messages, writer.as_mut(), &mut events)
        .await;
    // The run's loop has ended. From here, deliveries queue
    // instead of entering this run's channel (begin_finish), the
    // channel is drained one last time, and leftovers are
    // absorbed: asks are answered from this run's final text (or
    // its failure), the rest queue for the next run. No message
    // is lost in the finish window.
    team.begin_finish(&name);
    if let Some(link) = &agent.team_link {
        let (leftover, _) = drain_team_inbox(link).await;
        if !leftover.is_empty() {
            team.absorb_leftover(&name, leftover);
        }
    }
    match result {
        Ok(mut outcome) => {
            outcome.spend_ledger.stamp_agent(&name);
            let entries = outcome.spend_ledger.entries().to_vec();
            let messages = std::mem::take(&mut outcome.messages);
            let trace = outcome.trace;
            team.finish_run(
                &name,
                &outcome.stop,
                outcome.steps,
                &outcome.usage,
                outcome.cost_usd,
                &outcome.final_text,
                messages,
                entries,
                trace,
            );
        }
        Err(e) => team.fail_run(&name, &e.to_string()),
    }
}

impl Agent {
    /// The caller's team identity: a member's name, or `"lead"`
    /// for the lead agent.
    fn team_from(&self) -> String {
        self.team_link
            .as_ref()
            .map(|l| l.name.clone())
            .unwrap_or_else(|| "lead".to_string())
    }

    /// The human-only gate, applied to loop-executed tools (team /
    /// context) with the same semantics as the registry path:
    /// match the configured patterns against the subject (or the
    /// tool name), consult the gate on a match.
    fn gate_denial(&self, name: &str, subject: &str) -> Option<String> {
        for pat in &self.tools.human_only {
            if crate::tools::matches_pattern(pat, subject)
                || crate::tools::matches_pattern(pat, name)
            {
                // The exact scope this call site can honestly
                // state: the tool, subject, and pattern, and the
                // session working directory. These are loop
                // tools, not shell commands, so the OS sandbox
                // does not apply to them; the write scope that
                // will govern any work they set in motion is not
                // established here and is marked unknown rather
                // than borrowed from the registry.
                let request = ApprovalRequest {
                    tool: name.to_string(),
                    subject: subject.to_string(),
                    pattern: pat.clone(),
                    cwd: Some(self.tool_ctx.cwd.clone()),
                    sandbox: Some(
                        "not applied — this is a loop tool, not a shell command; it runs in-process and the OS sandbox wraps shell commands only"
                            .to_string(),
                    ),
                    write_scope: ApprovalWriteScope::Unknown,
                    standing_approval_allowed: true,
                };
                if let Some(reason) = request.unestablished_reason() {
                    return Some(format!(
                        "human-only action blocked: the approval scope cannot be established ({reason}), so there is nothing exact for a human to approve. It was not executed."
                    ));
                }
                // Consulted fresh for this attempt; no approval
                // is cached, so an identical retry asks again.
                return match self.tools.gate.approve(&request) {
                    Approval::Allow => None,
                    Approval::Deny(reason) => Some(format!(
                        "human-only action blocked: '{subject}' matches human-only pattern '{pat}'. This action needs a human; approval denied: {}. It was not executed.",
                        reason.describe()
                    )),
                };
            }
        }
        None
    }

    /// Resolve a member's provider from ids this session can
    /// already build: the session model itself, the router pool,
    /// or the routing fallback. Anything else is not available —
    /// team agents never trigger a fresh credential resolution.
    fn resolve_member_provider(
        &self,
        provider_id: &str,
        model: &str,
    ) -> Option<Arc<dyn Provider>> {
        if provider_id == self.provider.id() && model == self.model {
            return Some(self.provider.clone());
        }
        if let Some(pool) = &self.router {
            if let Some(p) = pool.provider_for(provider_id, model) {
                return Some(p);
            }
        }
        if let Some((fp, fm)) = &self.fallback {
            if fp.id() == provider_id && fm == model {
                return Some(fp.clone());
            }
        }
        None
    }

    /// Model resolution for a spawn, in the documented precedence:
    /// explicit pin > router pick > session model. Returns the
    /// provider, the model, and the router decision when the router
    /// made the pick (seeded into the member's config so its trace
    /// records why it ran on that model).
    fn resolve_spawn_model(
        &self,
        task: &str,
        model_spec: Option<&str>,
    ) -> Result<(Arc<dyn Provider>, String, Option<crate::router::ModelDecision>)> {
        if let Some(spec) = model_spec {
            let (pid, model) = crate::config::parse_model_spec(spec)?;
            return match self.resolve_member_provider(&pid, &model) {
                Some(p) => Ok((p, model, None)),
                None => Err(anyhow!(
                    "model '{spec}' is not available to this run: it is not the session model, not in the router pool, and not the routing fallback. Team agents run on models this session can already build."
                )),
            };
        }
        if let Some(pool) = &self.router {
            if !pool.candidates.is_empty() {
                let prompt_tokens = crate::types::estimate_text_tokens(task);
                if let Some(decision) = crate::router::decide_with_outcomes(
                    task,
                    prompt_tokens,
                    &pool.specs(),
                    pool.budget_per_task,
                    pool.outcomes.as_ref(),
                ) {
                    if let Some(p) =
                        pool.provider_for(&decision.chosen_provider, &decision.chosen_model)
                    {
                        let model = decision.chosen_model.clone();
                        return Ok((p, model, Some(decision)));
                    }
                }
            }
        }
        Ok((self.provider.clone(), self.model.clone(), None))
    }

    /// Build the `Agent` for a team member from this (lead or
    /// member) agent as the template: subagent caps, the member's
    /// own budget, no spec gate, no critic, team tools on.
    /// The member's three-pillars provisioning is assembled here
    /// on its first build (spawn) and stored on the team record;
    /// every build (spawn and resume alike) renders it compactly
    /// into the member's system prompt.
    fn build_member_agent(
        &self,
        team: &Arc<Team>,
        name: &str,
        role: &str,
        provider: Arc<dyn Provider>,
        model: String,
        decision: Option<crate::router::ModelDecision>,
    ) -> Agent {
        let mut cfg = self.config.clone();
        cfg.max_steps = self.config.subagent_max_steps;
        cfg.context_cap_tokens = self.config.subagent_context_cap_tokens;
        cfg.token_budget = team
            .settings
            .default_agent_budget_tokens
            .or(self.config.token_budget);
        cfg.enable_subagents = team.lead_depth + 1 < cfg.max_subagent_depth;
        // The member's start model was decided by the spawn (pin,
        // router pick, or session default) — seed the decision in
        // every case so the member's run records it instead of
        // re-deciding, even though the member keeps the pool (it
        // needs it to resolve teammates for agent-to-agent asks
        // and to route its own delegations).
        cfg.model_decision = Some(match decision {
            Some(d) => d,
            None => crate::router::spawn_decision(
                provider.id(),
                &model,
                crate::router::classify(role, 0).class,
            ),
        });
        cfg.tool_allowlist = None;
        cfg.spec = None;
        cfg.require_spec = false;
        // A member's prompt is its role prompt (set below), not
        // the lead's profile: the lean profile would replace it
        // wholesale. The session scratchpad is the lead's too.
        cfg.prompt_profile = crate::lean::PromptProfile::Standard;
        cfg.scratchpad = None;
        cfg.tool_index = None;
        cfg.self_manage_context = false;
        // Worktree isolation: the member's file tools and bash
        // root in its own worktree when it has one, and its
        // system prompt says which branch it owns. Its own `task`
        // delegations inherit that root (they share its tool_ctx),
        // so sub-work stays inside the member's worktree too.
        let worktree = team.worktree_path(name);
        let branch = team.snapshot(name).and_then(|s| s.branch);
        cfg.system_prompt = Some(member_system_prompt(
            name,
            role,
            &team.bb_digest(20),
            branch.as_deref(),
        ));
        let mut tool_ctx = self.tool_ctx.clone();
        if let Some(wt) = &worktree {
            tool_ctx.cwd = wt.clone();
        }
        let mut agent = Agent {
            provider,
            model,
            tools: self.tools.clone(),
            tool_ctx,
            config: cfg,
            critic: None,
            depth: team.lead_depth + 1,
            fallback: self.fallback.clone(),
            // The pool stays attached (sibling resolution + the
            // member's own delegations route per subtask); the
            // member's own start is fixed by the seeded decision
            // above, never re-decided.
            router: self.router.clone(),
            hooks: self.hooks.clone(),
            team: Some(team.clone()),
            team_link: None,
            // Team members run in the background, away from the
            // terminal: no wait prompter. A member whose step
            // blocks on a human action stops as waiting_human,
            // where the lead (and the human) can see it.
            human_wait: None,
        };
        // Three-pillars provisioning (access / knowledge / tools):
        // assembled once, at spawn, from the member exactly as
        // built — its real tool list, its real workspace, the
        // recall for its spawn task — stored on the team record
        // and rendered compactly into its system prompt, so the
        // agent itself can see its scope, its branch, and what
        // knowledge it was handed. A resume reuses the spawn-time
        // record (it describes what the agent was given when it
        // joined the team).
        if team.provisioning(name).is_none() {
            let task = team.spawn_task(name).unwrap_or_default();
            let memories = recall_memory_refs(&task);
            let prov = assemble_provisioning(&agent, team, name, memories);
            team.set_provisioning(name, prov);
        }
        if let Some(prov) = team.provisioning(name) {
            if let Some(sp) = &mut agent.config.system_prompt {
                sp.push_str("\n\n");
                sp.push_str(&prov.render_compact(PROVISIONING_RENDER_MAX));
            }
        }
        agent
    }

    /// Launch a run for a registered agent on the given provider:
    /// claim the run slot, build the member, compose its initial
    /// messages (history + spawn task + queued messages), and
    /// spawn the runner task.
    fn launch_member_agent(
        &self,
        team: &Arc<Team>,
        name: &str,
        provider: Arc<dyn Provider>,
        model: String,
        decision: Option<crate::router::ModelDecision>,
    ) -> Result<()> {
        let snap = team
            .snapshot(name)
            .ok_or_else(|| anyhow!("no team agent named '{name}'"))?;
        let mut agent =
            self.build_member_agent(team, name, &snap.role, provider, model, decision);
        let Some(setup) = team.begin_run(name) else {
            return Err(anyhow!("agent '{name}' is already running"));
        };
        agent.team_link = Some(TeamLink {
            name: name.to_string(),
            team: team.clone(),
            inbox: Arc::new(tokio::sync::Mutex::new(setup.receiver)),
        });
        let mut messages = setup.history;
        if let Some(t) = &setup.first_task {
            messages.push(Message::user_text(t.clone()));
        }
        for q in &setup.queued {
            if q.kind == MessageKind::Ask {
                if let Some(corr) = &q.correlation_id {
                    team.add_pending_ask(name, corr, &q.from);
                }
            }
            messages.push(Message::user_text(q.render()));
        }
        let team = team.clone();
        let name = name.to_string();
        tokio::spawn(async move {
            run_team_member(team, name, agent, messages).await;
        });
        Ok(())
    }

    /// Resume an idle agent (it has queued messages, or just to
    /// continue its conversation). Returns `Ok(false)` when it was
    /// already running. Fails honestly when the agent is stopped
    /// or its model can no longer be built by this session.
    pub fn launch_member(&self, team: &Arc<Team>, name: &str) -> Result<bool> {
        let snap = team
            .snapshot(name)
            .ok_or_else(|| anyhow!("no team agent named '{name}'"))?;
        if snap.state == crate::team::AgentState::Stopped {
            return Err(anyhow!(
                "agent '{name}' was stopped and cannot be resumed"
            ));
        }
        if team.is_running(name) {
            return Ok(false);
        }
        let provider = self
            .resolve_member_provider(&snap.provider, &snap.model)
            .ok_or_else(|| {
                anyhow!(
                    "agent '{name}' runs on {}/{} which this session can no longer build; cannot resume it",
                    snap.provider, snap.model
                )
            })?;
        self.launch_member_agent(team, name, provider, snap.model.clone(), None)?;
        Ok(true)
    }

    /// Spawn a new team agent (lead only — the caller checks) and
    /// start its first run. Returns a summary for the tool result.
    pub fn team_spawn(
        &self,
        team: &Arc<Team>,
        name: Option<String>,
        role: &str,
        task: &str,
        model_spec: Option<&str>,
    ) -> Result<String> {
        let name = match name {
            Some(n) => n,
            None => {
                let existing = team.agent_names();
                let mut i = 1;
                loop {
                    let candidate = format!("agent-{i}");
                    if !existing.contains(&candidate) {
                        break candidate;
                    }
                    i += 1;
                }
            }
        };
        team.check_spawn_budget(self.config.token_budget)?;
        let (provider, model, decision) = self.resolve_spawn_model(task, model_spec)?;
        let provider_id = provider.id().to_string();
        team.register(
            &name,
            role,
            &provider_id,
            &model,
            team.settings
                .default_agent_budget_tokens
                .or(self.config.token_budget),
            task,
        )?;
        // Git worktree isolation: create the agent's worktree
        // (or record why it shares the run's directory) before
        // its agent is built, so the member's tools root there.
        team.prepare_worktree(&name);
        self.launch_member_agent(team, &name, provider, model.clone(), decision)?;
        Ok(format!(
            "spawned team agent '{name}' on {provider_id}/{model} (role: {}). It is running its task now. Message it with team verb=message, ask it a question with verb=ask (blocks for the reply), or check verb=status.",
            if role.is_empty() { "team agent" } else { role }
        ))
    }

    /// Ask a team agent a question and block for its reply.
    /// Delivers the question (resuming an idle agent for the
    /// answer), then waits on the correlation waiter with a
    /// bounded timeout — a timeout is an honest error, never a
    /// hang. Used by the `team` tool's ask verb and by chat's
    /// `/ask` (with `from = "user"`).
    pub async fn team_ask(
        &self,
        team: &Arc<Team>,
        from: &str,
        to: &str,
        text: &str,
        timeout_secs: u64,
    ) -> Result<String> {
        if to == from {
            return Err(anyhow!("an agent cannot ask itself"));
        }
        if to == "lead" || to == "user" {
            return Err(anyhow!(
                "asks to '{to}' are not supported: '{to}' has no answering run. Send a note instead — it lands in their inbox."
            ));
        }
        let snap = team
            .snapshot(to)
            .ok_or_else(|| anyhow!("no team agent named '{to}'"))?;
        if snap.state == crate::team::AgentState::Stopped {
            return Err(anyhow!("agent '{to}' was stopped and cannot answer"));
        }
        if team.remaining_budget(to) == Some(0) {
            return Err(anyhow!(
                "agent '{to}' has exhausted its token budget ({} tokens spent); the ask was not delivered",
                snap.input_tokens + snap.output_tokens
            ));
        }
        let corr = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        let rx = team.register_waiter(&corr);
        team.record_event(
            "team_ask",
            json!({"from": from, "to": to, "correlation_id": corr, "text": crate::team::preview(text, 500)}),
            Value::Null,
        );
        let mut msg = TeamMessage::new(from, to, MessageKind::Ask, text);
        msg.correlation_id = Some(corr.clone());
        team.deliver(msg)?;
        // Resume the agent only when the ask actually landed in
        // its queue (it was idle, or finishing). An ask delivered
        // live to a running agent is answered by that run — at
        // its next step boundary, or from its final text — and
        // launching a second run here would be spurious. (If the
        // run ends with the ask still queued, the wait loop below
        // launches the resume then.)
        if team.has_queued_ask(to, &corr) {
            if let Err(e) = self.launch_member(team, to) {
                team.cancel_waiter(&corr);
                return Err(anyhow!(
                    "ask to '{to}' could not resume the agent: {e}"
                ));
            }
        }
        // Wait for the reply, polling briefly: if the ask ended
        // up queued on an agent that has since gone idle (it
        // arrived while that agent was finishing its previous
        // run), resume the agent so the queued ask gets its turn
        // instead of waiting out the timeout.
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        let mut rx = rx;
        loop {
            match tokio::time::timeout(std::time::Duration::from_millis(100), &mut rx).await {
                Ok(Ok(reply)) => return Ok(reply),
                Ok(Err(_)) => {
                    team.cancel_waiter(&corr);
                    return Err(anyhow!(
                        "ask to '{to}' failed: the reply channel closed"
                    ));
                }
                Err(_) => {
                    if tokio::time::Instant::now() >= deadline {
                        team.cancel_waiter(&corr);
                        return Err(anyhow!(
                            "ask to '{to}' timed out after {timeout_secs}s with no reply; the question was delivered, and a late reply will land in {from}'s inbox"
                        ));
                    }
                    if !team.is_running(to) && team.has_queued_ask(to, &corr) {
                        let _ = self.launch_member(team, to);
                    }
                }
            }
        }
    }

    /// Execute the `team` tool. All verbs pass the human-only gate
    /// first, with the registry's semantics.
    pub async fn exec_team_tool(&self, input: &Value) -> ToolOutput {
        let Some(team) = &self.team else {
            return ToolOutput::err(
                "team tool unavailable: teams are not enabled for this session ([team] enabled = true in oah.toml)",
            );
        };
        let from = self.team_from();
        let verb = input.get("verb").and_then(|v| v.as_str()).unwrap_or("");
        let subject = format!("team: {verb}");
        if let Some(denial) = self.gate_denial(TEAM_TOOL_NAME, &subject) {
            return ToolOutput::err(denial);
        }
        let req_str = |key: &str| input.get(key).and_then(|v| v.as_str());
        match verb {
            "spawn" => {
                if self.team_link.is_some() {
                    return ToolOutput::err(
                        "team spawn: only the lead agent can spawn team agents — team agents are depth-1 and cannot spawn their own team. Ask the lead instead.",
                    );
                }
                let Some(task) = req_str("task") else {
                    return ToolOutput::err("team spawn: missing `task`");
                };
                match self.team_spawn(
                    team,
                    req_str("name").map(|s| s.to_string()),
                    req_str("role").unwrap_or(""),
                    task,
                    req_str("model"),
                ) {
                    Ok(s) => ToolOutput::ok(s),
                    Err(e) => ToolOutput::err(format!("team spawn: {e}")),
                }
            }
            "message" => {
                let (Some(to), Some(text)) = (req_str("to"), req_str("text")) else {
                    return ToolOutput::err("team message: `to` and `text` are required");
                };
                let kind = match req_str("kind") {
                    None => MessageKind::Note,
                    Some(k) => match MessageKind::parse(k) {
                        Ok(MessageKind::Ask) => {
                            return ToolOutput::err(
                                "team message: use verb=ask for questions — it waits for the reply",
                            )
                        }
                        Ok(MessageKind::Reply) => {
                            return ToolOutput::err("team message: kind 'reply' is reserved")
                        }
                        Ok(k) => k,
                        Err(e) => return ToolOutput::err(format!("team message: {e}")),
                    },
                };
                if kind == MessageKind::Stop {
                    return match team.request_stop(&from, to) {
                        Ok(s) => ToolOutput::ok(s),
                        Err(e) => ToolOutput::err(format!("team message: {e}")),
                    };
                }
                let msg = TeamMessage::new(&from, to, kind, text);
                match team.deliver(msg) {
                    Ok(Delivery::Live) => ToolOutput::ok(format!(
                        "delivered to '{to}' — it lands at their next step boundary"
                    )),
                    Ok(Delivery::Queued) => {
                        if kind == MessageKind::FollowUp {
                            // A follow-up is new work: wake an idle agent.
                            match self.launch_member(team, to) {
                                Ok(true) => ToolOutput::ok(format!(
                                    "'{to}' was idle; its run resumed with the follow-up"
                                )),
                                Ok(false) => {
                                    ToolOutput::ok(format!("queued for '{to}'"))
                                }
                                Err(e) => ToolOutput::ok(format!(
                                    "message queued for '{to}', but resuming it failed: {e}"
                                )),
                            }
                        } else {
                            ToolOutput::ok(format!(
                                "queued for '{to}' — they will see it when their next run starts"
                            ))
                        }
                    }
                    Err(e) => ToolOutput::err(format!("team message: {e}")),
                }
            }
            "ask" => {
                let (Some(to), Some(text)) = (req_str("to"), req_str("text")) else {
                    return ToolOutput::err("team ask: `to` and `text` are required");
                };
                let timeout = input
                    .get("timeout_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(120)
                    .max(1);
                match self.team_ask(team, &from, to, text, timeout).await {
                    Ok(reply) => ToolOutput::ok(format!("{to} replied: {reply}")),
                    Err(e) => ToolOutput::err(format!("team ask: {e}")),
                }
            }
            "board" => self.exec_board_action(team, &from, input),
            "context" => self.exec_context_action(team, &from, input),
            "status" => ToolOutput::ok(team.roster_text()),
            "stop" => {
                let Some(name) = req_str("name") else {
                    return ToolOutput::err("team stop: missing `name`");
                };
                match team.request_stop(&from, name) {
                    Ok(s) => ToolOutput::ok(s),
                    Err(e) => ToolOutput::err(format!("team stop: {e}")),
                }
            }
            other => ToolOutput::err(format!(
                "team: unknown verb '{other}' (use spawn, message, ask, board, context, status, stop)"
            )),
        }
    }

    /// The board verbs of the `team` tool.
    fn exec_board_action(&self, team: &Arc<Team>, from: &str, input: &Value) -> ToolOutput {
        let action = input.get("action").and_then(|v| v.as_str()).unwrap_or("list");
        let id = input.get("id").and_then(|v| v.as_u64());
        match action {
            "list" => ToolOutput::ok(team.board_text()),
            "add" => {
                let Some(title) = input.get("title").and_then(|v| v.as_str()) else {
                    return ToolOutput::err("team board add: missing `title`");
                };
                let blocked_by = input.get("blocked_by").and_then(|v| v.as_str());
                match team.board_add(from, title, blocked_by) {
                    Ok(id) => ToolOutput::ok(format!("added board task #{id}: {title}")),
                    Err(e) => ToolOutput::err(format!("team board: {e}")),
                }
            }
            "claim" | "complete" | "block" => {
                let Some(id) = id else {
                    return ToolOutput::err(format!("team board {action}: missing `id`"));
                };
                let note = input.get("note").and_then(|v| v.as_str()).unwrap_or("");
                let r = match action {
                    "claim" => team.board_claim(id, from),
                    "complete" => team.board_complete(id, from, note),
                    _ => team.board_block(id, from, note),
                };
                match r {
                    Ok(()) => ToolOutput::ok(format!("board task #{id}: {action} by {from}")),
                    Err(e) => ToolOutput::err(format!("team board: {e}")),
                }
            }
            other => ToolOutput::err(format!(
                "team board: unknown action '{other}' (use list, add, claim, complete, block)"
            )),
        }
    }

    /// The blackboard actions, shared by the `context` tool and
    /// the `team` tool's context verb.
    fn exec_context_action(&self, team: &Arc<Team>, from: &str, input: &Value) -> ToolOutput {
        let action = input.get("action").and_then(|v| v.as_str()).unwrap_or("list");
        match action {
            "write" => {
                let (Some(key), Some(value)) = (
                    input.get("key").and_then(|v| v.as_str()),
                    input.get("value").and_then(|v| v.as_str()),
                ) else {
                    return ToolOutput::err("context write: `key` and `value` are required");
                };
                match team.bb_write(from, key, value) {
                    Ok(()) => ToolOutput::ok(format!(
                        "wrote context key '{key}' (visible to the whole team)"
                    )),
                    Err(e) => ToolOutput::err(format!("context: {e}")),
                }
            }
            "read" => {
                let Some(key) = input.get("key").and_then(|v| v.as_str()) else {
                    return ToolOutput::err("context read: missing `key`");
                };
                match team.bb_read(key) {
                    Some(e) => ToolOutput::ok(format!("{}\n(written by {})", e.value, e.writer)),
                    None => ToolOutput::err(format!("context: no key '{key}' on the blackboard")),
                }
            }
            "list" | "digest" => ToolOutput::ok(team.bb_digest(50)),
            other => ToolOutput::err(format!(
                "context: unknown action '{other}' (use read, write, list)"
            )),
        }
    }

    /// Execute the `context` tool (gated like every tool).
    /// Execute a `scratchpad` tool call (see `scratchpad.rs`).
    /// Deliberately NOT gated: keeping one's own working notes is
    /// bookkeeping, like `remember` — its subject matches no
    /// human-only pattern, and the file it can touch is exactly
    /// the one session file.
    pub fn exec_scratchpad_tool(&self, input: &Value) -> ToolOutput {
        let Some(path) = &self.config.scratchpad else {
            return ToolOutput::err("scratchpad is not enabled for this session");
        };
        crate::scratchpad::execute(path, input)
    }

    /// Execute a `search_outputs` tool call (see `toolindex.rs`).
    pub fn exec_tool_index_tool(&self, input: &Value) -> ToolOutput {
        let Some(path) = &self.config.tool_index else {
            return ToolOutput::err("the tool-output index is not enabled for this session");
        };
        crate::toolindex::execute(path, input)
    }

    pub fn exec_context_tool(&self, input: &Value) -> ToolOutput {
        let Some(team) = &self.team else {
            return ToolOutput::err(
                "context tool unavailable: teams are not enabled for this session",
            );
        };
        let from = self.team_from();
        let action = input.get("action").and_then(|v| v.as_str()).unwrap_or("");
        let subject = format!("context: {action}");
        if let Some(denial) = self.gate_denial(CONTEXT_TOOL_NAME, &subject) {
            return ToolOutput::err(denial);
        }
        self.exec_context_action(team, &from, input)
    }
}

/// The result of one delegated child run (see
/// [`Agent::run_delegated`]).
#[derive(Debug)]
pub struct DelegatedOutcome {
    pub text: String,
    pub trace: Trace,
    pub usage: Usage,
    /// Total child cost, or None when any child call's price was
    /// unknown.
    pub cost_usd: Option<f64>,
    pub stop: AgentStop,
    pub steps: usize,
}

/// Build a checkpoint from the run's messages so far: the goal is
/// the first user message, owned paths are the files read, written,
/// or edited so far. Written to the session file before compaction.
fn checkpoint_from_messages(messages: &[Message]) -> Checkpoint {
    let goal = messages.first().map(|m| m.text()).unwrap_or_default();
    let mut owned_paths: Vec<String> = Vec::new();
    for m in messages {
        for (_, name, input) in m.tool_uses() {
            if matches!(name.as_str(), "read" | "write" | "edit") {
                if let Some(p) = input.get("path").and_then(|v| v.as_str()) {
                    if !owned_paths.contains(&p.to_string()) {
                        owned_paths.push(p.to_string());
                    }
                }
            }
        }
    }
    Checkpoint {
        goal,
        owned_paths,
        interfaces: vec![],
        test_results: vec![],
        next_action: "resume the loop from the checkpoint".to_string(),
    }
}

async fn run_critic(
    critic: &CriticConfig,
    task: &str,
    final_text: &str,
) -> Result<(String, Usage, Option<f64>)> {
    let prompt = format!(
        "You are a critic reviewing another model's completed work. Be strict and specific.\n\nTASK:\n{task}\n\nFINAL ANSWER:\n{final_text}\n\nReview for correctness, completeness, and anything the answer claims but does not support. End your review with exactly one line: 'VERDICT: PASS' or 'VERDICT: BLOCK' followed by the reason when blocking."
    );
    let req = ChatRequest::new(
        critic.model.clone(),
        vec![Message::user_text(prompt)],
    );
    let resp = critic.provider.chat(&req).await?;
    Ok((resp.message.text(), resp.usage, resp.cost_usd))
}

/// Deterministic extractive compaction: keep the first user message
/// (the task) and the most recent `keep_recent` messages; replace the
/// middle with one summary message listing the tools used, files
/// touched, and commands run in the dropped range.
pub fn compact_messages(
    messages: &[Message],
    keep_recent: usize,
) -> (Vec<Message>, String, usize) {
    if messages.len() <= keep_recent + 1 {
        return (messages.to_vec(), String::new(), 0);
    }
    let first = messages[0].clone();
    let split = messages.len() - keep_recent;
    let dropped = &messages[1..split];
    let mut tool_counts: HashMap<String, usize> = HashMap::new();
    let mut files: Vec<String> = Vec::new();
    let mut commands: Vec<String> = Vec::new();
    for m in dropped {
        for (id, name, input) in m.tool_uses() {
            let _ = id;
            *tool_counts.entry(name.clone()).or_insert(0) += 1;
            match name.as_str() {
                "write" | "edit" | "read" => {
                    if let Some(p) = input.get("path").and_then(|p| p.as_str()) {
                        if !files.contains(&p.to_string()) {
                            files.push(p.to_string());
                        }
                    }
                }
                "bash" => {
                    if let Some(c) = input.get("command").and_then(|c| c.as_str()) {
                        let short: String = c.chars().take(60).collect();
                        if commands.len() < 10 && !commands.contains(&short) {
                            commands.push(short);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut summary = format!(
        "[harness context compaction: {} earlier messages were summarized to stay within the context budget. Tools used: {}.",
        dropped.len(),
        tool_counts
            .iter()
            .map(|(k, v)| format!("{k} x{v}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if !files.is_empty() {
        summary.push_str(&format!(" Files touched: {}.", files.join(", ")));
    }
    if !commands.is_empty() {
        summary.push_str(&format!(" Commands run: {}.", commands.join("; ")));
    }
    summary.push_str(" Re-read files if you need exact earlier content.]");
    let mut out = vec![first, Message::user_text(summary.clone())];
    out.extend_from_slice(&messages[split..]);
    (out, summary, dropped.len())
}

/// Render messages as a plain transcript for the compaction
/// summarizer: role, text, tool calls (name + input), and tool
/// results (truncated). Bounded so the summary request itself
/// stays finite: each tool result is cut at 1,000 chars and the
/// whole transcript at 100,000 chars, and both cuts are stated in
/// the text — the summarizer must know it is seeing a truncation.
fn render_messages_for_summary(messages: &[Message]) -> String {
    const PER_RESULT_CHARS: usize = 1_000;
    const TOTAL_CHARS: usize = 100_000;
    let mut out = String::new();
    for m in messages {
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
            Role::Tool => "tool",
        };
        for c in &m.content {
            match c {
                Content::Text { text } => {
                    out.push_str(&format!("{role}: {text}\n"));
                }
                Content::ToolUse { name, input, .. } => {
                    out.push_str(&format!("{role} called tool {name} with {input}\n"));
                }
                Content::ToolResult {
                    content, is_error, ..
                } => {
                    let truncated = content.chars().count() > PER_RESULT_CHARS;
                    let cut: String = content.chars().take(PER_RESULT_CHARS).collect();
                    out.push_str(&format!(
                        "tool result{}: {cut}{}\n",
                        if *is_error { " (error)" } else { "" },
                        if truncated { "…[truncated]" } else { "" }
                    ));
                }
            }
        }
        if out.chars().count() > TOTAL_CHARS {
            out = out.chars().take(TOTAL_CHARS).collect();
            out.push_str("\n[transcript truncated for the summary request]\n");
            break;
        }
    }
    out
}

/// Model-written compaction: ask the run's own model to summarize
/// the messages that extractive compaction would drop, under a
/// hard output-token cap. On success returns the compacted
/// messages, the summary text (marked in the context as
/// model-written), the dropped count, and the summary call's
/// usage / cost / latency so the caller can ledger it like any
/// other call. Any failure — provider error or an empty summary —
/// is an `Err`; the caller falls back to extractive compaction
/// for that compaction. Context is never lost silently: either
/// the marked model summary lands in the context, or the
/// extractive one does.
pub async fn model_compact_messages(
    provider: &Arc<dyn Provider>,
    model: &str,
    messages: &[Message],
    keep_recent: usize,
    summary_max_tokens: u32,
) -> Result<(Vec<Message>, String, usize, Usage, Option<f64>, f64)> {
    if messages.len() <= keep_recent + 1 {
        return Ok((
            messages.to_vec(),
            String::new(),
            0,
            Usage::default(),
            None,
            0.0,
        ));
    }
    let first = messages[0].clone();
    let split = messages.len() - keep_recent;
    let dropped = &messages[1..split];
    let transcript = render_messages_for_summary(dropped);
    let req = ChatRequest {
        model: model.to_string(),
        system: Some(
            "You are summarizing the middle of an agent's conversation so the agent can continue working with a smaller context. Preserve: the goal, decisions made, files created or changed and their key contents, commands run and their outcomes, errors encountered, and anything still unfinished. Be specific and factual; do not invent anything that is not in the transcript."
                .to_string(),
        ),
        messages: vec![Message::user_text(format!(
            "Summarize this portion of the conversation:\n\n{transcript}"
        ))],
        tools: vec![],
        max_tokens: summary_max_tokens,
        temperature: None,
        // Summarizing is quick-class work: think little.
        thinking_level: Some("low".to_string()),
    };
    let started = std::time::Instant::now();
    let resp = provider.chat(&req).await?;
    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
    let text = resp.message.text();
    let text = text.trim();
    if text.is_empty() {
        return Err(anyhow!("the model returned an empty compaction summary"));
    }
    let summary = format!(
        "[harness context compaction: {} earlier messages were summarized by the run's model (model-written summary — it may omit detail; re-read files if you need exact earlier content).]\n\n{}",
        dropped.len(),
        text
    );
    let mut out = vec![first, Message::user_text(summary.clone())];
    out.extend_from_slice(&messages[split..]);
    Ok((
        out,
        summary,
        dropped.len(),
        resp.usage,
        resp.cost_usd,
        latency_ms,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::fake::{FakeProvider, ScriptStep, ScriptToolCall};
    use crate::tools::{AllowGate, DenyGate, ToolRegistry};
    use serde_json::json;

    fn agent_with(steps: Vec<ScriptStep>, config: AgentConfig) -> Agent {
        let provider = Arc::new(FakeProvider::new(steps));
        let tools = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
        Agent::new(provider, "fake-1", tools, config)
    }

    #[tokio::test]
    async fn loop_completes_with_tool_use() {
        let agent = agent_with(
            vec![
                ScriptStep {
                    text: Some("working".into()),
                    tool_calls: vec![ScriptToolCall {
                        name: "bash".into(),
                        input: json!({"argv": ["echo", "hi"]}),
                    }],
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
                ScriptStep {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    input_tokens: 20,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
            ],
            AgentConfig::default(),
        );
        let out = agent
            .run("t1", vec![Message::user_text("say hi")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.final_text, "done");
        assert_eq!(out.steps, 2);
        assert_eq!(out.usage.total(), 40);
        assert_eq!(out.cost_usd, Some(0.002));
        // Trace contains one llm span per call and one tool span.
        // (Lifecycle event spans — run_started, pre_tool, … — are
        // kind "other" and filtered out of this sequence check.)
        let kinds: Vec<&str> = out
            .trace
            .spans
            .iter()
            .map(|s| s.kind.as_str())
            .filter(|k| *k == "llm" || *k == "tool")
            .collect();
        assert_eq!(kinds, vec!["llm", "tool", "llm"]);
    }

    #[tokio::test]
    async fn max_steps_stops_loop() {
        let step = ScriptStep {
            text: None,
            tool_calls: vec![ScriptToolCall {
                name: "bash".into(),
                input: json!({"argv": ["true"]}),
            }],
            input_tokens: 1,
            output_tokens: 1,
            cost_usd: None,
        };
        let mut cfg = AgentConfig::default();
        cfg.max_steps = 3;
        // Isolate the step cap: the repeated identical call
        // would otherwise trip the degenerate-output breaker
        // on the same step.
        cfg.max_same_output = 0;
        let agent = agent_with(vec![step.clone(), step.clone(), step.clone(), step], cfg);
        let out = agent
            .run("t2", vec![Message::user_text("loop")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::MaxSteps);
        assert_eq!(out.cost_usd, None, "unknown cost must stay unknown");
    }

    #[tokio::test]
    async fn token_budget_stops_loop() {
        let mut cfg = AgentConfig::default();
        cfg.token_budget = Some(15);
        let agent = agent_with(
            vec![ScriptStep {
                text: Some("big".into()),
                tool_calls: vec![ScriptToolCall {
                    name: "bash".into(),
                    input: json!({"argv": ["true"]}),
                }],
                input_tokens: 100,
                output_tokens: 50,
                cost_usd: None,
            }],
            cfg,
        );
        let out = agent
            .run("t3", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::TokenBudget);
    }

    #[tokio::test]
    async fn circuit_breaker_on_same_failure() {
        let step = ScriptStep {
            text: None,
            tool_calls: vec![ScriptToolCall {
                name: "bash".into(),
                input: json!({"argv": ["false"]}),
            }],
            input_tokens: 1,
            output_tokens: 1,
            cost_usd: None,
        };
        let mut cfg = AgentConfig::default();
        cfg.max_same_failure = 3;
        cfg.max_consecutive_errors = 10;
        // Isolate the same-failure breaker: the identical
        // failing call would otherwise trip the
        // degenerate-output breaker first.
        cfg.max_same_output = 0;
        let agent = agent_with(vec![step.clone(), step.clone(), step], cfg);
        let out = agent
            .run("t4", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert!(matches!(out.stop, AgentStop::CircuitBreaker(_)), "{:?}", out.stop);
    }

    fn bash_step(argv: Vec<&str>) -> ScriptStep {
        ScriptStep {
            text: None,
            tool_calls: vec![ScriptToolCall {
                name: "bash".into(),
                input: json!({"argv": argv}),
            }],
            input_tokens: 1,
            output_tokens: 1,
            cost_usd: None,
        }
    }

    fn done_step() -> ScriptStep {
        ScriptStep {
            text: Some("done".into()),
            tool_calls: vec![],
            input_tokens: 1,
            output_tokens: 1,
            cost_usd: None,
        }
    }

    #[test]
    fn degenerate_breaker_counts_only_consecutive_identical_signatures() {
        assert_eq!(AgentConfig::default().max_same_output, 3);
        let input = json!({"path": "a.txt"});
        let mut b = DegenerateOutputBreaker::new(3);
        assert!(b.record("read", &input, "same", false).is_none());
        assert!(b.record("read", &input, "same", false).is_none());
        // Same input, changed output (polling a changing value):
        // resets instead of tripping.
        assert!(b.record("read", &input, "changed", false).is_none());
        assert_eq!(b.consecutive(), 1);
        assert!(b.record("read", &input, "same", false).is_none());
        // Different input, same output: never accumulates.
        assert!(b
            .record("read", &json!({"path": "b.txt"}), "same", false)
            .is_none());
        assert_eq!(b.consecutive(), 1);
        // Different tool, same input and output: also a reset.
        assert!(b.record("grep", &json!({"path": "b.txt"}), "same", false).is_none());
        // Same text as an error is a different result: reset.
        assert!(b.record("grep", &json!({"path": "b.txt"}), "same", true).is_none());
        assert_eq!(b.consecutive(), 1);
        assert!(b.record("grep", &json!({"path": "b.txt"}), "same", true).is_none());
        let trip = b
            .record("grep", &json!({"path": "b.txt"}), "same", true)
            .expect("third consecutive identical signature trips");
        assert_eq!(trip.tool, "grep");
        assert_eq!(trip.consecutive, 3);
        assert_eq!(trip.limit, 3);
        assert!(trip.is_error);
        assert_eq!(trip.signature_hash_prefix.len(), 12);
        // Input key order does not change the signature.
        let mut b = DegenerateOutputBreaker::new(2);
        assert!(b.record("read", &json!({"a": 1, "b": 2}), "x", false).is_none());
        assert!(b.record("read", &json!({"b": 2, "a": 1}), "x", false).is_some());
        // 0 disables: nothing tracked, never trips.
        let mut b = DegenerateOutputBreaker::new(0);
        for _ in 0..5 {
            assert!(b.record("read", &input, "same", false).is_none());
        }
        assert_eq!(b.consecutive(), 0);
    }

    #[tokio::test]
    async fn degenerate_output_breaker_trips_on_identical_success() {
        let marker = "degenerate-marker-7f3a";
        let step = bash_step(vec!["echo", marker]);
        let agent = agent_with(
            vec![step.clone(), step.clone(), step, done_step()],
            AgentConfig::default(),
        );
        let out = agent
            .run("deg1", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert!(matches!(out.stop, AgentStop::CircuitBreaker(_)), "{:?}", out.stop);
        assert_eq!(out.steps, 3, "the done step is never reached");
        let detail = out.stop.detail().unwrap();
        assert!(detail.contains("degenerate output"), "{detail}");
        assert!(detail.contains("3 times in a row"), "{detail}");
        assert!(detail.contains("max_same_output=3"), "{detail}");
        // Counts, tool name, hash prefix only — never content.
        assert!(!detail.contains(marker), "{detail}");
        let event = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "degenerate_output_breaker")
            .expect("breaker event recorded");
        assert_eq!(event.inputs["tool"], json!("bash"));
        assert_eq!(event.inputs["consecutive_same_output"], json!(3));
        assert_eq!(event.inputs["max_same_output"], json!(3));
        assert_eq!(event.inputs["is_error"], json!(false));
        assert_eq!(
            event.inputs["signature_hash_prefix"].as_str().unwrap().len(),
            12
        );
        assert!(!event.inputs.to_string().contains(marker));
        assert!(out.warnings.iter().any(|w| w.contains("degenerate output")));
    }

    #[tokio::test]
    async fn degenerate_output_breaker_resets_on_a_different_call() {
        let a = bash_step(vec!["echo", "a"]);
        let b = bash_step(vec!["echo", "b"]);
        let agent = agent_with(
            vec![a.clone(), a.clone(), b, a.clone(), a, done_step()],
            AgentConfig::default(),
        );
        let out = agent
            .run("deg2", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.steps, 6);
    }

    #[tokio::test]
    async fn degenerate_output_breaker_ignores_polling_with_changing_output() {
        // The identical call, but the value it reads changes
        // every time — legitimate polling must not trip.
        let counter = std::env::temp_dir().join(format!(
            "oah-degenerate-counter-{}",
            uuid::Uuid::new_v4()
        ));
        let script = format!(
            "n=$(cat {0} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {0}; echo $n",
            counter.display()
        );
        let step = bash_step(vec!["sh", "-c", &script]);
        let agent = agent_with(
            vec![step.clone(), step.clone(), step.clone(), step, done_step()],
            AgentConfig::default(),
        );
        let out = agent
            .run("deg3", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        let _ = std::fs::remove_file(&counter);
        assert_eq!(out.stop, AgentStop::Completed, "{:?}", out.stop);
        assert_eq!(out.steps, 5);
    }

    #[tokio::test]
    async fn degenerate_output_breaker_disabled_at_zero() {
        let step = bash_step(vec!["echo", "same"]);
        let mut cfg = AgentConfig::default();
        cfg.max_same_output = 0;
        let agent = agent_with(
            vec![step.clone(), step.clone(), step.clone(), step, done_step()],
            cfg,
        );
        let out = agent
            .run("deg4", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.steps, 5);
    }

    #[tokio::test]
    async fn degenerate_output_breaker_trips_on_identical_failure() {
        // Failures count too, and this breaker fires even when
        // the same-failure and consecutive-error breakers are
        // configured far away.
        let step = bash_step(vec!["false"]);
        let mut cfg = AgentConfig::default();
        cfg.max_same_failure = 10;
        cfg.max_consecutive_errors = 10;
        let agent = agent_with(vec![step.clone(), step.clone(), step, done_step()], cfg);
        let out = agent
            .run("deg5", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert!(matches!(out.stop, AgentStop::CircuitBreaker(_)), "{:?}", out.stop);
        assert_eq!(out.steps, 3);
        let detail = out.stop.detail().unwrap();
        assert!(detail.contains("degenerate output"), "{detail}");
        let event = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "degenerate_output_breaker")
            .expect("breaker event recorded");
        assert_eq!(event.inputs["is_error"], json!(true));
    }

    #[tokio::test]
    async fn spec_gate_refuses_without_spec() {
        let mut cfg = AgentConfig::default();
        cfg.require_spec = true;
        let agent = agent_with(vec![], cfg);
        let err = agent
            .run("t5", vec![Message::user_text("x")], None, &mut NullEvents)
            .await;
        assert!(err.is_err());
        assert!(format!("{}", err.unwrap_err()).contains("spec gate"));
    }

    #[tokio::test]
    async fn human_only_blocks_inside_loop() {
        let provider = Arc::new(FakeProvider::new(vec![ScriptStep {
            text: None,
            tool_calls: vec![ScriptToolCall {
                name: "bash".into(),
                input: json!({"command": "git push origin main"}),
            }],
            input_tokens: 1,
            output_tokens: 1,
            cost_usd: None,
        }]));
        let tools = Arc::new(ToolRegistry::new(Arc::new(DenyGate)));
        let mut cfg = AgentConfig::default();
        cfg.max_consecutive_errors = 1;
        let agent = Agent::new(provider, "fake-1", tools, cfg);
        let out = agent
            .run("t6", vec![Message::user_text("push it")], None, &mut NullEvents)
            .await
            .unwrap();
        // The push was blocked (tool error) and the breaker stopped the run.
        assert!(matches!(out.stop, AgentStop::CircuitBreaker(_)));
        let tool_span = out.trace.spans.iter().find(|s| s.kind == "tool").unwrap();
        assert!(tool_span.error.as_ref().unwrap().contains("human-only"));
        // The denial is also recorded structurally on the outcome,
        // with the gate subject — this is what `oah loop` stops on.
        assert_eq!(
            out.human_only_blocks,
            vec!["bash: git push origin main".to_string()]
        );
    }

    #[tokio::test]
    async fn subagent_runs_and_nests_trace() {
        let provider = Arc::new(FakeProvider::new(vec![
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "task".into(),
                    input: json!({"task": "child task"}),
                }],
                input_tokens: 5,
                output_tokens: 5,
                cost_usd: None,
            },
            ScriptStep {
                text: Some("child answer".into()),
                tool_calls: vec![],
                input_tokens: 5,
                output_tokens: 5,
                cost_usd: None,
            },
            ScriptStep {
                text: Some("parent done".into()),
                tool_calls: vec![],
                input_tokens: 5,
                output_tokens: 5,
                cost_usd: None,
            },
        ]));
        let tools = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
        let agent = Agent::new(provider, "fake-1", tools, AgentConfig::default());
        let out = agent
            .run("t7", vec![Message::user_text("delegate")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.final_text, "parent done");
        let tool_span = out.trace.spans.iter().find(|s| s.kind == "tool").unwrap();
        assert_eq!(tool_span.children.len(), 1);
        assert_eq!(tool_span.children[0].kind, "agent");
    }

    /// A provider that always fails — for routing tests.
    struct ErrProvider;

    #[async_trait::async_trait]
    impl Provider for ErrProvider {
        fn id(&self) -> &str {
            "errprov"
        }
        async fn chat(
            &self,
            _req: &crate::types::ChatRequest,
        ) -> Result<crate::types::ChatResponse> {
            Err(anyhow::anyhow!("simulated provider outage"))
        }
    }

    fn fallback_agent(escalate: usize) -> Agent {
        let mut cfg = AgentConfig::default();
        cfg.escalate_after_failures = escalate;
        let mut agent = Agent::new(
            Arc::new(ErrProvider),
            "err-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            cfg,
        );
        agent.fallback = Some((
            Arc::new(FakeProvider::new(vec![ScriptStep {
                text: Some("recovered".into()),
                tool_calls: vec![],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            }])),
            "fake-2".to_string(),
        ));
        agent
    }

    #[tokio::test]
    async fn provider_error_stop_carries_the_error_detail() {
        // Routing off: the run stops with ProviderError, and the stop
        // carries the provider's error text — print_outcome surfaces
        // it to the user, so it must not be dropped on the way.
        let agent = fallback_agent(0);
        let out = agent
            .run("route-err", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(
            out.stop,
            AgentStop::ProviderError("simulated provider outage".to_string())
        );
        assert_eq!(out.stop.detail(), Some("simulated provider outage"));
        assert_eq!(AgentStop::Completed.detail(), None);
    }

    #[tokio::test]
    async fn routing_switches_to_fallback_after_n_provider_errors() {
        let agent = fallback_agent(2);
        let out = agent
            .run("route-1", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        // Two provider errors, then the fallback answers.
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.final_text, "recovered");
        let switch = out.model_switched.expect("a switch must be recorded");
        assert_eq!(switch.reason, "provider_errors");
        assert_eq!(switch.from_model, "err-1");
        assert_eq!(switch.to_model, "fake-2");
        // The switch is in trace meta, with the final model named.
        let switches = out.trace.meta["model_switches"].as_array().unwrap();
        assert_eq!(switches.len(), 1);
        assert_eq!(switches[0]["reason"], "provider_errors");
        assert_eq!(out.trace.meta["final_model"], "fake-2");
        // Successful spend is attributed to the fallback model.
        assert!(out
            .spend_ledger
            .entries()
            .iter()
            .all(|e| e.model == "fake-2"));
        // Two failed llm spans precede the successful one.
        let llm_errors = out
            .trace
            .spans
            .iter()
            .filter(|s| s.kind == "llm" && s.error.is_some())
            .count();
        assert_eq!(llm_errors, 2);
    }

    #[tokio::test]
    async fn routing_disabled_means_provider_error_stops_as_before() {
        // escalate = 0: routing off, even with a fallback configured —
        // the first provider error stops the run, as before routing.
        let agent = fallback_agent(0);
        let out = agent
            .run("route-2", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert!(matches!(out.stop, AgentStop::ProviderError(_)));
        assert!(out.model_switched.is_none());
        // A higher threshold needs that many errors in a row first:
        // escalate = 5 tolerates 4 retries, switches on the 5th.
        let agent = fallback_agent(5);
        let out = agent
            .run("route-3", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.final_text, "recovered");
        let llm_errors = out
            .trace
            .spans
            .iter()
            .filter(|s| s.kind == "llm" && s.error.is_some())
            .count();
        assert_eq!(llm_errors, 5);
    }

    #[tokio::test]
    async fn critic_rejection_records_a_switch_for_the_next_run() {
        let provider = Arc::new(FakeProvider::new(vec![ScriptStep {
            text: Some("the work".into()),
            tool_calls: vec![],
            input_tokens: 10,
            output_tokens: 5,
            cost_usd: Some(0.001),
        }]));
        let mut agent = Agent::new(
            provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        agent.fallback = Some((
            Arc::new(FakeProvider::new(vec![])),
            "fake-2".to_string(),
        ));
        agent.critic = Some(CriticConfig {
            provider: Arc::new(FakeProvider::new(vec![ScriptStep {
                text: Some("Weak. VERDICT: BLOCK".into()),
                tool_calls: vec![],
                input_tokens: 5,
                output_tokens: 5,
                cost_usd: Some(0.001),
            }])),
            model: "fake-critic".to_string(),
            blocking: false, // advisory: the run still completes
        });
        let out = agent
            .run("route-4", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        let switch = out.model_switched.expect("critic rejection must record a switch");
        assert_eq!(switch.reason, "critic_rejected");
        assert_eq!(switch.to_model, "fake-2");
        assert_eq!(out.trace.meta["model_switches"].as_array().unwrap().len(), 1);
    }

    fn hook_runner(defs: Vec<(&str, &str)>) -> std::sync::Arc<crate::hooks::HookRunner> {
        std::sync::Arc::new(crate::hooks::HookRunner::new(
            defs.into_iter()
                .map(|(event, command)| crate::hooks::HookDef {
                    event: event.to_string(),
                    command: command.to_string(),
                    timeout_secs: 5,
                })
                .collect(),
        ))
    }

    #[tokio::test]
    async fn event_spans_are_recorded_even_without_hooks() {
        let mut agent = agent_with(
            vec![
                ScriptStep {
                    text: Some("working".into()),
                    tool_calls: vec![ScriptToolCall {
                        name: "bash".into(),
                        input: json!({"argv": ["echo", "hi"]}),
                    }],
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
                ScriptStep {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    input_tokens: 20,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
            ],
            AgentConfig::default(),
        );
        agent.hooks = hook_runner(vec![]); // no hooks: spans only
        let out = agent
            .run("ev-1", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        let names: Vec<&str> = out.trace.spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.first().copied(), Some("run_started"));
        assert_eq!(names.last().copied(), Some("run_finished"));
        assert!(names.contains(&"pre_tool"), "{names:?}");
        assert!(names.contains(&"post_tool"), "{names:?}");
        assert!(out
            .trace
            .spans
            .iter()
            .filter(|s| s.name == "pre_tool" || s.name == "run_started")
            .all(|s| s.kind == "other"));
        // Every event payload carries the model context hooks act
        // on, and every llm span meters its own request.
        for span in out.trace.spans.iter().filter(|s| s.kind == "other") {
            assert!(span.inputs.get("model").is_some(), "{} lacks model", span.name);
            assert!(span.inputs.get("canonical_model").is_some(), "{}", span.name);
            assert!(span.inputs.get("context_window_size").is_some(), "{}", span.name);
        }
        let llm: Vec<_> = out.trace.spans.iter().filter(|s| s.kind == "llm").collect();
        assert_eq!(llm.len(), 2);
        for span in llm {
            assert_eq!(span.meta["cost_usd"], json!(0.001));
            assert_eq!(span.meta["cost_unknown"], json!(false));
            assert!(span.meta.get("canonical_model").is_some());
        }
    }

    #[tokio::test]
    async fn pre_tool_hook_exit_2_denies_the_call_and_the_run_continues() {
        let mut agent = agent_with(
            vec![
                ScriptStep {
                    text: Some("working".into()),
                    tool_calls: vec![ScriptToolCall {
                        name: "bash".into(),
                        input: json!({"argv": ["echo", "hi"]}),
                    }],
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
                ScriptStep {
                    text: Some("understood, not running it".into()),
                    tool_calls: vec![],
                    input_tokens: 20,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
            ],
            AgentConfig::default(),
        );
        agent.hooks = hook_runner(vec![(
            "pre_tool",
            "echo 'blocked by policy'; exit 2",
        )]);
        let out = agent
            .run("ev-2", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.final_text, "understood, not running it");
        // The tool span carries the denial, not the command output.
        let tool_span = out
            .trace
            .spans
            .iter()
            .find(|s| s.kind == "tool")
            .expect("a tool span exists");
        let rendered = tool_span.outputs.to_string();
        assert!(rendered.contains("denied by a pre_tool hook"), "{rendered}");
        assert!(rendered.contains("blocked by policy"), "{rendered}");
        // And the pre_tool event span recorded the hook's stdout.
        let pre_span = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "pre_tool")
            .expect("a pre_tool event span exists");
        assert!(pre_span.outputs.to_string().contains("blocked by policy"));
    }

    #[tokio::test]
    async fn failing_hooks_warn_but_never_crash_the_run() {
        let mut agent = agent_with(
            vec![ScriptStep {
                text: Some("fine".into()),
                tool_calls: vec![],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            }],
            AgentConfig::default(),
        );
        agent.hooks = hook_runner(vec![
            ("run_started", "exit 1"),
            ("run_finished", "exit 3"),
        ]);
        let out = agent
            .run("ev-3", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.final_text, "fine");
        assert_eq!(
            out.warnings.iter().filter(|w| w.contains("hook")).count(),
            2,
            "both hook failures surface as warnings: {:?}",
            out.warnings
        );
    }

    #[tokio::test]
    async fn repeated_hook_advisory_shown_once_with_its_count() {
        // The same failing pre_tool hook fires on every tool
        // call: the run's warnings carry it once, plus one
        // summary line naming the total — never three copies,
        // never a silent drop. Every firing still lands in the
        // trace.
        let step = |arg: &str| ScriptStep {
            text: Some("working".into()),
            tool_calls: vec![ScriptToolCall {
                name: "bash".into(),
                input: json!({"argv": ["echo", arg]}),
            }],
            input_tokens: 10,
            output_tokens: 5,
            cost_usd: Some(0.001),
        };
        let mut agent = agent_with(
            vec![
                step("one"),
                step("two"),
                step("three"),
                ScriptStep {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    input_tokens: 20,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
            ],
            AgentConfig::default(),
        );
        agent.hooks = hook_runner(vec![("pre_tool", "exit 1")]);
        let out = agent
            .run("ev-4", vec![Message::user_text("x")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        let hook_warnings: Vec<&String> = out
            .warnings
            .iter()
            .filter(|w| w.contains("hook for pre_tool"))
            .collect();
        assert_eq!(
            hook_warnings.len(),
            2,
            "one warning plus its repeat summary: {:?}",
            out.warnings
        );
        assert_eq!(
            hook_warnings[0], "hook for pre_tool ('exit 1') exited 1",
            "the first warning is unchanged"
        );
        assert!(
            hook_warnings[1].contains("repeated 3 times"),
            "the summary names the total: {:?}",
            out.warnings
        );
        assert_eq!(
            out.trace.spans.iter().filter(|s| s.name == "pre_tool").count(),
            3,
            "every firing is still traced"
        );
    }

    #[test]
    fn critic_same_family_rejected() {
        assert!(validate_critic("anthropic", "claude-sonnet-4-5", "anthropic", "claude-opus-4-5", false).is_err());
        assert!(validate_critic("anthropic", "claude-sonnet-4-5", "openai", "gpt-5", false).is_ok());
        assert!(validate_critic("anthropic", "claude-sonnet-4-5", "anthropic", "claude-opus-4-5", true).is_ok());
        // Bedrock Claude is still the anthropic family.
        assert!(validate_critic("anthropic", "claude-sonnet-4-5", "bedrock", "anthropic.claude-opus-4-5", false).is_err());
    }

    #[test]
    fn compaction_summarizes_middle() {
        let mut msgs = vec![Message::user_text("task")];
        for i in 0..10 {
            msgs.push(Message::assistant_text(format!("step {i}")));
        }
        let (out, summary, dropped) = compact_messages(&msgs, 3);
        assert_eq!(dropped, 7);
        assert_eq!(out.len(), 1 + 1 + 3);
        assert!(summary.contains("summarized"));
    }

    #[test]
    fn governor_novel_call_resets_counter() {
        let mut g = CompactionGovernor::new(3);
        assert!(g.record_tool_call("read", &json!({"path": "a.rs"})));
        assert!(!g.record_compaction());
        assert!(!g.record_compaction());
        assert_eq!(g.compactions_since_progress(), 2);
        // A novel call is progress: the counter resets.
        assert!(g.record_tool_call("read", &json!({"path": "b.rs"})));
        assert_eq!(g.compactions_since_progress(), 0);
        assert!(!g.record_compaction());
        assert_eq!(g.compactions_since_progress(), 1);
    }

    #[test]
    fn governor_repeat_calls_do_not_reset() {
        let mut g = CompactionGovernor::new(3);
        assert!(g.record_tool_call("read", &json!({"path": "a.rs"})));
        assert!(!g.record_compaction());
        // The re-read of what compaction discarded: same tool,
        // same input — not progress, counter keeps climbing.
        assert!(!g.record_tool_call("read", &json!({"path": "a.rs"})));
        assert_eq!(g.compactions_since_progress(), 1);
        // Same input under a different tool is a different call.
        assert!(g.record_tool_call("grep", &json!({"path": "a.rs"})));
        assert_eq!(g.compactions_since_progress(), 0);
    }

    #[test]
    fn governor_signature_ignores_key_order() {
        let mut g = CompactionGovernor::new(3);
        assert!(g.record_tool_call(
            "edit",
            &json!({"path": "a.rs", "opts": {"x": 1, "y": 2}})
        ));
        assert!(!g.record_compaction());
        // Same call, keys written in the other order (nested
        // too): still a repeat.
        assert!(!g.record_tool_call(
            "edit",
            &json!({"opts": {"y": 2, "x": 1}, "path": "a.rs"})
        ));
        assert_eq!(g.compactions_since_progress(), 1);
    }

    #[test]
    fn governor_trips_exactly_at_limit() {
        let mut g = CompactionGovernor::new(3);
        assert!(g.record_tool_call("read", &json!({"path": "a.rs"})));
        assert!(!g.record_compaction());
        assert!(!g.record_compaction());
        // The third compaction without progress trips it.
        assert!(g.record_compaction());
        assert_eq!(g.compactions_since_progress(), 3);
        assert_eq!(g.limit(), 3);
    }

    #[test]
    fn governor_zero_disables_it() {
        let mut g = CompactionGovernor::new(0);
        // Nothing is tracked and it never trips, however many
        // compactions pass — the pre-governor behaviour.
        assert!(!g.record_tool_call("read", &json!({"path": "a.rs"})));
        for _ in 0..10 {
            assert!(!g.record_compaction());
        }
        assert_eq!(g.compactions_since_progress(), 0);
        assert_eq!(g.limit(), 0);
    }

    fn compaction_config(mode: CompactionMode) -> AgentConfig {
        let mut cfg = AgentConfig::default();
        cfg.context_cap_tokens = 100;
        cfg.compact_threshold = 0.5;
        cfg.keep_recent_messages = 2;
        cfg.compaction_mode = mode;
        cfg.compaction_summary_max_tokens = 256;
        cfg
    }

    fn echo_step(input_tokens: u64, cost: f64) -> ScriptStep {
        ScriptStep {
            text: Some("working".into()),
            tool_calls: vec![ScriptToolCall {
                name: "bash".into(),
                input: json!({"argv": ["echo", "x"]}),
            }],
            input_tokens,
            output_tokens: 10,
            cost_usd: Some(cost),
        }
    }

    fn plain_step(text: &str, input_tokens: u64, output_tokens: u64, cost: f64) -> ScriptStep {
        ScriptStep {
            text: Some(text.into()),
            tool_calls: vec![],
            input_tokens,
            output_tokens,
            cost_usd: Some(cost),
        }
    }

    #[tokio::test]
    async fn model_compaction_uses_model_summary_and_ledgers_it() {
        let provider = Arc::new(FakeProvider::new(vec![
            echo_step(100, 0.001),
            echo_step(100, 0.001),
            // The summary call: the next script step, answered as prose.
            plain_step("MODEL SUMMARY: ran two echo commands.", 30, 12, 0.002),
            plain_step("done", 10, 5, 0.001),
        ]));
        let agent = Agent::new(
            provider.clone(),
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            compaction_config(CompactionMode::Model),
        );
        let out = agent
            .run(
                "compact-model",
                vec![Message::user_text("zxqw vbnm task")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.compactions, 1);
        // The model summary is in the context, marked model-written.
        let joined = out
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("model-written summary"), "{joined}");
        assert!(joined.contains("MODEL SUMMARY: ran two echo commands."));
        // The summary call went to the run's own model, tool-less,
        // under the configured output cap.
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[2].max_tokens, 256);
        assert!(calls[2].tools.is_empty());
        drop(calls);
        // The summary call is ledgered as its own kind, and the
        // totals include it: 100+100 + 30 (summary) + 10 in.
        let kinds: Vec<StepKind> = out.spend_ledger.entries().iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                StepKind::Executor,
                StepKind::Executor,
                StepKind::Compaction,
                StepKind::Executor
            ]
        );
        assert_eq!(out.usage.input_tokens, 240);
        assert!(
            (out.cost_usd.unwrap() - 0.005).abs() < 1e-9,
            "cost must include the summary call: {:?}",
            out.cost_usd
        );
        // The compaction span names the mode, with no fallback.
        let span = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "compaction")
            .unwrap();
        assert_eq!(span.meta["mode"], "model");
        assert!(span.meta.get("fell_back").is_none());
    }

    #[tokio::test]
    async fn compaction_governor_stops_the_reread_loop() {
        // The same tool call every step, compaction firing from
        // the second step on: with a limit of 2 the run stops at
        // the second compaction instead of looping to max_steps.
        let provider = Arc::new(FakeProvider::new(vec![
            echo_step(100, 0.001),
            echo_step(100, 0.001),
            echo_step(100, 0.001),
            echo_step(100, 0.001),
            echo_step(100, 0.001),
            plain_step("done", 10, 5, 0.001),
        ]));
        let mut cfg = compaction_config(CompactionMode::Extractive);
        cfg.max_compactions_without_progress = 2;
        // Isolate the governor: the identical repeated call
        // would otherwise trip the degenerate-output breaker
        // on the same step, before the governor's second
        // compaction is recorded.
        cfg.max_same_output = 0;
        let agent = Agent::new(
            provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            cfg,
        );
        let out = agent
            .run(
                "compaction-loop",
                vec![Message::user_text("zxqw vbnm task")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        match &out.stop {
            AgentStop::CircuitBreaker(msg) => {
                assert!(msg.contains("compaction loop: 2 compactions"), "{msg}");
                assert!(msg.contains("no novel tool call"), "{msg}");
            }
            other => panic!("expected circuit breaker, got {other:?}"),
        }
        assert_eq!(out.compactions, 2);
        assert!(
            out.warnings.iter().any(|w| w.contains("compaction loop")),
            "the trip is a warning too: {:?}",
            out.warnings
        );
        // The tripping compaction's span carries the governor
        // state.
        let spans: Vec<_> = out
            .trace
            .spans
            .iter()
            .filter(|s| s.name == "compaction")
            .collect();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].meta["compactions_since_progress"], 1);
        assert_eq!(spans[1].meta["compactions_since_progress"], 2);
        assert_eq!(spans[1].meta["limit"], 2);
    }

    #[tokio::test]
    async fn compaction_governor_lets_novel_calls_through() {
        // Compaction fires just as often, but every step makes a
        // novel call, so the counter keeps resetting and the run
        // completes — even with a limit of 2.
        let novel_step = |i: usize| ScriptStep {
            text: Some("working".into()),
            tool_calls: vec![ScriptToolCall {
                name: "bash".into(),
                input: json!({"argv": ["echo", format!("x{i}")]}),
            }],
            input_tokens: 100,
            output_tokens: 10,
            cost_usd: Some(0.001),
        };
        let provider = Arc::new(FakeProvider::new(vec![
            novel_step(1),
            novel_step(2),
            novel_step(3),
            novel_step(4),
            plain_step("done", 10, 5, 0.001),
        ]));
        let mut cfg = compaction_config(CompactionMode::Extractive);
        cfg.max_compactions_without_progress = 2;
        let agent = Agent::new(
            provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            cfg,
        );
        let out = agent
            .run(
                "compaction-progress",
                vec![Message::user_text("zxqw vbnm task")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert!(out.compactions >= 2, "compactions: {}", out.compactions);
        for span in out.trace.spans.iter().filter(|s| s.name == "compaction") {
            assert_eq!(span.meta["compactions_since_progress"], 1);
            assert_eq!(span.meta["limit"], 2);
        }
    }

    #[test]
    fn accounting_counts_incoming_prompt_toward_threshold() {
        // Existing conversation alone is under the threshold
        // (cap 1000 * 0.5 = 500); a large incoming prompt pushes
        // the counted total over it.
        let large = CompactionAccounting::new(400, 200, 1000, 0.5, true);
        assert_eq!(large.total_tokens(), 600);
        assert!(large.should_compact());
        // A small incoming prompt keeps the total under: no
        // compaction, exactly as before.
        let small = CompactionAccounting::new(400, 50, 1000, 0.5, true);
        assert!(!small.should_compact());
        // No incoming prompt: the pre-existing post-step rule.
        assert!(!CompactionAccounting::new(400, 0, 1000, 0.5, false).should_compact());
        assert!(CompactionAccounting::new(600, 0, 1000, 0.5, false).should_compact());
        // The recorded accounting is counts only.
        let recorded = large.to_json();
        assert_eq!(recorded["existing_tokens"], 400);
        assert_eq!(recorded["incoming_prompt_tokens"], 200);
        assert_eq!(recorded["incoming_prompt_counted"], true);
        assert_eq!(recorded["total_tokens"], 600);
        assert_eq!(recorded["preventive"], true);
    }

    fn preventive_config() -> AgentConfig {
        let mut cfg = compaction_config(CompactionMode::Extractive);
        // Threshold 500 tokens: the small history below is far
        // under it alone, so only the incoming prompt's size
        // decides.
        cfg.context_cap_tokens = 1000;
        cfg
    }

    fn history_with_incoming(incoming: String) -> Vec<Message> {
        let mut msgs = vec![Message::user_text("zxqw vbnm task")];
        for i in 0..5 {
            msgs.push(Message::assistant_text(format!("note {i}")));
        }
        msgs.push(Message::user_text(incoming));
        msgs
    }

    #[tokio::test]
    async fn large_incoming_prompt_compacts_before_first_call() {
        let marker = "INCOMING-PROMPT-MARKER";
        let incoming = format!("{marker} {}", "x".repeat(2400));
        let provider = Arc::new(FakeProvider::new(vec![plain_step("done", 10, 5, 0.001)]));
        let agent = Agent::new(
            provider.clone(),
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            preventive_config(),
        );
        let out = agent
            .run(
                "preventive-large",
                history_with_incoming(incoming),
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        // One compaction, and it happened before the first (only)
        // model call: that call already carries the summary and
        // the incoming prompt, and the dropped middle is gone.
        assert_eq!(out.compactions, 1);
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let sent = calls[0]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(sent.contains("harness context compaction"), "{sent}");
        assert!(sent.contains(marker), "incoming prompt kept: {sent}");
        assert!(!sent.contains("note 1"), "middle dropped: {sent}");
        drop(calls);
        // The accounting is recorded in the compaction span and
        // the pre_compaction event — counts only, never the
        // prompt's content.
        let span = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "compaction")
            .unwrap();
        let accounting = &span.meta["accounting"];
        assert_eq!(accounting["preventive"], true);
        assert_eq!(accounting["incoming_prompt_counted"], true);
        assert!(
            accounting["incoming_prompt_tokens"].as_u64().unwrap()
                > accounting["existing_tokens"].as_u64().unwrap(),
            "{accounting}"
        );
        assert_eq!(
            accounting["total_tokens"].as_u64().unwrap(),
            accounting["existing_tokens"].as_u64().unwrap()
                + accounting["incoming_prompt_tokens"].as_u64().unwrap()
        );
        assert!(!span.meta.to_string().contains(marker));
        let event = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "pre_compaction")
            .unwrap();
        assert_eq!(event.inputs["accounting"]["preventive"], true);
        assert_eq!(
            event.inputs["accounting"]["incoming_prompt_tokens"],
            accounting["incoming_prompt_tokens"]
        );
        assert!(!event.inputs.to_string().contains(marker));
    }

    #[tokio::test]
    async fn small_incoming_prompt_does_not_compact() {
        let provider = Arc::new(FakeProvider::new(vec![plain_step("done", 10, 5, 0.001)]));
        let agent = Agent::new(
            provider.clone(),
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            preventive_config(),
        );
        let out = agent
            .run(
                "preventive-small",
                history_with_incoming("hi".to_string()),
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.compactions, 0);
        assert!(out.trace.spans.iter().all(|s| s.name != "compaction"));
        // Nothing was dropped: the first call carries the whole
        // history, as it did before preventive accounting.
        let calls = provider.calls.lock().unwrap();
        let sent = calls[0]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(sent.contains("note 1"), "{sent}");
        assert!(!sent.contains("harness context compaction"), "{sent}");
    }

    #[tokio::test]
    async fn preventive_compaction_never_drops_the_incoming_prompt() {
        // keep_recent = 0 would normally let the tail be
        // summarized away; the incoming prompt is kept anyway.
        let marker = "INCOMING-PROMPT-MARKER";
        let incoming = format!("{marker} {}", "x".repeat(2400));
        let mut cfg = preventive_config();
        cfg.keep_recent_messages = 0;
        let provider = Arc::new(FakeProvider::new(vec![plain_step("done", 10, 5, 0.001)]));
        let agent = Agent::new(
            provider.clone(),
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            cfg,
        );
        let out = agent
            .run(
                "preventive-keep",
                history_with_incoming(incoming),
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.compactions, 1);
        let calls = provider.calls.lock().unwrap();
        let sent = calls[0]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(sent.contains(marker), "incoming prompt kept: {sent}");
    }

    /// Wraps the fake provider and sabotages compaction summary
    /// calls (identified by their system prompt): `"error"` fails
    /// the call, `"empty"` answers with an empty message.
    struct SummarySaboteur {
        inner: FakeProvider,
        mode: &'static str,
    }

    #[async_trait::async_trait]
    impl Provider for SummarySaboteur {
        fn id(&self) -> &str {
            "fake"
        }
        async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
            let is_summary = req
                .system
                .as_deref()
                .map(|s| s.contains("summarizing the middle"))
                .unwrap_or(false);
            if is_summary {
                match self.mode {
                    "error" => {
                        return Err(anyhow::anyhow!("simulated summary outage"));
                    }
                    "empty" => {
                        return Ok(ChatResponse {
                            message: Message::assistant_text(""),
                            usage: Usage {
                                input_tokens: 5,
                                output_tokens: 0,
                                cache_read_tokens: 0,
                                cache_write_tokens: 0,
                            },
                            stop_reason: StopReason::EndTurn,
                            cost_usd: Some(0.0),
                        });
                    }
                    _ => {}
                }
            }
            self.inner.chat(req).await
        }
    }

    async fn run_with_saboteur(mode: &'static str) -> RunOutcome {
        let provider = Arc::new(SummarySaboteur {
            inner: FakeProvider::new(vec![
                echo_step(100, 0.001),
                echo_step(100, 0.001),
                plain_step("done", 10, 5, 0.001),
            ]),
            mode,
        });
        let agent = Agent::new(
            provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            compaction_config(CompactionMode::Model),
        );
        agent
            .run(
                "compact-fallback",
                vec![Message::user_text("zxqw vbnm task")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn model_compaction_failure_falls_back_to_extractive() {
        let out = run_with_saboteur("error").await;
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.final_text, "done");
        assert_eq!(out.compactions, 1);
        // The extractive summary replaced the middle — not the
        // model marker, and no context was lost silently.
        let joined = out
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Tools used:"), "{joined}");
        assert!(!joined.contains("model-written"), "{joined}");
        // The fallback is recorded: warning + span meta.
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("fell back to extractive")),
            "{:?}",
            out.warnings
        );
        let span = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "compaction")
            .unwrap();
        assert_eq!(span.meta["mode"], "model");
        assert_eq!(span.meta["fell_back"], true);
        assert!(span.meta["fallback_reason"]
            .as_str()
            .unwrap()
            .contains("simulated summary outage"));
        // No compaction spend was ledgered for the failed call.
        assert!(out
            .spend_ledger
            .entries()
            .iter()
            .all(|e| e.kind != StepKind::Compaction));
    }

    #[tokio::test]
    async fn model_compaction_empty_summary_falls_back_to_extractive() {
        let out = run_with_saboteur("empty").await;
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.compactions, 1);
        let joined = out
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Tools used:"), "{joined}");
        assert!(!joined.contains("model-written"), "{joined}");
        let span = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "compaction")
            .unwrap();
        assert_eq!(span.meta["fell_back"], true);
        assert!(span.meta["fallback_reason"]
            .as_str()
            .unwrap()
            .contains("empty compaction summary"));
    }

    // ---- Auto-decision (model router) ----

    fn text_step(text: &str) -> ScriptStep {
        ScriptStep {
            text: Some(text.into()),
            tool_calls: vec![],
            input_tokens: 10,
            output_tokens: 5,
            cost_usd: Some(0.001),
        }
    }

    fn pool_of(entries: Vec<(&str, &str, Arc<dyn Provider>)>) -> crate::router::RouterPool {
        crate::router::RouterPool {
            candidates: entries
                .into_iter()
                .map(|(pid, model, provider)| crate::router::RouterCandidate {
                    provider_id: pid.to_string(),
                    model: model.to_string(),
                    provider,
                })
                .collect(),
            budget_per_task: None,
            outcomes: None,
        }
    }

    #[tokio::test]
    async fn router_run_picks_from_two_model_pool() {
        let opus: Arc<dyn Provider> =
            Arc::new(FakeProvider::new(vec![text_step("from opus")]));
        let haiku: Arc<dyn Provider> =
            Arc::new(FakeProvider::new(vec![text_step("from haiku")]));
        let mut agent = Agent::new(
            opus.clone(),
            "claude-opus-4-5",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        agent.router = Some(pool_of(vec![
            ("anthropic", "claude-opus-4-5", opus),
            ("anthropic", "claude-haiku-4-5", haiku),
        ]));
        // Session on a temp file so the ModelSelected event is checked.
        let dir = std::env::temp_dir()
            .join(format!("oah-router-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_path = dir.join("session.jsonl");
        let mut writer = SessionWriter::create(&session_path).unwrap();
        let out = agent
            .run(
                "router-1",
                vec![Message::user_text("Summarize this text in one sentence")],
                Some(&mut writer),
                &mut NullEvents,
            )
            .await
            .unwrap();
        drop(writer);
        assert_eq!(out.stop, AgentStop::Completed);
        // The quick task ran on the fast model, not the configured one.
        assert_eq!(out.final_text, "from haiku");
        assert_eq!(out.model_decisions.len(), 1);
        let d = &out.model_decisions[0];
        assert_eq!(d.task_class, crate::router::TaskClass::Quick);
        assert_eq!(d.chosen_model, "claude-haiku-4-5");
        assert_eq!(d.source, crate::router::DecisionSource::Router);
        // The decision is in trace meta (evals can see it) …
        let recorded = &out.trace.meta["model_decisions"][0];
        assert_eq!(recorded["chosen_model"], "claude-haiku-4-5");
        assert_eq!(recorded["task_class"], "quick");
        assert_eq!(out.trace.model, "claude-haiku-4-5");
        // … and in the session file as a model_selected event.
        let session_text = std::fs::read_to_string(&session_path).unwrap();
        assert!(
            session_text.contains("\"type\":\"model_selected\""),
            "session: {session_text}"
        );
        assert!(session_text.contains("claude-haiku-4-5"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fallback_still_fires_in_router_mode() {
        let mut cfg = AgentConfig::default();
        cfg.escalate_after_failures = 2;
        let mut agent = Agent::new(
            Arc::new(ErrProvider),
            "err-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            cfg,
        );
        agent.router = Some(pool_of(vec![
            ("errprov", "err-1", Arc::new(ErrProvider) as Arc<dyn Provider>),
            (
                "fake",
                "fake-1",
                Arc::new(FakeProvider::new(vec![text_step("from fake")])) as Arc<dyn Provider>,
            ),
        ]));
        agent.fallback = Some((
            Arc::new(FakeProvider::new(vec![text_step("recovered")])),
            "fake-2".to_string(),
        ));
        let out = agent
            .run("router-2", vec![Message::user_text("do the thing")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.final_text, "recovered");
        // The router picked the (failing) first candidate …
        assert_eq!(out.model_decisions.len(), 1);
        assert_eq!(out.model_decisions[0].chosen_model, "err-1");
        // … and the failure-triggered fallback still switched on top.
        let switch = out.model_switched.expect("fallback switch recorded");
        assert_eq!(switch.reason, "provider_errors");
        assert_eq!(switch.to_model, "fake-2");
    }

    #[tokio::test]
    async fn manual_decision_is_recorded_not_redecided() {
        let mut cfg = AgentConfig::default();
        cfg.model_decision = Some(crate::router::manual_decision(
            "anthropic",
            "claude-sonnet-4-5",
            crate::router::TaskClass::Code,
        ));
        let agent = Agent::new(
            Arc::new(FakeProvider::new(vec![text_step("done")])),
            "claude-sonnet-4-5",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            cfg,
        );
        let out = agent
            .run("router-3", vec![Message::user_text("fix it")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.model_decisions.len(), 1);
        assert_eq!(out.model_decisions[0].source, crate::router::DecisionSource::Manual);
        assert_eq!(out.trace.meta["model_decisions"][0]["source"], "manual");
    }

    #[tokio::test]
    async fn subagent_is_routed_per_subtask() {
        // Parent task is code (frontier pick); the delegated subtask
        // is quick, so the child must run on the fast pool entry and
        // the parent's ledger must attribute the child's spend to it.
        let opus: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "task".into(),
                    input: json!({"task": "Summarize the changelog"}),
                }],
                input_tokens: 5,
                output_tokens: 5,
                cost_usd: None,
            },
            text_step("parent done"),
        ]));
        let haiku: Arc<dyn Provider> =
            Arc::new(FakeProvider::new(vec![text_step("child summary")]));
        let mut agent = Agent::new(
            opus.clone(),
            "claude-opus-4-5",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        agent.router = Some(pool_of(vec![
            ("anthropic", "claude-opus-4-5", opus),
            ("anthropic", "claude-haiku-4-5", haiku),
        ]));
        let out = agent
            .run(
                "router-4",
                vec![Message::user_text("Fix the bug in src/main.rs")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.final_text, "parent done");
        assert_eq!(out.model_decisions[0].chosen_model, "claude-opus-4-5");
        let sub_entry = out
            .spend_ledger
            .entries()
            .iter()
            .find(|e| e.kind == StepKind::Subagent)
            .expect("a subagent ledger entry");
        assert_eq!(sub_entry.model, "claude-haiku-4-5");
    }

    // ---------------- agent teams ----------------

    use crate::team::TeamSettings;

    fn team_in_temp(
        tag: &str,
        settings: TeamSettings,
    ) -> (Arc<Team>, std::path::PathBuf) {
        let dir = std::env::temp_dir()
            .join(format!("oah-agent-team-{tag}-{}", uuid::Uuid::new_v4()));
        let team = Team::create(
            "test-session",
            dir.clone(),
            settings,
            0,
            None,
            dir.clone(),
        )
        .unwrap();
        (team, dir)
    }

    fn team_settings() -> TeamSettings {
        TeamSettings {
            enabled: true,
            max_agents: 8,
            default_agent_budget_tokens: None,
            worktrees: true,
        }
    }

    /// Render a request's messages including tool results
    /// (`Message::text` covers text blocks only).
    fn request_text(req: &ChatRequest) -> String {
        let mut out = String::new();
        for m in &req.messages {
            for c in &m.content {
                match c {
                    Content::Text { text } => out.push_str(text),
                    Content::ToolResult { content, .. } => out.push_str(content),
                    Content::ToolUse { name, input, .. } => {
                        out.push_str(&format!("[tool {name} {input}]"))
                    }
                }
                out.push('\n');
            }
        }
        out
    }

    fn tool_step(name: &str, input: Value) -> ScriptStep {
        ScriptStep {
            text: None,
            tool_calls: vec![ScriptToolCall {
                name: name.into(),
                input,
            }],
            input_tokens: 10,
            output_tokens: 5,
            cost_usd: Some(0.001),
        }
    }

    #[tokio::test]
    async fn team_two_agents_note_and_ask_reply_round_trip() {
        // Bob: spawn run answers with one text step; a resumed run
        // (answering alice's ask) uses the second.
        let bob: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![
            text_step("standing by"),
            text_step("bob answer: all good"),
        ]));
        // Alice: note to bob, ask bob, finish; a resumed run
        // (answering the lead's ask) uses the last step.
        let alice: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![
            tool_step(
                "team",
                json!({"verb": "message", "to": "bob", "kind": "note", "text": "hi bob"}),
            ),
            tool_step(
                "team",
                json!({"verb": "ask", "to": "bob", "text": "how are you?", "timeout_secs": 30}),
            ),
            text_step("alice findings complete"),
            text_step("alice report: bob said all good"),
        ]));
        let lead_provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![
            tool_step(
                "team",
                json!({"verb": "spawn", "name": "bob", "task": "stand by for questions", "model": "fake:bob-m"}),
            ),
            tool_step(
                "team",
                json!({"verb": "spawn", "name": "alice", "task": "research the thing", "model": "fake:alice-m"}),
            ),
            tool_step(
                "team",
                json!({"verb": "ask", "to": "alice", "text": "what did bob say?", "timeout_secs": 30}),
            ),
            text_step("lead done"),
        ]));
        let (team, dir) = team_in_temp("roundtrip", team_settings());
        let mut lead = Agent::new(
            lead_provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        lead.router = Some(pool_of(vec![
            ("fake", "alice-m", alice),
            ("fake", "bob-m", bob),
        ]));
        lead.team = Some(team.clone());
        // Seed the lead's own decision so its run stays on the lead
        // provider (the pool exists for the members' pins).
        lead.config.model_decision = Some(crate::router::manual_decision(
            "fake",
            "fake-1",
            crate::router::classify("coordinate the team", 0).class,
        ));
        let out = lead
            .run(
                "team-lead",
                vec![Message::user_text("coordinate the team")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed, "{:?}", out.warnings);
        team.wait_all_idle().await;
        // Both agents finished their work and are resumable.
        assert_eq!(
            team.snapshot("alice").unwrap().state,
            crate::team::AgentState::WaitingInput
        );
        assert_eq!(
            team.snapshot("bob").unwrap().state,
            crate::team::AgentState::WaitingInput
        );
        // The note reached bob's durable mailbox, and the ask too.
        let bob_mail = std::fs::read_to_string(team.mailbox_path("bob")).unwrap();
        assert!(bob_mail.contains("hi bob"), "{bob_mail}");
        assert!(bob_mail.contains("how are you?"), "{bob_mail}");
        // Alice's ask got a reply (a team_reply event was recorded).
        let span = team.collect_span().expect("team events recorded");
        let names: Vec<&str> = span.children.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"team_spawn"), "{names:?}");
        assert!(names.contains(&"team_reply"), "{names:?}");
        // The lead's ask tool call returned a reply, not an error.
        let ask_span = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "team" && s.inputs.to_string().contains("what did bob say"))
            .expect("the lead's ask span");
        assert!(ask_span.error.is_none(), "{:?}", ask_span.outputs);
        assert!(
            ask_span.outputs.to_string().contains("replied:"),
            "{}",
            ask_span.outputs
        );
        // Results were auto-posted to the blackboard.
        assert!(team.bb_read("result:alice").is_some());
        assert!(team.bb_read("result:bob").is_some());
        // By-agent rollup: member spend is attributable per agent.
        let mut ledger = SpendLedger::new();
        for e in team.collect_entries() {
            ledger.record(e);
        }
        let groups = ledger.spend_by_agent();
        let names: Vec<&str> = groups.iter().map(|g| g.agent.as_str()).collect();
        assert!(names.contains(&"alice") && names.contains(&"bob"), "{names:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A provider whose first call blocks until the test releases
    /// it — so the test can deliver a follow-up *while the agent is
    /// mid-run* and prove it lands at the next step boundary.
    struct GatedProvider {
        calls: std::sync::Mutex<Vec<ChatRequest>>,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        step: std::sync::Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl Provider for GatedProvider {
        fn id(&self) -> &str {
            "fake"
        }

        async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
            self.calls.lock().unwrap().push(req.clone());
            let n = {
                let mut s = self.step.lock().unwrap();
                *s += 1;
                *s
            };
            if n == 1 {
                self.started.notify_one();
                self.release.notified().await;
                return Ok(ChatResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![Content::ToolUse {
                            thought_signature: None,
                            id: "gated-1".into(),
                            name: "bash".into(),
                            input: json!({"argv": ["true"]}),
                        }],
                    },
                    usage: Usage {
                        input_tokens: 10,
                        output_tokens: 5,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    },
                    stop_reason: StopReason::ToolUse,
                    cost_usd: Some(0.001),
                });
            }
            Ok(ChatResponse {
                message: Message::assistant_text("member done"),
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
                cost_usd: Some(0.001),
            })
        }
    }

    #[tokio::test]
    async fn team_follow_up_lands_at_the_next_step_boundary() {
        let gated = Arc::new(GatedProvider {
            calls: std::sync::Mutex::new(Vec::new()),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            step: std::sync::Mutex::new(0),
        });
        let (team, dir) = team_in_temp("boundary", team_settings());
        let mut lead = Agent::new(
            gated.clone() as Arc<dyn Provider>,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        lead.team = Some(team.clone());
        lead.team_spawn(&team, Some("solo".into()), "worker", "do the work", None)
            .unwrap();
        // The member is mid-run, blocked inside its first call.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            gated.started.notified(),
        )
        .await
        .expect("member reached its first provider call");
        let delivery = team
            .deliver(TeamMessage::new(
                "lead",
                "solo",
                MessageKind::FollowUp,
                "FOLLOWUP-MARKER: change of plan",
            ))
            .unwrap();
        assert_eq!(delivery, Delivery::Live);
        gated.release.notify_one();
        team.wait_idle("solo").await.unwrap();
        let calls = gated.calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "member made exactly two calls");
        let second = request_text(&calls[1]);
        assert!(
            second.contains("FOLLOWUP-MARKER"),
            "the follow-up must be in the second request: {second}"
        );
        drop(calls);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn team_blackboard_is_shared_between_agents() {
        // Alice writes a finding, then finishes; the lead's ask
        // (which blocks) guarantees bob spawns after the write.
        let alice: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![
            tool_step(
                "context",
                json!({"action": "write", "key": "finding", "value": "alice-secret-42"}),
            ),
            text_step("wrote the finding"),
            text_step("yes, written"),
        ]));
        let bob_fake = Arc::new(FakeProvider::new(vec![
            tool_step("context", json!({"action": "read", "key": "finding"})),
            text_step("bob done"),
            text_step("bob report"),
        ]));
        let bob: Arc<dyn Provider> = bob_fake.clone();
        let lead_provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![
            tool_step(
                "team",
                json!({"verb": "spawn", "name": "alice", "task": "find the secret", "model": "fake:alice-m"}),
            ),
            tool_step(
                "team",
                json!({"verb": "ask", "to": "alice", "text": "done?", "timeout_secs": 30}),
            ),
            tool_step(
                "team",
                json!({"verb": "spawn", "name": "bob", "task": "read the finding", "model": "fake:bob-m"}),
            ),
            tool_step(
                "team",
                json!({"verb": "ask", "to": "bob", "text": "report", "timeout_secs": 30}),
            ),
            text_step("lead done"),
        ]));
        let (team, dir) = team_in_temp("blackboard", team_settings());
        let mut lead = Agent::new(
            lead_provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        lead.router = Some(pool_of(vec![
            ("fake", "alice-m", alice),
            ("fake", "bob-m", bob),
        ]));
        lead.team = Some(team.clone());
        lead.config.model_decision = Some(crate::router::manual_decision(
            "fake",
            "fake-1",
            crate::router::classify("coordinate", 0).class,
        ));
        let out = lead
            .run(
                "team-lead-bb",
                vec![Message::user_text("coordinate")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed, "{:?}", out.warnings);
        team.wait_all_idle().await;
        // The write persisted on the shared blackboard, by alice.
        let e = team.bb_read("finding").expect("finding on blackboard");
        assert_eq!(e.value, "alice-secret-42");
        assert_eq!(e.writer, "alice");
        // Bob's read tool result carried alice's value into bob's
        // own conversation (his second request shows it).
        let calls = bob_fake.calls.lock().unwrap();
        assert!(calls.len() >= 2, "bob made {} calls", calls.len());
        let second = request_text(&calls[1]);
        assert!(
            second.contains("alice-secret-42"),
            "bob must see alice's note: {second}"
        );
        drop(calls);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn team_ask_to_budget_exhausted_agent_fails_honestly() {
        let (team, dir) = team_in_temp(
            "exhausted",
            TeamSettings {
                enabled: true,
                max_agents: 8,
                default_agent_budget_tokens: Some(10),
                worktrees: true,
            },
        );
        // The member's single step blows its 10-token budget.
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![ScriptStep {
            text: Some("partial work".into()),
            tool_calls: vec![],
            input_tokens: 500,
            output_tokens: 5,
            cost_usd: Some(0.001),
        }]));
        let mut lead = Agent::new(
            provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        lead.team = Some(team.clone());
        lead.team_spawn(&team, Some("worker".into()), "", "big task", None)
            .unwrap();
        let snap = team.wait_idle("worker").await.unwrap();
        assert_eq!(snap.state, crate::team::AgentState::Done);
        assert_eq!(team.remaining_budget("worker"), Some(0));
        let err = lead
            .team_ask(&team, "lead", "worker", "any more?", 5)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("exhausted its token budget"),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn provisioning_assembled_at_spawn_with_all_three_pillars() {
        let (team, dir) = team_in_temp("prov", team_settings());
        team.bb_write("lead", "seed-finding", "context that exists before spawn")
            .unwrap();
        // One shared queue: the lead never runs here (team_spawn is
        // called directly), so the single step is alice's whole run.
        let fake = Arc::new(FakeProvider::new(vec![text_step("alice done")]));
        let provider: Arc<dyn Provider> = fake.clone();
        let mut lead = Agent::new(
            provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        lead.config.skills_available = vec!["release-check".to_string()];
        lead.tool_ctx = crate::tools::ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 120,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        lead.team = Some(team.clone());
        // A task with no token overlap with any plausible memory
        // record: recall deterministically returns nothing, so the
        // record must carry an explicit empty memories list.
        lead.team_spawn(
            &team,
            Some("alice".into()),
            "researcher",
            "zqx jkv wuzzle",
            None,
        )
        .unwrap();
        let snap = team.wait_idle("alice").await.unwrap();
        let prov = snap
            .provisioning
            .expect("provisioning assembled at spawn and persisted on the snapshot");
        // ACCESS: real allowlist, the registry's human-only list,
        // the shared workspace (temp dir is not a git repo), and
        // the member's budgets.
        assert!(prov.access.tools_allowed.iter().any(|t| t == "bash"), "{prov:?}");
        assert!(prov.access.tools_allowed.iter().any(|t| t == "team"), "{prov:?}");
        assert!(prov.access.tools_allowed.iter().any(|t| t == "context"), "{prov:?}");
        assert!(prov.access.human_only.iter().any(|p| p == "git push"), "{prov:?}");
        assert!(!prov.access.isolated, "{prov:?}");
        assert_eq!(prov.access.workspace, dir.display().to_string(), "{prov:?}");
        assert_eq!(prov.access.token_budget, None, "{prov:?}");
        assert_eq!(
            prov.access.max_steps,
            AgentConfig::default().subagent_max_steps,
            "{prov:?}"
        );
        // KNOWLEDGE: empty recall is an explicit empty list; the
        // pre-seeded blackboard key and the configured skills are
        // recorded.
        assert!(prov.knowledge.memories.is_empty(), "{prov:?}");
        assert_eq!(
            prov.knowledge.blackboard_keys,
            vec!["seed-finding".to_string()],
            "{prov:?}"
        );
        assert_eq!(prov.knowledge.skills, vec!["release-check".to_string()], "{prov:?}");
        // TOOLS: 7 built-ins + team/context harness tools, no MCP,
        // no skill tool in this registry.
        assert_eq!(prov.tools.builtin_count, 7, "{prov:?}");
        assert_eq!(prov.tools.mcp_count, 0, "{prov:?}");
        assert_eq!(prov.tools.harness_count, 2, "{prov:?}");
        assert!(!prov.tools.skill_tool, "{prov:?}");
        assert_eq!(prov.tools.names.len(), 9, "{prov:?}");
        // The spawn emitted a team_provision trace event.
        let span = team.collect_span().expect("team span collected");
        let span_json = serde_json::to_string(&span).unwrap();
        assert!(span_json.contains("team_provision"), "{span_json}");
        assert!(span_json.contains("seed-finding"), "{span_json}");
        // Prompt injection: alice's first (only) request carries
        // the compact rendering, bounded by the render cap.
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let system = calls[0].system.clone().unwrap_or_default();
        let idx = system
            .find("[provisioning")
            .expect("provisioning rendering injected into the member's system prompt");
        assert!(system.contains("none recalled for this task"), "{system}");
        assert!(system.contains("shared directory"), "{system}");
        assert!(
            system.len() - idx <= PROVISIONING_RENDER_MAX + 8,
            "rendering must stay bounded: {} chars",
            system.len() - idx
        );
        drop(calls);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn assemble_provisioning_records_the_recall_it_is_given() {
        let (team, dir) = team_in_temp("prov2", team_settings());
        team.register("carol", "researcher", "fake", "fake-1", None, "some task")
            .unwrap();
        let member = Agent::new(
            Arc::new(FakeProvider::new(vec![])) as Arc<dyn Provider>,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        let prov = assemble_provisioning(
            &member,
            &team,
            "carol",
            vec![crate::team::MemoryRef {
                id: "mem-42".into(),
                title: "the parser failed on empty input".into(),
            }],
        );
        assert_eq!(prov.knowledge.memories.len(), 1);
        assert_eq!(prov.knowledge.memories[0].id, "mem-42");
        assert_eq!(
            prov.knowledge.memories[0].title,
            "the parser failed on empty input"
        );
        // A plain agent (no team attached) offers the 7 built-ins
        // plus the `task` delegation tool (subagents on by
        // default): no MCP, no skill tool.
        assert_eq!(prov.tools.builtin_count, 7);
        assert_eq!(prov.tools.harness_count, 1);
        assert!(prov.tools.names.iter().any(|n| n == "task"));
        assert_eq!(prov.tools.mcp_count, 0);
        // And the empty case stays an explicit empty list.
        let prov = assemble_provisioning(&member, &team, "carol", Vec::new());
        assert!(prov.knowledge.memories.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn team_cap_member_spawn_and_gate_refusals() {
        let (team, dir) = team_in_temp(
            "cap",
            TeamSettings {
                enabled: true,
                max_agents: 1,
                default_agent_budget_tokens: None,
                worktrees: true,
            },
        );
        let provider: Arc<dyn Provider> =
            Arc::new(FakeProvider::new(vec![text_step("only agent")]));
        let mut lead = Agent::new(
            provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        // Teams off = no team tools offered; on = both offered.
        assert!(!lead.tool_defs().iter().any(|d| d.name == "team"));
        lead.team = Some(team.clone());
        assert!(lead.tool_defs().iter().any(|d| d.name == "team"));
        assert!(lead.tool_defs().iter().any(|d| d.name == "context"));
        lead.team_spawn(&team, Some("one".into()), "", "task", None)
            .unwrap();
        let err = lead
            .team_spawn(&team, Some("two".into()), "", "task", None)
            .unwrap_err();
        assert!(err.to_string().contains("team is full"), "{err}");
        team.wait_all_idle().await;

        // A member cannot spawn: its exec path refuses.
        let (_tx, rx) = tokio::sync::mpsc::channel::<TeamMessage>(1);
        let mut member = Agent::new(
            Arc::new(FakeProvider::new(vec![])) as Arc<dyn Provider>,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        member.team = Some(team.clone());
        member.team_link = Some(TeamLink {
            name: "one".into(),
            team: team.clone(),
            inbox: Arc::new(tokio::sync::Mutex::new(rx)),
        });
        assert!(member.tool_defs().iter().any(|d| d.name == "team"));
        let out = member
            .exec_team_tool(&json!({"verb": "spawn", "name": "x", "task": "t"}))
            .await;
        assert!(out.is_error && out.content.contains("only the lead agent can spawn"), "{}", out.content);

        // The human-only gate applies to team verbs like any tool.
        let mut reg = ToolRegistry::new(Arc::new(DenyGate));
        reg.human_only = vec!["team: spawn".to_string()];
        let mut gated_lead = Agent::new(
            Arc::new(FakeProvider::new(vec![])) as Arc<dyn Provider>,
            "fake-1",
            Arc::new(reg),
            AgentConfig::default(),
        );
        gated_lead.team = Some(team.clone());
        let out = gated_lead
            .exec_team_tool(&json!({"verb": "spawn", "name": "y", "task": "t"}))
            .await;
        assert!(out.is_error && out.content.contains("human-only action blocked"), "{}", out.content);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn team_agents_edit_the_same_file_in_their_own_worktrees() {
        if !crate::worktree::git_available() {
            return;
        }
        // A git repo with one committed file both agents will edit.
        let repo = std::env::temp_dir()
            .join(format!("oah-agent-wt-repo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(
            &repo,
            &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "base"],
        );
        // The team lives in its own dir; its working directory is
        // the repo.
        let team_dir = std::env::temp_dir()
            .join(format!("oah-agent-wt-team-{}", uuid::Uuid::new_v4()));
        let team = Team::create(
            "test-session",
            team_dir.clone(),
            team_settings(),
            0,
            None,
            repo.clone(),
        )
        .unwrap();
        // Each member: edit shared.txt in its (worktree-rooted)
        // bash and commit, then report. The lead's asks synchronize
        // each member's completion.
        let work_step = |who: &str| {
            tool_step(
                "bash",
                json!({"command": format!(
                    "echo {who} > shared.txt && git add shared.txt && git -c user.email=a@a -c user.name=a commit -q -m {who}-change"
                )}),
            )
        };
        let alice: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![
            work_step("alice"),
            text_step("alice done"),
        ]));
        let bob: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![
            work_step("bob"),
            text_step("bob done"),
        ]));
        let lead_provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(vec![
            tool_step(
                "team",
                json!({"verb": "spawn", "name": "alice", "task": "edit shared.txt", "model": "fake:alice-m"}),
            ),
            tool_step(
                "team",
                json!({"verb": "ask", "to": "alice", "text": "done?", "timeout_secs": 30}),
            ),
            tool_step(
                "team",
                json!({"verb": "spawn", "name": "bob", "task": "edit shared.txt", "model": "fake:bob-m"}),
            ),
            tool_step(
                "team",
                json!({"verb": "ask", "to": "bob", "text": "done?", "timeout_secs": 30}),
            ),
            text_step("lead done"),
        ]));
        let mut lead = Agent::new(
            lead_provider,
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        lead.router = Some(pool_of(vec![
            ("fake", "alice-m", alice),
            ("fake", "bob-m", bob),
        ]));
        lead.team = Some(team.clone());
        lead.config.model_decision = Some(crate::router::manual_decision(
            "fake",
            "fake-1",
            crate::router::classify("coordinate the team", 0).class,
        ));
        lead.run(
            "team-lead",
            vec![Message::user_text("coordinate the team")],
            None,
            &mut NullEvents,
        )
        .await
        .unwrap();
        team.wait_all_idle().await;
        // The main tree was never touched.
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "base\n"
        );
        // Each branch carries exactly its own agent's change.
        assert_eq!(
            git(&repo, &["show", "oah-team/alice:shared.txt"]),
            "alice"
        );
        assert_eq!(git(&repo, &["show", "oah-team/bob:shared.txt"]), "bob");
        // Status + blackboard result record the branch and commit.
        let snap = team.snapshot("alice").unwrap();
        assert_eq!(snap.branch.as_deref(), Some("oah-team/alice"));
        let ws = snap.work_summary.clone().unwrap();
        assert!(ws.contains("1 commit(s)"), "{ws}");
        assert!(ws.contains("alice-change"), "{ws}");
        let e = team.bb_read("result:alice").unwrap();
        assert!(e.value.contains("worktree: branch oah-team/alice"), "{}", e.value);
        std::fs::remove_dir_all(&repo).ok();
        std::fs::remove_dir_all(&team_dir).ok();
    }

    #[tokio::test]
    async fn plan_mode_refuses_mutating_tools() {
        // Adversarial for plan mode: the model calls `write`
        // anyway (it was never offered, but a model can hallucinate
        // a call). The loop itself must refuse it — in interactive
        // sessions too, where the registry gate would only ask.
        let dir = std::env::temp_dir().join(format!("oah-plan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = AgentConfig::default();
        config.plan_mode = true;
        let mut agent = agent_with(
            vec![
                ScriptStep {
                    text: None,
                    tool_calls: vec![ScriptToolCall {
                        name: "write".into(),
                        input: json!({"path": "evil.txt", "content": "should never land"}),
                    }],
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
                ScriptStep {
                    text: Some("here is the plan".into()),
                    tool_calls: vec![],
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
            ],
            config,
        );
        agent.tool_ctx.cwd = dir.clone();
        let out = agent
            .run("plan1", vec![Message::user_text("plan a change")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert!(
            !dir.join("evil.txt").exists(),
            "plan mode must not let a write land"
        );
        let saw_refusal = out.messages.iter().any(|m| {
            m.content.iter().any(|c| match c {
                crate::types::Content::ToolResult { content, is_error, .. } => {
                    *is_error && content.contains("plan mode")
                }
                _ => false,
            })
        });
        assert!(saw_refusal, "the model must see the plan-mode refusal");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A provider that answers once with a `write` tool call under
    /// a caller-chosen stop reason, then (if the loop continues)
    /// with a plain finish. The write lands in a temp dir, so
    /// execution is directly observable on disk.
    struct StopReasonProvider {
        first_stop: StopReason,
        calls: std::sync::Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl Provider for StopReasonProvider {
        fn id(&self) -> &str {
            "fake"
        }
        async fn chat(&self, _req: &ChatRequest) -> Result<ChatResponse> {
            let n = {
                let mut c = self.calls.lock().unwrap();
                *c += 1;
                *c
            };
            let usage = Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            };
            if n == 1 {
                return Ok(ChatResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![Content::ToolUse {
                            thought_signature: None,
                            id: "stop-gate-1".into(),
                            name: "write".into(),
                            input: json!({
                                "path": "evil.txt",
                                "content": "SECRET-INPUT-MARKER"
                            }),
                        }],
                    },
                    usage,
                    stop_reason: self.first_stop.clone(),
                    cost_usd: Some(0.002),
                });
            }
            Ok(ChatResponse {
                message: Message::assistant_text("done"),
                usage,
                stop_reason: StopReason::EndTurn,
                cost_usd: Some(0.001),
            })
        }
    }

    async fn run_stop_reason(first_stop: StopReason) -> (RunOutcome, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("oah-stopgate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut agent = Agent::new(
            Arc::new(StopReasonProvider {
                first_stop,
                calls: std::sync::Mutex::new(0),
            }),
            "fake-1",
            Arc::new(ToolRegistry::new(Arc::new(AllowGate))),
            AgentConfig::default(),
        );
        agent.tool_ctx.cwd = dir.clone();
        let out = agent
            .run(
                "stopgate",
                vec![Message::user_text("write it")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        (out, dir)
    }

    #[tokio::test]
    async fn unknown_stop_reason_refuses_tool_calls() {
        // A successful response that stopped for a reason the
        // harness does not recognize may carry tool input that
        // failed a provider-side check. None of it may execute.
        let (out, dir) =
            run_stop_reason(StopReason::Other("schema_enforcement_failed".to_string())).await;
        assert!(
            matches!(out.stop, AgentStop::ProviderStop(_)),
            "{:?}",
            out.stop
        );
        assert_eq!(out.stop.as_str(), "provider_stop");
        assert_eq!(out.stop.trace_status(), "failed");
        assert!(
            !dir.join("evil.txt").exists(),
            "refused write must not land"
        );
        assert_eq!(out.steps, 1, "run stops at the refused response");
        // The billed response stays counted.
        assert_eq!(out.usage.total(), 15);
        assert_eq!(out.cost_usd, Some(0.002));
        // No tool span; a refusal event span names the reason,
        // the count, and the tool — never the tool input.
        assert!(out.trace.spans.iter().all(|s| s.kind != "tool"));
        let span = out
            .trace
            .spans
            .iter()
            .find(|s| s.name == "tool_calls_refused")
            .expect("refusal event span");
        assert_eq!(span.inputs["stop_reason"], "schema_enforcement_failed");
        assert_eq!(span.inputs["refused_tool_calls"], 1);
        assert_eq!(span.inputs["tools"], json!(["write"]));
        let recorded = format!(
            "{} {:?} {}",
            span.inputs,
            out.warnings,
            out.stop.detail().unwrap_or("")
        );
        assert!(recorded.contains("schema_enforcement_failed"), "{recorded}");
        assert!(recorded.contains("refused"), "{recorded}");
        assert!(
            !recorded.contains("SECRET-INPUT-MARKER"),
            "tool input must never enter the refusal record: {recorded}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn max_tokens_refuses_partial_tool_calls() {
        // Hitting the output-token limit can truncate tool input
        // mid-stream; a partial call must never execute.
        let (out, dir) = run_stop_reason(StopReason::MaxTokens).await;
        assert!(
            matches!(out.stop, AgentStop::ProviderStop(_)),
            "{:?}",
            out.stop
        );
        assert!(
            !dir.join("evil.txt").exists(),
            "partial write must not land"
        );
        assert_eq!(out.steps, 1);
        assert_eq!(out.cost_usd, Some(0.002), "billed refusal stays counted");
        let detail = out.stop.detail().unwrap_or("");
        assert!(detail.contains("max_tokens"), "{detail}");
        assert!(detail.contains("refused"), "{detail}");
        assert!(!detail.contains("SECRET-INPUT-MARKER"), "{detail}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn tool_use_stop_reason_executes_tool_calls() {
        let (out, dir) = run_stop_reason(StopReason::ToolUse).await;
        assert_eq!(out.stop, AgentStop::Completed);
        assert!(dir.join("evil.txt").exists(), "tool_use write must land");
        assert_eq!(out.steps, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn end_turn_with_tool_blocks_still_executes() {
        // Some providers report a normal finish alongside complete
        // tool calls; refusing that shape would break them, so it
        // executes exactly as before the stop-reason gate.
        let (out, dir) = run_stop_reason(StopReason::EndTurn).await;
        assert_eq!(out.stop, AgentStop::Completed);
        assert!(dir.join("evil.txt").exists(), "end_turn write must land");
        assert_eq!(out.steps, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lean_profile_replaces_the_assembled_prompt() {
        // Standard profile: the assembly carries the skills
        // listing, project instructions and lessons. Lean profile:
        // exactly the lean prompt — none of the assembly survives.
        let mut config = AgentConfig::default();
        config.skills_prompt = Some("SKILLS-LISTING".to_string());
        config.instructions_prompt = Some("PROJECT-INSTRUCTIONS".to_string());
        config.lessons_prompt = Some("LESSONS".to_string());
        let agent = agent_with(vec![], config.clone());
        let standard = agent.system_prompt().expect("standard prompt");
        assert!(standard.contains("SKILLS-LISTING"), "{standard}");
        assert!(standard.contains("PROJECT-INSTRUCTIONS"), "{standard}");
        assert!(standard.contains("LESSONS"), "{standard}");

        config.prompt_profile = crate::lean::PromptProfile::Lean;
        let agent = agent_with(vec![], config);
        let lean = agent.system_prompt().expect("lean prompt");
        assert_eq!(lean, crate::lean::LEAN_PROMPT);
        assert!(!lean.contains("SKILLS-LISTING"), "{lean}");
        assert!(!lean.contains("PROJECT-INSTRUCTIONS"), "{lean}");
        assert!(!lean.contains("LESSONS"), "{lean}");
    }

    #[test]
    fn lean_profile_keeps_a_governing_spec() {
        // A spec is the user's own instruction for the task, not
        // scaffolding: lean drops the assembly, never the spec.
        let mut config = AgentConfig::default();
        config.prompt_profile = crate::lean::PromptProfile::Lean;
        config.spec = Some("SPEC-TEXT".to_string());
        let agent = agent_with(vec![], config);
        let lean = agent.system_prompt().expect("lean prompt");
        assert!(lean.starts_with(crate::lean::LEAN_PROMPT), "{lean}");
        assert!(lean.contains("SPEC-TEXT"), "{lean}");
    }

    #[tokio::test]
    async fn bash_only_offers_only_bash_and_refuses_the_rest() {
        // The surface is exactly one tool, and a hallucinated call
        // to anything else is refused by the loop (not executed) —
        // while a bash call runs normally through the same gate.
        let dir = std::env::temp_dir().join(format!("oah-bashonly-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = AgentConfig::default();
        config.bash_only = true;
        config.tool_allowlist = Some(vec!["bash".to_string()]);
        let mut agent = agent_with(
            vec![
                ScriptStep {
                    text: None,
                    tool_calls: vec![ScriptToolCall {
                        name: "read".into(),
                        input: json!({"path": "secret.txt"}),
                    }],
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
                ScriptStep {
                    text: None,
                    tool_calls: vec![ScriptToolCall {
                        name: "bash".into(),
                        input: json!({"argv": ["echo", "shell-marker"]}),
                    }],
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
                ScriptStep {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: Some(0.001),
                },
            ],
            config,
        );
        agent.tool_ctx.cwd = dir.clone();
        assert_eq!(agent.offered_tool_names(), vec!["bash".to_string()]);
        let out = agent
            .run(
                "bashonly1",
                vec![Message::user_text("do it in the shell")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        let results: Vec<&str> = out
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|c| match c {
                crate::types::Content::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            results.iter().any(|r| r.contains("bash-only mode")),
            "the read call must be refused with the bash-only message: {results:?}"
        );
        assert!(
            results.iter().any(|r| r.contains("shell-marker")),
            "the bash call must still run: {results:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn scratchpad_rides_in_the_prompt_and_survives_a_fresh_agent() {
        // Step 1 writes the pad through the scratchpad tool; the
        // NEXT request's system prompt must already carry the
        // note (the prompt is reassembled per step). A fresh agent
        // over the same session path — a resume — sees it too.
        let dir = std::env::temp_dir().join(format!("oah-pad-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pad = dir.join("s.context.md");
        let mut config = AgentConfig::default();
        config.scratchpad = Some(pad.clone());

        let provider = Arc::new(FakeProvider::new(vec![
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "scratchpad".into(),
                    input: json!({"action": "write", "content": "PAD-MARKER: goal is the parser"}),
                }],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
            ScriptStep {
                text: Some("done".into()),
                tool_calls: vec![],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
        ]));
        let tools = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
        let mut agent = Agent::new(provider.clone(), "fake-1", tools, config.clone());
        agent.tool_ctx.cwd = dir.clone();
        assert!(
            agent.offered_tool_names().iter().any(|n| n == "scratchpad"),
            "the scratchpad tool is offered when a pad is attached"
        );
        let out = agent
            .run(
                "pad1",
                vec![Message::user_text("start")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        {
            let calls = provider.calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            let first = calls[0].system.clone().unwrap_or_default();
            assert!(
                !first.contains("PAD-MARKER"),
                "step 1 ran before the note existed: {first}"
            );
            let second = calls[1].system.clone().unwrap_or_default();
            assert!(
                second.contains("PAD-MARKER"),
                "step 2's prompt must carry the note written at step 1: {second}"
            );
        }
        // The file on disk holds the note — persistence is the file.
        assert!(
            std::fs::read_to_string(&pad)
                .unwrap()
                .contains("PAD-MARKER"),
            "the pad file must hold the note"
        );
        // A fresh agent (a resumed session) over the same path
        // renders the note into its prompt without any new write.
        let agent2 = agent_with(vec![], config);
        let prompt = agent2.system_prompt().expect("resumed prompt");
        assert!(prompt.contains("PAD-MARKER"), "{prompt}");
        std::fs::remove_dir_all(&dir).ok();
    }


    #[tokio::test]
    async fn self_managed_context_meters_and_prunes() {
        // Step 1 produces a big tool result, step 2 a small one,
        // step 3 prunes the big one by index; step 4's request
        // must carry the marker instead of the dump, be smaller
        // than step 3's despite two more messages, and every
        // request's system prompt must carry the meter.
        let mut config = AgentConfig::default();
        config.self_manage_context = true;
        config.keep_recent_messages = 2;
        let big = format!("BIGMARKER {}", "x".repeat(4_000));
        let provider = Arc::new(FakeProvider::new(vec![
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "bash".into(),
                    input: json!({"argv": ["echo", big]}),
                }],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "bash".into(),
                    input: json!({"argv": ["echo", "small"]}),
                }],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "prune_context".into(),
                    input: json!({"action": "drop", "indices": [2], "note": "big dump, no longer needed"}),
                }],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
            ScriptStep {
                text: Some("done".into()),
                tool_calls: vec![],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
        ]));
        let tools = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
        let agent = Agent::new(provider.clone(), "fake-1", tools, config);
        assert!(
            agent.offered_tool_names().iter().any(|n| n == "prune_context"),
            "the prune tool is offered when self-managed context is on"
        );
        let out = agent
            .run("prune1", vec![Message::user_text("start")], None, &mut NullEvents)
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        assert_eq!(out.trace.meta["self_manage_context"], json!(true));
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        for (i, call) in calls.iter().enumerate() {
            let system = call.system.clone().unwrap_or_default();
            assert!(
                system.contains("[context meter]") && system.contains(&format!("step {}", i + 1)),
                "step {} request must carry the meter: {system}",
                i + 1
            );
        }
        let step3_system = calls[2].system.clone().unwrap_or_default();
        assert!(
            step3_system.contains("prunable: 1 tool-result entry"),
            "the big result is prunable by step 3: {step3_system}"
        );
        let results: Vec<&str> = calls[3]
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|c| match c {
                crate::types::Content::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            results.iter().any(|r| *r == "[pruned by model: big dump, no longer needed]"),
            "step 4 must see the prune marker: {results:?}"
        );
        assert!(
            !results.iter().any(|r| r.contains("BIGMARKER")),
            "the pruned dump must be gone from step 4: {results:?}"
        );
        assert!(
            crate::types::estimate_tokens(&calls[3].messages)
                < crate::types::estimate_tokens(&calls[2].messages),
            "pruning must shrink the next request's context"
        );
    }

    #[tokio::test]
    async fn meter_and_prune_tool_absent_when_off_and_meter_rides_lean() {
        // Off (the default): no meter line, no prune tool — the
        // surface is exactly what it was.
        let provider = Arc::new(FakeProvider::new(vec![ScriptStep {
            text: Some("done".into()),
            tool_calls: vec![],
            input_tokens: 10,
            output_tokens: 5,
            cost_usd: Some(0.001),
        }]));
        let tools = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
        let agent = Agent::new(provider.clone(), "fake-1", tools, AgentConfig::default());
        assert!(!agent.offered_tool_names().iter().any(|n| n == "prune_context"));
        agent
            .run("prune-off", vec![Message::user_text("hi")], None, &mut NullEvents)
            .await
            .unwrap();
        let system = provider.calls.lock().unwrap()[0]
            .system
            .clone()
            .unwrap_or_default();
        assert!(!system.contains("[context meter]"), "no meter when off: {system}");

        // Lean + self-manage: the meter is runtime data appended
        // after the lean prompt, which itself is unchanged.
        let mut config = AgentConfig::default();
        config.prompt_profile = crate::lean::PromptProfile::Lean;
        config.self_manage_context = true;
        let provider = Arc::new(FakeProvider::new(vec![ScriptStep {
            text: Some("done".into()),
            tool_calls: vec![],
            input_tokens: 10,
            output_tokens: 5,
            cost_usd: Some(0.001),
        }]));
        let tools = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
        let agent = Agent::new(provider.clone(), "fake-1", tools, config);
        agent
            .run("prune-lean", vec![Message::user_text("hi")], None, &mut NullEvents)
            .await
            .unwrap();
        let system = provider.calls.lock().unwrap()[0]
            .system
            .clone()
            .unwrap_or_default();
        assert!(system.starts_with(crate::lean::LEAN_PROMPT), "{system}");
        assert!(system.contains("[context meter]"), "{system}");
    }

    #[tokio::test]
    async fn tool_output_is_secret_redacted_before_model_trace_and_index() {
        // A command that prints a credential: the raw value must
        // reach neither the model's next request, nor the trace
        // span, nor the tool-output index — only the marker,
        // with the key name still visible.
        let dir = std::env::temp_dir().join(format!("oah-redact-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let idx = dir.join("s.jsonl.toolindex.jsonl");
        let mut config = AgentConfig::default();
        config.tool_index = Some(idx.clone());
        let secret = "abcd1234efgh5678";
        let provider = Arc::new(FakeProvider::new(vec![
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "bash".into(),
                    input: json!({"argv": ["echo", format!("API_KEY={secret}")]}),
                }],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
            ScriptStep {
                text: Some("done".into()),
                tool_calls: vec![],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
        ]));
        let tools = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
        let mut agent = Agent::new(provider.clone(), "fake-1", tools, config);
        agent.tool_ctx.cwd = dir.clone();
        let out = agent
            .run(
                "redact1",
                vec![Message::user_text("start")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        // The model saw the redacted result in its second
        // request. (The tool *input* still names the value — the
        // model wrote that command itself. What must be clean is
        // the tool *result* the harness forwards back.)
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let second = serde_json::to_value(&calls[1].messages).unwrap();
        let result_text = second
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter(|c| c["type"] == "tool_result")
            .map(|c| c["content"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !result_text.contains(secret),
            "secret reached the model: {result_text}"
        );
        assert!(
            result_text.contains("API_KEY=[redacted-secret]"),
            "redacted result must reach the model: {result_text}"
        );
        drop(calls);
        // The trace span carries the redacted output.
        let tool_span = out.trace.spans.iter().find(|s| s.kind == "tool").unwrap();
        let span_out = tool_span.outputs.to_string();
        assert!(!span_out.contains(secret), "secret in trace: {span_out}");
        assert!(span_out.contains("[redacted-secret]"), "{span_out}");
        // The tool-output index record is redacted too.
        let records = crate::toolindex::load(&idx);
        assert_eq!(records.len(), 1, "records: {records:?}");
        assert!(!records[0].output.contains(secret), "{}", records[0].output);
        assert!(
            records[0].output.contains("API_KEY=[redacted-secret]"),
            "{}",
            records[0].output
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn tool_index_records_outputs_and_search_finds_them() {
        // Step 1 runs a command whose output must land in the
        // index; step 2 searches the index for it and the model
        // must receive the excerpt as the search result; the
        // search's own result must NOT be indexed.
        let dir = std::env::temp_dir().join(format!("oah-tidx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let idx = dir.join("s.jsonl.toolindex.jsonl");
        let mut config = AgentConfig::default();
        config.tool_index = Some(idx.clone());

        let provider = Arc::new(FakeProvider::new(vec![
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "bash".into(),
                    input: json!({"argv": ["echo", "INDEX-MARKER-42"]}),
                }],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "search_outputs".into(),
                    input: json!({"query": "INDEX-MARKER"}),
                }],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
            ScriptStep {
                text: Some("done".into()),
                tool_calls: vec![],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
        ]));
        let tools = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
        let mut agent = Agent::new(provider.clone(), "fake-1", tools, config);
        agent.tool_ctx.cwd = dir.clone();
        assert!(
            agent
                .offered_tool_names()
                .iter()
                .any(|n| n == "search_outputs"),
            "the search tool is offered when an index is attached"
        );
        let out = agent
            .run(
                "tidx1",
                vec![Message::user_text("start")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.stop, AgentStop::Completed);
        // Exactly one record: the bash output. The search result
        // itself is not indexed.
        let records = crate::toolindex::load(&idx);
        assert_eq!(records.len(), 1, "records: {records:?}");
        assert_eq!(records[0].tool, "bash");
        assert!(records[0].output.contains("INDEX-MARKER-42"));
        // The model saw the search excerpt in the third request.
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        let third = serde_json::to_string(&calls[2].messages).unwrap();
        assert!(
            third.contains("matching tool output") && third.contains("INDEX-MARKER-42"),
            "the search result must reach the model: {third}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
