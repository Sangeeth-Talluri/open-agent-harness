//! Harness configuration (`oah.toml`).
//!
//! Loaded from `./oah.toml` first, then `~/.config/oah/config.toml`.
//! Every field is optional; CLI flags override the file.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::agent::AgentConfig;
use crate::verify::CheckDef;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    /// Explicit API key (lowest-friction, least preferred — prefer
    /// env vars or the credential store). Treated as a secret.
    pub api_key: Option<String>,
    pub max_steps: Option<usize>,
    pub max_consecutive_errors: Option<usize>,
    /// Degenerate-output breaker limit: stop after this many
    /// consecutive identical tool calls returning identical
    /// output. Default 3; 0 disables it.
    pub max_same_output: Option<usize>,
    pub token_budget: Option<u64>,
    pub cost_budget_usd: Option<f64>,
    pub context_cap_tokens: Option<u64>,
    /// Prompt caching on providers whose API needs explicit cache
    /// breakpoints (Anthropic). Default on; caching changes only
    /// the price of a request, never its response.
    pub prompt_cache: Option<bool>,
    pub subagent_context_cap_tokens: Option<u64>,
    pub require_spec: Option<bool>,
    pub spec_file: Option<String>,
    /// Replace the default human-only list when set.
    pub human_only: Option<Vec<String>>,
    /// Added to the human-only list.
    #[serde(default)]
    pub human_only_extra: Vec<String>,
    pub critic: Option<CriticSection>,
    pub team: Option<TeamSection>,
    /// `oah loop` defaults (`[loop]`).
    #[serde(default, rename = "loop")]
    pub loop_section: Option<LoopSection>,
    /// `oah auto` cap defaults (`[auto]`).
    #[serde(default, rename = "auto")]
    pub auto_section: Option<AutoSection>,
    pub orchestrator: Option<OrchestratorSection>,
    pub verify: Option<VerifySection>,
    pub compaction: Option<CompactionSection>,
    /// Prompt profile (`[prompt]`): `"auto"` (default,
    /// tier-aware), `"standard"` or `"lean"` — see `lean.rs`.
    pub prompt: Option<PromptSection>,
    /// Tool surface (`[tools]`): `"all"` (default) or
    /// `"bash-only"` — see `lean.rs`.
    pub tools: Option<ToolsSection>,
    /// Self-kept working context (`[context]`): the session
    /// scratchpad (`scratchpad.rs`), the tool-output index
    /// (`toolindex.rs`) and model-managed context
    /// (`selfcontext.rs`).
    pub context: Option<ContextSection>,
    pub sandbox: Option<SandboxSection>,
    /// Built-in code index (`[code]`): tree-sitter repo index
    /// refreshed automatically in Git repos, feeding the
    /// code_map / code_search / code_deps tools. See
    /// docs/CODE-INDEX.md.
    pub code: Option<CodeSection>,
    /// Per-turn file checkpoints for run/chat (default on).
    /// Set false to disable; see `oah rewind`.
    pub checkpoints: Option<bool>,
    pub eval: Option<EvalSection>,
    pub skills: Option<SkillsSection>,
    pub models: Option<ModelsSection>,
    /// User hooks (`[[hooks]]` entries): shell commands fired on
    /// lifecycle events. See `hooks.rs`.
    #[serde(default)]
    pub hooks: Vec<HookSection>,
    pub azure: Option<AzureSection>,
    #[serde(default)]
    pub checks: Vec<CheckDef>,
    /// MCP servers to connect at startup (see `tools::mcp`).
    /// ```toml
    /// [[mcp.servers]]
    /// name = "filesystem"
    /// command = "npx"
    /// args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
    /// ```
    #[serde(default)]
    pub mcp: McpSection,
    /// Path the config was loaded from (not serialized).
    #[serde(skip)]
    pub loaded_from: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpSection {
    #[serde(default)]
    pub servers: Vec<crate::tools::mcp::McpServerConfig>,
    /// Automatic pickup of MCP servers other tools configured on
    /// this machine (Claude Code, Cursor, Codex, project
    /// `.mcp.json` — see `docs/DISCOVERY.md`): at run/chat setup,
    /// discovered servers that apply to this project are loaded
    /// in memory alongside `servers`, with a stderr notice each.
    /// Default on; set `auto_discover = false` to opt out.
    /// `oah discover --import` is the explicit, permanent form.
    #[serde(default)]
    pub auto_discover: Option<bool>,
}

/// Per-role models for `oah orchestrate` (`[orchestrator]`).
///
/// ```toml
/// [orchestrator]
/// planner  = "anthropic:claude-opus-4-5"
/// executor = "anthropic:claude-sonnet-4-5"
/// verifier = "openai:gpt-5"
/// critic   = "google:gemini-2.5-pro"
/// ```
///
/// Every field is optional and names a `"<provider>:<model>"`.
/// Roles without a pin use the run's resolved provider/model —
/// exactly the pre-existing behaviour. Precedence: explicit pin >
/// router pick > primary/default (the router does not route
/// orchestrate phase agents today, so for orchestrate the order
/// is pin > default). A malformed spec is a hard error, and a pin
/// whose provider cannot be built fails startup naming the role.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrchestratorSection {
    #[serde(default)]
    pub planner: Option<String>,
    #[serde(default)]
    pub executor: Option<String>,
    #[serde(default)]
    pub verifier: Option<String>,
    #[serde(default)]
    pub critic: Option<String>,
}

impl OrchestratorSection {
    /// Parse the pins. A malformed `"<provider>:<model>"` spec is
    /// a hard error naming the role — never a silent fall back to
    /// the default model.
    pub fn role_pins(&self) -> Result<crate::orchestrator::RolePins> {
        let parse = |role: &str, spec: &Option<String>| -> Result<Option<crate::orchestrator::RoleConfig>> {
            match spec {
                None => Ok(None),
                Some(s) => {
                    let (p, m) = parse_model_spec(s).map_err(|e| {
                        anyhow::anyhow!("[orchestrator] {role}: {e}")
                    })?;
                    Ok(Some(crate::orchestrator::RoleConfig::new(p, m)))
                }
            }
        };
        Ok(crate::orchestrator::RolePins {
            planner: parse("planner", &self.planner)?,
            executor: parse("executor", &self.executor)?,
            verifier: parse("verifier", &self.verifier)?,
            critic: parse("critic", &self.critic)?,
        })
    }
}

/// Verification extras (`[verify]`).
///
/// ```toml
/// [verify]
/// surgical = "report"   # default: the diff-scope partition is
///                       # printed, never binding
/// surgical = "fail"     # out-of-scope changes fail `oah verify`
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifySection {
    #[serde(default)]
    pub surgical: Option<String>,
}

impl VerifySection {
    /// Resolve the surgical mode. An absent section/value is
    /// report-only. An unknown value is a hard error — silently
    /// treating `surgical = "fail"` misspelled as report-only
    /// would disable a gate the user believes is on.
    pub fn surgical_mode(&self) -> Result<crate::surgical::SurgicalMode> {
        match self.surgical.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
            None => Ok(crate::surgical::SurgicalMode::ReportOnly),
            Some(m) if m == "report" || m == "report-only" => {
                Ok(crate::surgical::SurgicalMode::ReportOnly)
            }
            Some(m) if m == "fail" => Ok(crate::surgical::SurgicalMode::Fail),
            Some(other) => Err(anyhow::anyhow!(
                "[verify] surgical '{other}' is not supported — use \"report\" (default) or \"fail\""
            )),
        }
    }
}

/// Context compaction (`[compaction]`).
///
/// ```toml
/// [compaction]
/// mode = "extractive"        # default; or "model"
/// summary_max_tokens = 1024  # output cap for the summary call
/// max_without_progress = 3   # governor limit; 0 disables it
/// ```
///
/// Extractive is the default and the pre-existing behaviour:
/// deterministic, cannot hallucinate, costs nothing. Model mode
/// asks the run's own model to summarize the dropped middle; the
/// call is output-capped and ledgered, and any failure falls back
/// to extractive for that compaction (recorded, never silent).
/// `max_without_progress` is the compaction governor: after that
/// many compactions with no novel tool call between them, the
/// run stops and reports instead of looping (see
/// `agent::CompactionGovernor`).
/// OS sandbox for shell commands (`[sandbox]`). See `sandbox.rs`.
/// ```toml
/// [sandbox]
/// mode = "workspace"   # 'off' (default) or 'workspace'
/// network = false      # allow network inside the sandbox
/// writable = []        # extra writable roots beyond cwd + /tmp
/// credentials = "hidden"  # 'hidden' (default) or 'visible':
///                      # whether saved credential locations under
///                      # $HOME (.ssh, .aws, ...) are visible to
///                      # sandboxed commands
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SandboxSection {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub network: Option<bool>,
    #[serde(default)]
    pub writable: Vec<PathBuf>,
    #[serde(default)]
    pub credentials: Option<String>,
}

/// Built-in code index (`[code]`). See docs/CODE-INDEX.md.
/// ```toml
/// [code]
/// code_index = true        # set false to opt out entirely
/// max_files = 5000         # index size cap (truncation is reported)
/// max_file_bytes = 1048576 # larger files are skipped, and counted
/// map_max_chars = 8000     # code_map tool / `oah code map` budget
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodeSection {
    #[serde(default)]
    pub code_index: Option<bool>,
    #[serde(default)]
    pub max_files: Option<usize>,
    #[serde(default)]
    pub max_file_bytes: Option<u64>,
    #[serde(default)]
    pub map_max_chars: Option<usize>,
}

impl SandboxSection {
    /// The configured credential visibility. An unknown value is
    /// a hard error, like an unknown mode — never a silent
    /// fallback in either direction.
    pub fn credential_visibility(&self) -> Result<crate::sandbox::CredentialVisibility> {
        match &self.credentials {
            None => Ok(crate::sandbox::CredentialVisibility::Hidden),
            Some(c) => crate::sandbox::CredentialVisibility::parse(c),
        }
    }

    /// Resolve the configured policy. An unknown mode is a hard
    /// error, never a silent 'off' — a user who asked for a
    /// sandbox must learn that they mistyped it, not run bare.
    pub fn policy(&self) -> Result<crate::sandbox::SandboxPolicy> {
        // Parse credentials first so a mistyped value errors even
        // when no mode is set, instead of lying dormant until the
        // day the sandbox is switched on.
        let credentials = self.credential_visibility()?;
        let mode = match &self.mode {
            None => return Ok(crate::sandbox::SandboxPolicy::off()),
            Some(m) => crate::sandbox::SandboxMode::parse(m)?,
        };
        Ok(match mode {
            crate::sandbox::SandboxMode::Off => crate::sandbox::SandboxPolicy::off(),
            crate::sandbox::SandboxMode::Workspace => {
                crate::sandbox::SandboxPolicy::workspace(
                    self.network.unwrap_or(false),
                    self.writable.clone(),
                    credentials,
                )
            }
        })
    }
}

/// Prompt profile (`[prompt]`).
///
/// ```toml
/// [prompt]
/// profile = "auto"   # "auto" (default, tier-aware) | "standard" | "lean"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PromptSection {
    #[serde(default)]
    pub profile: Option<String>,
}

/// Tool surface (`[tools]`).
///
/// ```toml
/// [tools]
/// mode = "bash-only"   # "all" (default) | "bash-only"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolsSection {
    #[serde(default)]
    pub mode: Option<String>,
}

/// Self-kept working context (`[context]`).
///
/// ```toml
/// [context]
/// scratchpad = true   # default false
/// tool_index = true   # default false for run/chat; `oah auto`
///                     # attaches its index unless this is false
/// self_manage = true  # default false; per-step context meter
///                     # + the prune_context tool
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextSection {
    #[serde(default)]
    pub scratchpad: Option<bool>,
    #[serde(default)]
    pub tool_index: Option<bool>,
    #[serde(default)]
    pub self_manage: Option<bool>,
}

impl Config {
    /// The `[prompt]` profile, resolved fail-closed like the
    /// compaction mode: an unknown value is a startup error, never
    /// a silent standard run — a user who asked for the lean
    /// prompt must learn they mistyped it.
    pub fn prompt_profile_setting(&self) -> Result<crate::lean::PromptProfileSetting> {
        let raw = self
            .prompt
            .as_ref()
            .and_then(|p| p.profile.as_deref())
            .map(|m| m.trim().to_ascii_lowercase());
        match raw.as_deref() {
            None | Some("auto") => Ok(crate::lean::PromptProfileSetting::Auto),
            Some("standard") => Ok(crate::lean::PromptProfileSetting::Standard),
            Some("lean") => Ok(crate::lean::PromptProfileSetting::Lean),
            Some(other) => Err(anyhow::anyhow!(
                "[prompt] profile '{other}' is not supported — use \"auto\" (default, tier-aware), \"standard\" or \"lean\""
            )),
        }
    }

    /// The prompt profile for a concrete provider/model: the
    /// configured setting resolved against the catalogue tier.
    pub fn prompt_profile_for(
        &self,
        provider: &str,
        model: &str,
    ) -> Result<crate::lean::PromptProfile> {
        Ok(self.prompt_profile_setting()?.resolve(provider, model))
    }

    /// Whether `[tools] mode = "bash-only"` is in force, resolved
    /// fail-closed the same way: an unknown mode is an error, not
    /// a silent all-tools run.
    pub fn bash_only(&self) -> Result<bool> {
        let raw = self
            .tools
            .as_ref()
            .and_then(|t| t.mode.as_deref())
            .map(|m| m.trim().to_ascii_lowercase());
        match raw.as_deref() {
            None | Some("all") => Ok(false),
            Some("bash-only") | Some("bash_only") | Some("bashonly") => Ok(true),
            Some(other) => Err(anyhow::anyhow!(
                "[tools] mode '{other}' is not supported — use \"all\" (default) or \"bash-only\""
            )),
        }
    }

    /// Whether `[context] scratchpad` is on (default off).
    pub fn scratchpad_enabled(&self) -> bool {
        self.context
            .as_ref()
            .and_then(|c| c.scratchpad)
            .unwrap_or(false)
    }

    /// Whether `[context] tool_index` is on (default off). This
    /// is the run/chat resolution; `oah auto` inverts the
    /// default (on unless explicitly false) at its own call site.
    pub fn tool_index_enabled(&self) -> bool {
        self.context
            .as_ref()
            .and_then(|c| c.tool_index)
            .unwrap_or(false)
    }

    /// Whether `[context] self_manage` is on (default off):
    /// model-managed context — the per-step meter plus the
    /// `prune_context` tool (see `selfcontext.rs`).
    pub fn self_manage_enabled(&self) -> bool {
        self.self_manage_setting().unwrap_or(false)
    }

    /// The explicit `[context] self_manage` value, if set. `None`
    /// lets tier-aware defaults decide (frontier models under the
    /// auto prompt profile get model-managed context); an explicit
    /// `false` always wins over that default.
    pub fn self_manage_setting(&self) -> Option<bool> {
        self.context.as_ref().and_then(|c| c.self_manage)
    }

    /// The raw `[context] tool_index` value, for callers whose
    /// default differs from run/chat's (auto mode: `None` and
    /// `Some(true)` both mean on, only `Some(false)` is off).
    pub fn tool_index_setting(&self) -> Option<bool> {
        self.context.as_ref().and_then(|c| c.tool_index)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionSection {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub summary_max_tokens: Option<u32>,
    /// Compaction governor limit (see
    /// `agent::CompactionGovernor`). Absent = the default (3);
    /// 0 disables the governor.
    #[serde(default)]
    pub max_without_progress: Option<usize>,
}

impl CompactionSection {
    /// Resolve the configured mode. An absent section or mode is
    /// extractive. An unknown mode is a hard error — silently
    /// treating `mode = "modle"` as extractive would hide exactly
    /// the configuration mistake the user needs to see.
    pub fn mode(&self) -> Result<crate::agent::CompactionMode> {
        match self.mode.as_deref().map(|m| m.trim().to_ascii_lowercase()) {
            None => Ok(crate::agent::CompactionMode::Extractive),
            Some(m) if m == "extractive" => Ok(crate::agent::CompactionMode::Extractive),
            Some(m) if m == "model" => Ok(crate::agent::CompactionMode::Model),
            Some(other) => Err(anyhow::anyhow!(
                "[compaction] mode '{other}' is not supported — use \"extractive\" (default) or \"model\""
            )),
        }
    }
}

/// Agent teams (`[team]`). Off by default: with no section (or
/// `enabled = false`) the `team`/`context` tools are absent and
/// behaviour is exactly the pre-teams behaviour.
///
/// ```toml
/// [team]
/// enabled = true
/// max_agents = 8                      # optional, default 8
/// default_agent_budget_tokens = 50000 # optional cumulative cap per agent
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TeamSection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub max_agents: Option<usize>,
    #[serde(default)]
    pub default_agent_budget_tokens: Option<u64>,
    /// Git worktree isolation per team agent. `None` (the
    /// default) = on when the run is inside a git repository;
    /// `Some(false)` disables it (agents share the run's working
    /// directory).
    #[serde(default)]
    pub worktrees: Option<bool>,
}

impl TeamSection {
    /// Resolve to runtime settings. `Ok(None)` = teams off. Bad
    /// values (a zero cap, a zero budget) are hard errors — fail
    /// closed rather than silently running with a different team
    /// shape than the user configured.
    pub fn settings(&self) -> Result<Option<crate::team::TeamSettings>> {
        if !self.enabled {
            return Ok(None);
        }
        if self.max_agents == Some(0) {
            return Err(anyhow::anyhow!(
                "[team] max_agents must be at least 1 (or omit it for the default of 8)"
            ));
        }
        if self.default_agent_budget_tokens == Some(0) {
            return Err(anyhow::anyhow!(
                "[team] default_agent_budget_tokens must be at least 1 (or omit it for no cumulative cap)"
            ));
        }
        Ok(Some(crate::team::TeamSettings {
            enabled: true,
            max_agents: self.max_agents.unwrap_or(8),
            default_agent_budget_tokens: self.default_agent_budget_tokens,
            worktrees: self.worktrees.unwrap_or(true),
        }))
    }
}

/// `oah loop` (`[loop]`): run-check-act cycles until a check
/// passes. Only the cycle cap lives here; the check, the budget,
/// and the interval are per-invocation flags (budgets fall back
/// to the run's usual `token_budget` / `cost_budget_usd`).
///
/// ```toml
/// [loop]
/// max_cycles = 10   # optional; the CLI --max-cycles wins
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoopSection {
    #[serde(default)]
    pub max_cycles: Option<usize>,
}

/// `oah auto` caps (`[auto]`): the leash for autonomous runs.
/// CLI flags win over these; unset fields fall back to the
/// `autonomous.rs` defaults. A configured 0 is a hard error at
/// resolution time (fail-closed, never an infinite run).
///
/// ```toml
/// [auto]
/// max_rounds = 8          # plan/build/verify rounds
/// max_track_attempts = 3  # failed attempts per track before it escalates to the human
/// max_wall_secs = 3600    # wall clock per invocation (raise it for long runs)
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutoSection {
    #[serde(default)]
    pub max_rounds: Option<usize>,
    #[serde(default)]
    pub max_track_attempts: Option<usize>,
    #[serde(default)]
    pub max_wall_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CriticSection {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub blocking: bool,
    #[serde(default)]
    pub allow_same_family: bool,
}

/// One `[[hooks]]` entry: run `command` when `event` fires.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookSection {
    /// Lifecycle event name (see `hooks::EVENT_NAMES`).
    pub event: String,
    /// Shell command, run via `bash -c`, event JSON on stdin.
    pub command: String,
    /// Kill the hook after this many seconds (default 10). A
    /// timed-out hook warns; it never fails the run.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

impl Config {
    /// The configured hooks as runtime defs, plus warnings for
    /// entries naming an unknown event (those are dropped — a typo
    /// must not silently install a hook that never fires, and must
    /// not fail the run either).
    pub fn hook_defs(&self) -> (Vec<crate::hooks::HookDef>, Vec<String>) {
        let mut defs = Vec::new();
        let mut warnings = Vec::new();
        for h in &self.hooks {
            if !crate::hooks::EVENT_NAMES.contains(&h.event.as_str()) {
                warnings.push(format!(
                    "[[hooks]] entry for unknown event '{}' ignored (known events: {})",
                    h.event,
                    crate::hooks::EVENT_NAMES.join(", ")
                ));
                continue;
            }
            defs.push(crate::hooks::HookDef {
                event: h.event.clone(),
                command: h.command.clone(),
                timeout_secs: h.timeout_secs.unwrap_or(crate::hooks::DEFAULT_TIMEOUT_SECS),
            });
        }
        (defs, warnings)
    }
}

/// Model adaptability: primary / fallback routing (`[models]`).
///
/// ```toml
/// [models]
/// primary = "anthropic:claude-sonnet-4-5"
/// fallback = "openai:gpt-5"
/// escalate_after_failures = 2
/// ```
///
/// Routing is failure-triggered only: after
/// `escalate_after_failures` *consecutive provider errors* (or a
/// critic rejection), the loop switches to the fallback for the
/// rest of the run. It is not cost-based routing. When the section
/// is absent, behaviour is exactly the pre-routing behaviour.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelsSection {
    /// `"<provider>:<model>"` — used when neither the CLI flags nor
    /// the top-level `provider`/`model` fields name a model.
    #[serde(default)]
    pub primary: Option<String>,
    /// `"<provider>:<model>"` — the model to switch to on failure.
    #[serde(default)]
    pub fallback: Option<String>,
    /// Consecutive provider errors that trigger the switch.
    /// Absent or 0 = routing disabled.
    #[serde(default)]
    pub escalate_after_failures: Option<usize>,
    /// `"manual"` (default; today's behaviour, exactly) or
    /// `"router"` — the auto-decision layer picks the model for
    /// each task from the candidate pool. Any other value is a
    /// startup error, not a silent fall back to manual.
    #[serde(default)]
    pub mode: Option<String>,
    /// Router pool: `"<provider>:<model>"` entries the router may
    /// pick from. Absent, the pool is primary + fallback.
    #[serde(default)]
    pub candidates: Option<Vec<String>>,
    /// Optional per-task budget in dollars for the router: when
    /// set, a model whose estimated task cost exceeds it is not
    /// picked while a cheaper known-price candidate fits the class.
    #[serde(default)]
    pub router_budget_per_task: Option<f64>,
}

impl ModelsSection {
    /// True when `mode = "router"`. An absent mode is manual.
    pub fn router_enabled(&self) -> bool {
        self.mode
            .as_deref()
            .map(|m| m.trim().eq_ignore_ascii_case("router"))
            .unwrap_or(false)
    }

    /// Fail closed on a misspelled mode: silently treating
    /// `mode = "routerr"` as manual would hide exactly the kind of
    /// configuration mistake the router exists to remove.
    pub fn validate_mode(&self) -> Result<()> {
        match self.mode.as_deref().map(|m| m.trim().to_ascii_lowercase()) {
            None => Ok(()),
            Some(m) if m == "manual" || m == "router" => Ok(()),
            Some(other) => Err(anyhow::anyhow!(
                "[models] mode '{other}' is not supported — use \"manual\" (default) or \"router\""
            )),
        }
    }

    /// The router's candidate pool as parsed (provider, model)
    /// pairs: the explicit `candidates` when set, else primary +
    /// fallback (deduplicated, primary first). Empty when neither
    /// is configured — the caller then falls back to the resolved
    /// top-level provider/model. A malformed entry is a hard error.
    pub fn pool_specs(&self) -> Result<Vec<(String, String)>> {
        let mut out: Vec<(String, String)> = Vec::new();
        let push = |spec: &str, out: &mut Vec<(String, String)>| -> Result<()> {
            let pair = parse_model_spec(spec)?;
            if !out.contains(&pair) {
                out.push(pair);
            }
            Ok(())
        };
        if let Some(cands) = &self.candidates {
            if !cands.is_empty() {
                for c in cands {
                    push(c, &mut out)?;
                }
                return Ok(out);
            }
        }
        if let Some(p) = &self.primary {
            push(p, &mut out)?;
        }
        if let Some(f) = &self.fallback {
            push(f, &mut out)?;
        }
        Ok(out)
    }
}

/// Parse a `"<provider>:<model>"` spec (the `[models]` values and
/// the chat `/model` command). Splits on the FIRST colon: provider
/// ids never contain one; everything after it is the model name.
pub fn parse_model_spec(spec: &str) -> Result<(String, String)> {
    let (provider, model) = spec
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("model spec '{spec}' must be '<provider>:<model>'"))?;
    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty() || model.is_empty() {
        return Err(anyhow::anyhow!(
            "model spec '{spec}' must be '<provider>:<model>' with both parts non-empty"
        ));
    }
    Ok((provider.to_string(), model.to_string()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillsSection {
    /// Master switch for the skills system (default true).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When set, only these skill names are loadable by the agent.
    #[serde(default)]
    pub allowlist: Option<Vec<String>>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EvalSection {
    /// Grade every run's trace automatically (default false).
    #[serde(default)]
    pub auto_eval: bool,
    /// Path to an `oae` binary, or to an open-agent-eval checkout.
    /// Same meaning as the `OAH_OAE_PATH` env var; the config value
    /// wins when both are set.
    #[serde(default)]
    pub oae_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AzureSection {
    /// Resource endpoint, e.g. https://my-resource.openai.azure.com
    pub endpoint: Option<String>,
    pub deployment: Option<String>,
    pub api_version: Option<String>,
}

pub fn candidate_paths() -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from("oah.toml")];
    if let Ok(dir) = crate::auth::config_dir() {
        out.push(dir.join("config.toml"));
    }
    out
}

pub fn load() -> Result<Config> {
    for path in candidate_paths() {
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading config {}", path.display()))?;
            let mut cfg: Config = toml::from_str(&text)
                .with_context(|| format!("parsing config {}", path.display()))?;
            warn_on_legacy_mcp_shape(&text, &path);
            cfg.loaded_from = Some(path);
            return Ok(cfg);
        }
    }
    Ok(Config::default())
}

/// The pre-`[[mcp.servers]]` config shape — a bare `[mcp]` table
/// with `command` / `args` keys — is not a server definition the
/// loader understands, and serde would otherwise ignore those
/// keys silently (an `oah init` template once documented exactly
/// that shape). Name it loudly instead: one stderr line, and the
/// run continues with the servers that do parse.
fn warn_on_legacy_mcp_shape(text: &str, path: &std::path::Path) {
    let Ok(raw) = text.parse::<toml::Value>() else {
        return;
    };
    let Some(mcp) = raw.get("mcp").and_then(|m| m.as_table()) else {
        return;
    };
    if mcp.contains_key("command") || mcp.contains_key("args") {
        eprintln!(
            "[oah] config: {} has a legacy [mcp] command/args block, which defines no server — \
             use [[mcp.servers]] entries (name + command, or name + url); see docs/DISCOVERY.md",
            path.display()
        );
    }
}

impl Config {
    /// Merge this file config into an AgentConfig.
    pub fn apply_to(&self, agent: &mut AgentConfig) {
        if let Some(v) = self.max_steps {
            agent.max_steps = v;
        }
        if let Some(v) = self.max_consecutive_errors {
            agent.max_consecutive_errors = v;
        }
        if let Some(v) = self.max_same_output {
            agent.max_same_output = v;
        }
        if let Some(v) = self.token_budget {
            agent.token_budget = Some(v);
        }
        if let Some(v) = self.cost_budget_usd {
            agent.cost_budget_usd = Some(v);
        }
        if let Some(v) = self.context_cap_tokens {
            agent.context_cap_tokens = v;
        }
        if let Some(v) = self.subagent_context_cap_tokens {
            agent.subagent_context_cap_tokens = v;
        }
        if let Some(v) = self.require_spec {
            agent.require_spec = v;
        }
    }

    /// The `[team]` section as runtime settings (`None` = teams
    /// off). Fail-closed on bad values — see `TeamSection::settings`.
    pub fn team_settings(&self) -> Result<Option<crate::team::TeamSettings>> {
        match &self.team {
            Some(t) => t.settings(),
            None => Ok(None),
        }
    }

    /// The `[loop]` cycle cap, when configured. A zero cap is a
    /// hard error — fail closed rather than silently looping a
    /// different number of times than configured. `None` = the
    /// caller's default applies.
    pub fn loop_max_cycles(&self) -> Result<Option<usize>> {
        match &self.loop_section {
            None => Ok(None),
            Some(l) => match l.max_cycles {
                Some(0) => Err(anyhow::anyhow!(
                    "[loop] max_cycles must be at least 1 (or omit it for the default of 10)"
                )),
                other => Ok(other),
            },
        }
    }

    /// The `[skills]` section as runtime settings (defaults:
    /// enabled, no allowlist).
    /// The `[auto]` caps, when configured. Any configured zero
    /// is a hard error — fail closed rather than silently running
    /// with a different leash than configured. Fields left unset
    /// come back `None`; the caller applies its defaults.
    pub fn auto_caps(&self) -> Result<Option<AutoSection>> {
        match &self.auto_section {
            None => Ok(None),
            Some(a) => {
                if a.max_rounds == Some(0) {
                    return Err(anyhow::anyhow!(
                        "[auto] max_rounds must be at least 1 (or omit it for the default)"
                    ));
                }
                if a.max_track_attempts == Some(0) {
                    return Err(anyhow::anyhow!(
                        "[auto] max_track_attempts must be at least 1 (or omit it for the default)"
                    ));
                }
                if a.max_wall_secs == Some(0) {
                    return Err(anyhow::anyhow!(
                        "[auto] max_wall_secs must be at least 1 (or omit it for the default)"
                    ));
                }
                Ok(Some(a.clone()))
            }
        }
    }

    pub fn skills_settings(&self) -> crate::skills::SkillsSettings {
        match &self.skills {
            Some(s) => crate::skills::SkillsSettings {
                enabled: s.enabled,
                allowlist: s.allowlist.clone(),
            },
            None => crate::skills::SkillsSettings::default(),
        }
    }

    /// The `[code]` section as runtime settings (defaults:
    /// index enabled, 5000 files, 1 MiB per file, 8000-char map).
    /// Whether MCP servers discovered from other tools' configs
    /// are picked up automatically at run/chat setup (see
    /// `docs/DISCOVERY.md`). Default on; `[mcp] auto_discover =
    /// false` opts out.
    pub fn mcp_auto_discover(&self) -> bool {
        self.mcp.auto_discover.unwrap_or(true)
    }

    pub fn code_settings(&self) -> crate::codeindex::CodeSettings {
        let mut s = crate::codeindex::CodeSettings::default();
        if let Some(c) = &self.code {
            if let Some(v) = c.code_index {
                s.enabled = v;
            }
            if let Some(v) = c.max_files {
                s.max_files = v;
            }
            if let Some(v) = c.max_file_bytes {
                s.max_file_bytes = v;
            }
            if let Some(v) = c.map_max_chars {
                s.map_max_chars = v;
            }
        }
        s
    }

    pub fn human_only_list(&self) -> Vec<String> {
        let mut list = self
            .human_only
            .clone()
            .unwrap_or_else(crate::tools::default_human_only);
        list.extend(self.human_only_extra.iter().cloned());
        list
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sandbox_credentials_defaults_hidden_and_rejects_unknown() {
        use crate::sandbox::CredentialVisibility;
        // Default: hidden, with no config at all and with a bare
        // workspace section.
        let cfg: Config = toml::from_str("[sandbox]\nmode = \"workspace\"\n").unwrap();
        let section = cfg.sandbox.unwrap();
        assert_eq!(
            section.credential_visibility().unwrap(),
            CredentialVisibility::Hidden
        );
        assert_eq!(section.policy().unwrap().credentials, CredentialVisibility::Hidden);
        // Explicit opt-out.
        let cfg: Config =
            toml::from_str("[sandbox]\nmode = \"workspace\"\ncredentials = \"visible\"\n")
                .unwrap();
        let section = cfg.sandbox.unwrap();
        assert_eq!(section.policy().unwrap().credentials, CredentialVisibility::Visible);
        // Unknown value: hard error, never a silent fallback —
        // even when no mode is set yet.
        let cfg: Config = toml::from_str("[sandbox]\ncredentials = \"hidde\"\n").unwrap();
        let err = cfg.sandbox.unwrap().policy().unwrap_err();
        assert!(err.to_string().contains("unknown sandbox credentials"), "{err}");
    }

    use super::*;

    #[test]
    fn loop_section_parses_and_fails_closed_on_zero() {
        let cfg: Config = toml::from_str("[loop]\nmax_cycles = 4\n").unwrap();
        assert_eq!(cfg.loop_max_cycles().unwrap(), Some(4));
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.loop_max_cycles().unwrap(), None);
        let cfg: Config = toml::from_str("[loop]\nmax_cycles = 0\n").unwrap();
        let err = cfg.loop_max_cycles().unwrap_err().to_string();
        assert!(err.contains("max_cycles must be at least 1"), "{err}");
    }

    #[test]
    fn mcp_auto_discover_defaults_on_and_opts_out() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.mcp_auto_discover());
        let cfg: Config = toml::from_str("[mcp]\nauto_discover = false\n").unwrap();
        assert!(!cfg.mcp_auto_discover());
        // The flag coexists with [[mcp.servers]] entries.
        let cfg: Config = toml::from_str(
            "[mcp]\nauto_discover = false\n\n[[mcp.servers]]\nname = \"fs\"\ncommand = \"server-fs\"\n",
        )
        .unwrap();
        assert!(!cfg.mcp_auto_discover());
        assert_eq!(cfg.mcp.servers.len(), 1);
    }

    #[test]
    fn mcp_server_defaults() {
        let text = r#"
[[mcp.servers]]
name = "fs"
command = "server-fs"
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.mcp.servers.len(), 1);
        let srv = &cfg.mcp.servers[0];
        assert!(srv.args.is_empty());
        assert!(srv.env.is_empty());
        assert_eq!(srv.timeout_secs, 30);
        assert!(!srv.is_http());
        assert!(srv.validate_transport().is_ok());
        let empty: Config = toml::from_str("").unwrap();
        assert!(empty.mcp.servers.is_empty());
    }

    #[test]
    fn mcp_http_server_parses() {
        let text = r#"
[[mcp.servers]]
name = "remote"
url = "https://mcp.example.com/mcp"
bearer_env = "EXAMPLE_MCP_TOKEN"
timeout_secs = 5
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        let srv = &cfg.mcp.servers[0];
        assert!(srv.is_http());
        assert_eq!(srv.url.as_deref(), Some("https://mcp.example.com/mcp"));
        assert_eq!(srv.bearer_env.as_deref(), Some("EXAMPLE_MCP_TOKEN"));
        assert_eq!(srv.command, None);
        assert!(srv.validate_transport().is_ok());
        // Both transports named, or neither: fail closed.
        let both: Config = toml::from_str(
            "[[mcp.servers]]\nname = \"x\"\ncommand = \"c\"\nurl = \"http://h/mcp\"\n",
        )
        .unwrap();
        assert!(both.mcp.servers[0].validate_transport().is_err());
        let neither: Config = toml::from_str("[[mcp.servers]]\nname = \"x\"\n").unwrap();
        assert!(neither.mcp.servers[0].validate_transport().is_err());
    }

    #[test]
    fn hooks_section_parses_and_validates_event_names() {
        let cfg: Config = toml::from_str(
            "[[hooks]]\nevent = \"pre_tool\"\ncommand = \"./guard.sh\"\n\n[[hooks]]\nevent = \"run_finished\"\ncommand = \"echo done\"\ntimeout_secs = 3\n\n[[hooks]]\nevent = \"bogus_event\"\ncommand = \"echo never\"\n",
        )
        .unwrap();
        let (defs, warnings) = cfg.hook_defs();
        assert_eq!(defs.len(), 2);
        assert_eq!(defs[0].event, "pre_tool");
        assert_eq!(defs[0].timeout_secs, crate::hooks::DEFAULT_TIMEOUT_SECS);
        assert_eq!(defs[1].timeout_secs, 3);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("bogus_event"));
        // No hooks configured: empty, no warnings.
        let cfg: Config = toml::from_str("").unwrap();
        let (defs, warnings) = cfg.hook_defs();
        assert!(defs.is_empty() && warnings.is_empty());
    }

    #[test]
    fn models_section_and_spec_parsing() {
        let cfg: Config = toml::from_str(
            "[models]\nprimary = \"anthropic:claude-sonnet-4-5\"\nfallback = \"openai:gpt-5\"\nescalate_after_failures = 2\n",
        )
        .unwrap();
        let m = cfg.models.unwrap();
        assert_eq!(m.primary.as_deref(), Some("anthropic:claude-sonnet-4-5"));
        assert_eq!(m.fallback.as_deref(), Some("openai:gpt-5"));
        assert_eq!(m.escalate_after_failures, Some(2));
        // Absent section stays absent (behaviour unchanged).
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.models.is_none());

        assert_eq!(
            parse_model_spec("anthropic:claude-sonnet-4-5").unwrap(),
            ("anthropic".to_string(), "claude-sonnet-4-5".to_string())
        );
        // Model names may contain further colons; only the first splits.
        assert_eq!(
            parse_model_spec("bedrock:anthropic.claude:extra").unwrap(),
            ("bedrock".to_string(), "anthropic.claude:extra".to_string())
        );
        assert!(parse_model_spec("no-colon").is_err());
        assert!(parse_model_spec(":model-only").is_err());
        assert!(parse_model_spec("provider-only:").is_err());
        assert!(parse_model_spec("").is_err());
    }

    #[test]
    fn router_mode_config_parses_and_validates() {
        let cfg: Config = toml::from_str(
            "[models]\nmode = \"router\"\ncandidates = [\"anthropic:claude-sonnet-4-5\", \"openai:gpt-5-mini\"]\nrouter_budget_per_task = 0.05\n",
        )
        .unwrap();
        let m = cfg.models.unwrap();
        assert!(m.router_enabled());
        assert_eq!(m.router_budget_per_task, Some(0.05));
        assert_eq!(
            m.pool_specs().unwrap(),
            vec![
                ("anthropic".to_string(), "claude-sonnet-4-5".to_string()),
                ("openai".to_string(), "gpt-5-mini".to_string()),
            ]
        );
        m.validate_mode().unwrap();

        // No mode = manual = router off; pool falls back to
        // primary + fallback.
        let cfg: Config =
            toml::from_str("[models]\nprimary = \"anthropic:claude-sonnet-4-5\"\nfallback = \"openai:gpt-5\"\n")
                .unwrap();
        let m = cfg.models.unwrap();
        assert!(!m.router_enabled());
        assert_eq!(m.pool_specs().unwrap().len(), 2);

        // A misspelled mode is a hard error, never silent manual.
        let cfg: Config = toml::from_str("[models]\nmode = \"routerr\"\n").unwrap();
        assert!(cfg.models.unwrap().validate_mode().is_err());
        // A malformed candidate is a hard error too.
        let cfg: Config =
            toml::from_str("[models]\nmode = \"router\"\ncandidates = [\"no-colon\"]\n").unwrap();
        assert!(cfg.models.unwrap().pool_specs().is_err());
    }

    #[test]
    fn orchestrator_section_parses_role_pins() {
        let cfg: Config = toml::from_str(
            "[orchestrator]\nplanner = \"anthropic:claude-opus-4-5\"\nexecutor = \"anthropic:claude-sonnet-4-5\"\nverifier = \"openai:gpt-5\"\ncritic = \"google:gemini-2.5-pro\"\n",
        )
        .unwrap();
        let pins = cfg.orchestrator.unwrap().role_pins().unwrap();
        assert_eq!(pins.planner.unwrap().model, "claude-opus-4-5");
        assert_eq!(pins.executor.unwrap().provider, "anthropic");
        assert_eq!(pins.verifier.unwrap().provider, "openai");
        assert_eq!(pins.critic.unwrap().model, "gemini-2.5-pro");
        // Absent section / absent fields: no pins.
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.orchestrator.is_none());
        let cfg: Config = toml::from_str("[orchestrator]\n").unwrap();
        let pins = cfg.orchestrator.unwrap().role_pins().unwrap();
        assert_eq!(pins, crate::orchestrator::RolePins::default());
        // A malformed spec is a hard error naming the role.
        let cfg: Config =
            toml::from_str("[orchestrator]\nverifier = \"no-colon-here\"\n").unwrap();
        let err = cfg.orchestrator.unwrap().role_pins().unwrap_err();
        assert!(err.to_string().contains("verifier"), "{err}");
    }

    #[test]
    fn compaction_section_parses_and_validates() {
        use crate::agent::CompactionMode;
        // Absent section: extractive default.
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.compaction.is_none());
        // Model mode + cap.
        let cfg: Config =
            toml::from_str("[compaction]\nmode = \"model\"\nsummary_max_tokens = 512\n").unwrap();
        let c = cfg.compaction.unwrap();
        assert_eq!(c.mode().unwrap(), CompactionMode::Model);
        assert_eq!(c.summary_max_tokens, Some(512));
        assert_eq!(c.max_without_progress, None);
        // Governor limit, including the explicit 0 that disables
        // it.
        let cfg: Config = toml::from_str("[compaction]\nmax_without_progress = 5\n").unwrap();
        assert_eq!(cfg.compaction.unwrap().max_without_progress, Some(5));
        let cfg: Config = toml::from_str("[compaction]\nmax_without_progress = 0\n").unwrap();
        assert_eq!(cfg.compaction.unwrap().max_without_progress, Some(0));
        // Explicit extractive; case-insensitive.
        let cfg: Config = toml::from_str("[compaction]\nmode = \"EXTRACTIVE\"\n").unwrap();
        assert_eq!(
            cfg.compaction.unwrap().mode().unwrap(),
            CompactionMode::Extractive
        );
        // Section present, mode absent: extractive.
        let cfg: Config = toml::from_str("[compaction]\nsummary_max_tokens = 10\n").unwrap();
        assert_eq!(
            cfg.compaction.unwrap().mode().unwrap(),
            CompactionMode::Extractive
        );
        // A misspelled mode is a hard error, never silent extractive.
        let cfg: Config = toml::from_str("[compaction]\nmode = \"modle\"\n").unwrap();
        let err = cfg.compaction.unwrap().mode().unwrap_err();
        assert!(err.to_string().contains("modle"), "{err}");
    }

    #[test]
    fn team_section_parses_and_validates() {
        // Absent section: teams off.
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.team_settings().unwrap(), None);
        // Present but disabled: still off.
        let cfg: Config = toml::from_str("[team]\nenabled = false\n").unwrap();
        assert_eq!(cfg.team_settings().unwrap(), None);
        // Enabled with defaults: max_agents 8, no cumulative cap,
        // worktree isolation on.
        let cfg: Config = toml::from_str("[team]\nenabled = true\n").unwrap();
        let s = cfg.team_settings().unwrap().unwrap();
        assert!(s.enabled);
        assert_eq!(s.max_agents, 8);
        assert_eq!(s.default_agent_budget_tokens, None);
        assert!(s.worktrees);
        // Worktrees can be explicitly disabled.
        let cfg: Config = toml::from_str("[team]\nenabled = true\nworktrees = false\n").unwrap();
        let s = cfg.team_settings().unwrap().unwrap();
        assert!(!s.worktrees);
        // Enabled with explicit values.
        let cfg: Config = toml::from_str(
            "[team]\nenabled = true\nmax_agents = 3\ndefault_agent_budget_tokens = 5000\n",
        )
        .unwrap();
        let s = cfg.team_settings().unwrap().unwrap();
        assert_eq!(s.max_agents, 3);
        assert_eq!(s.default_agent_budget_tokens, Some(5000));
        // Zero values are hard errors, never silent defaults.
        let cfg: Config = toml::from_str("[team]\nenabled = true\nmax_agents = 0\n").unwrap();
        assert!(cfg.team_settings().is_err());
        let cfg: Config =
            toml::from_str("[team]\nenabled = true\ndefault_agent_budget_tokens = 0\n").unwrap();
        assert!(cfg.team_settings().is_err());
    }

    #[test]
    fn skills_section_parses_and_defaults() {
        // Absent section: enabled, no allowlist.
        let cfg: Config = toml::from_str("").unwrap();
        let s = cfg.skills_settings();
        assert!(s.enabled);
        assert_eq!(s.allowlist, None);
        // Present with only an allowlist: enabled defaults to true.
        let cfg: Config = toml::from_str("[skills]\nallowlist = [\"release-check\"]\n").unwrap();
        let s = cfg.skills_settings();
        assert!(s.enabled);
        assert_eq!(s.allowlist, Some(vec!["release-check".to_string()]));
        // Explicitly disabled.
        let cfg: Config = toml::from_str("[skills]\nenabled = false\n").unwrap();
        assert!(!cfg.skills_settings().enabled);
    }

    #[test]
    fn max_same_output_parses_and_applies() {
        // Absent: the AgentConfig default (3) stands.
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.max_same_output, None);
        let mut agent = AgentConfig::default();
        cfg.apply_to(&mut agent);
        assert_eq!(agent.max_same_output, 3);
        // Configured, including 0 = disabled.
        let cfg: Config = toml::from_str("max_same_output = 5\n").unwrap();
        assert_eq!(cfg.max_same_output, Some(5));
        let mut agent = AgentConfig::default();
        cfg.apply_to(&mut agent);
        assert_eq!(agent.max_same_output, 5);
        let cfg: Config = toml::from_str("max_same_output = 0\n").unwrap();
        let mut agent = AgentConfig::default();
        cfg.apply_to(&mut agent);
        assert_eq!(agent.max_same_output, 0);
    }

    #[test]
    fn parses_full_config() {
        let text = r#"
provider = "anthropic"
model = "claude-sonnet-4-5"
max_steps = 25
token_budget = 100000
human_only_extra = ["make deploy"]

[critic]
provider = "openai"
model = "gpt-5"
blocking = true

[[checks]]
name = "tests"
command = "cargo test"
min_checked = 1

[[mcp.servers]]
name = "stub"
command = "mcp-stub"
args = ["--fast"]
timeout_secs = 10

[mcp.servers.env]
MCP_STUB_MODE = "test"
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.provider.as_deref(), Some("anthropic"));
        assert_eq!(cfg.max_steps, Some(25));
        assert_eq!(cfg.checks.len(), 1);
        assert_eq!(cfg.checks[0].name, "tests");
        assert_eq!(cfg.mcp.servers.len(), 1);
        let srv = &cfg.mcp.servers[0];
        assert_eq!(srv.name, "stub");
        assert_eq!(srv.command.as_deref(), Some("mcp-stub"));
        assert_eq!(srv.args, vec!["--fast".to_string()]);
        assert_eq!(srv.timeout_secs, 10);
        assert_eq!(srv.env.get("MCP_STUB_MODE").map(|s| s.as_str()), Some("test"));
        let critic = cfg.critic.clone().unwrap();
        assert!(critic.blocking);
        let mut agent = AgentConfig::default();
        cfg.apply_to(&mut agent);
        assert_eq!(agent.max_steps, 25);
        assert_eq!(agent.token_budget, Some(100000));
        assert!(cfg.human_only_list().iter().any(|p| p == "make deploy"));
        assert!(cfg.human_only_list().iter().any(|p| p == "git push"));
    }
}
