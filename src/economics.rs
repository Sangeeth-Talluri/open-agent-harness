//! Token economics (design doc §3, `docs/plans/unified-loop-orchestrator.md`).
//!
//! The dollars-per-task machinery for the harness:
//!
//! - [`SpendLedger`] — one entry per LLM step, with the honest-cost
//!   rule carried over from `pricing.rs`: if ANY step's price is
//!   unknown, the run total is unknown (`None`), never $0 and never a
//!   partial sum presented as a total.
//! - [`QueryBudget`] + [`ProjectedStep`] — the mechanical gate. A run
//!   stops, not warns, when the projected cost of the next step would
//!   exceed the remaining budget. In cost-capped mode a model whose
//!   price is unknown is refused outright instead of silently
//!   spending.
//! - [`DelegationLog`] — append-only JSONL record of subagent
//!   delegations, so delegated spend is attributable per task.
//! - [`SpendLimitEvent`] — the observable that goes into trace meta
//!   when a budget cap is hit, so a cap is visible, not silent.
//! - [`CacheReport`] — cache-read / cache-write accounting derived
//!   from [`Usage`] cache fields, with an estimated saving when the
//!   model's cache-read price is known.
//! - [`dollars_per_resolved`] — the per-task cost figure for eval
//!   reporting.
//!
//! This module is library + accounting only. It does not change the
//! agent loop: wiring points live in `INTEGRATION.md` (repo root).

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::pricing::{cost_for, price_for};
use crate::types::Usage;

/// Which loop role produced an LLM step. Recorded on every ledger
/// entry so spend can be split planner / executor / verifier /
/// critic / subagent (design doc §3: model routing follows cost).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Planner,
    Executor,
    Verifier,
    Critic,
    Subagent,
    /// A model-written compaction summary call (`[compaction]
    /// mode = "model"`): the run's own model summarizing its
    /// dropped context. Its cost is real spend and is ledgered
    /// like any other call.
    Compaction,
}

/// One LLM step's spend, as recorded in the ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendEntry {
    pub provider: String,
    pub model: String,
    pub kind: StepKind,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// Cost in USD, or `None` when the model's price is unknown.
    /// `None` is never $0 — it means "unknown".
    pub cost_usd: Option<f64>,
    pub latency_ms: f64,
    /// Agent-team attribution: the name of the team agent whose
    /// run produced this step, when the step came from a team
    /// member. `None` for the lead's own steps and for every
    /// pre-teams entry (the field is serde-defaulted, so old
    /// records still parse).
    #[serde(default)]
    pub agent: Option<String>,
}

impl SpendEntry {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        kind: StepKind,
        usage: &Usage,
        cost_usd: Option<f64>,
        latency_ms: f64,
    ) -> Self {
        SpendEntry {
            provider: provider.into(),
            model: model.into(),
            kind,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cost_usd,
            latency_ms,
            agent: None,
        }
    }

    /// Attribute this entry to a team agent (builder form of
    /// [`SpendLedger::stamp_agent`]).
    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    pub fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
        }
    }
}

/// Per-step spend ledger for one run.
///
/// Cost rule (same as `RunOutcome.cost_usd` and the trace's
/// `meta.cost_unknown`): the total is `Some(sum)` only when EVERY
/// entry has a known cost. A single unknown-cost entry makes the
/// total `None` — the harness never presents a partial sum as the
/// run's cost.
#[derive(Debug, Default, Clone)]
pub struct SpendLedger {
    entries: Vec<SpendEntry>,
}

impl SpendLedger {
    pub fn new() -> Self {
        SpendLedger::default()
    }

    /// Record one LLM step.
    pub fn record(&mut self, entry: SpendEntry) {
        self.entries.push(entry);
    }

    pub fn entries(&self) -> &[SpendEntry] {
        &self.entries
    }

    /// Number of recorded steps.
    pub fn steps(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Summed usage plus the total cost. The cost is `None` when ANY
    /// entry's cost is unknown — never a partial sum, never $0.
    pub fn totals(&self) -> (Usage, Option<f64>) {
        let mut usage = Usage::default();
        let mut total: Option<f64> = Some(0.0);
        for e in &self.entries {
            usage.add(&e.usage());
            match (total, e.cost_usd) {
                (Some(acc), Some(c)) => total = Some(acc + c),
                _ => total = None,
            }
        }
        (usage, total)
    }

    /// Total spend, or `None` when any entry's cost is unknown.
    pub fn spent_usd(&self) -> Option<f64> {
        self.totals().1
    }

    /// Total tokens (input + output) across all entries.
    pub fn total_tokens(&self) -> u64 {
        self.entries
            .iter()
            .map(|e| e.input_tokens + e.output_tokens)
            .sum()
    }

    /// Cache accounting for the ledger's usage, priced for the given
    /// model. See [`CacheReport::from_usage`].
    pub fn cache_report(&self, provider: &str, model: &str) -> CacheReport {
        CacheReport::from_usage(provider, model, &self.totals().0)
    }

    /// Spend grouped by (provider, model), in first-seen order.
    /// Every entry already records its provider and model, so a run
    /// that switched models mid-flight (routing) can show exactly
    /// what each model cost. The honest-cost rule applies per
    /// group: a group's cost is `None` when ANY of its steps had an
    /// unknown price.
    pub fn spend_by_model(&self) -> Vec<ModelSpend> {
        let mut out: Vec<ModelSpend> = Vec::new();
        for e in &self.entries {
            let group = match out
                .iter_mut()
                .find(|g| g.provider == e.provider && g.model == e.model)
            {
                Some(g) => g,
                None => {
                    out.push(ModelSpend {
                        provider: e.provider.clone(),
                        model: e.model.clone(),
                        steps: 0,
                        usage: Usage::default(),
                        cost_usd: Some(0.0),
                    });
                    out.last_mut().unwrap()
                }
            };
            group.steps += 1;
            group.usage.add(&e.usage());
            group.cost_usd = match (group.cost_usd, e.cost_usd) {
                (Some(acc), Some(c)) => Some(acc + c),
                _ => None,
            };
        }
        out
    }

    /// One-line per-model spend summary, e.g.
    /// `"anthropic/claude-sonnet-4-5: $0.0030 (2 steps) · openai/gpt-5: cost unknown (1 step)"`.
    /// `None` when zero or one model was used — the plain
    /// spent-vs-budget line already covers that case.
    pub fn spend_by_model_line(&self) -> Option<String> {
        let groups = self.spend_by_model();
        if groups.len() < 2 {
            return None;
        }
        let parts: Vec<String> = groups
            .iter()
            .map(|g| {
                let cost = match g.cost_usd {
                    Some(c) => format!("${c:.4}"),
                    None => "cost unknown".to_string(),
                };
                let noun = if g.steps == 1 { "step" } else { "steps" };
                format!("{}/{}: {} ({} {})", g.provider, g.model, cost, g.steps, noun)
            })
            .collect();
        Some(parts.join(" · "))
    }

    /// Attribute every unattributed entry in this ledger to a
    /// team agent. A member run's ledger is entirely that agent's
    /// work, so stamping is total within the member's own ledger;
    /// entries that already carry an agent keep it.
    pub fn stamp_agent(&mut self, agent: &str) {
        for e in &mut self.entries {
            if e.agent.is_none() {
                e.agent = Some(agent.to_string());
            }
        }
    }

    /// Spend grouped by team agent, in first-seen order. Only
    /// agent-stamped entries appear (the lead's own steps are
    /// unattributed); the honest-cost rule applies per group,
    /// exactly as in [`SpendLedger::spend_by_model`]. This is an
    /// additional view — the by-model view is unchanged.
    pub fn spend_by_agent(&self) -> Vec<AgentSpend> {
        let mut out: Vec<AgentSpend> = Vec::new();
        for e in &self.entries {
            let Some(name) = &e.agent else {
                continue;
            };
            let group = match out.iter_mut().find(|g| &g.agent == name) {
                Some(g) => g,
                None => {
                    out.push(AgentSpend {
                        agent: name.clone(),
                        steps: 0,
                        usage: Usage::default(),
                        cost_usd: Some(0.0),
                    });
                    out.last_mut().unwrap()
                }
            };
            group.steps += 1;
            group.usage.add(&e.usage());
            group.cost_usd = match (group.cost_usd, e.cost_usd) {
                (Some(acc), Some(c)) => Some(acc + c),
                _ => None,
            };
        }
        out
    }

    /// One-line per-agent spend summary, e.g.
    /// `"alice: $0.0030 (2 steps) · bob: cost unknown (1 step)"`.
    /// `None` when no entry is agent-stamped.
    pub fn spend_by_agent_line(&self) -> Option<String> {
        let groups = self.spend_by_agent();
        if groups.is_empty() {
            return None;
        }
        let parts: Vec<String> = groups
            .iter()
            .map(|g| {
                let cost = match g.cost_usd {
                    Some(c) => format!("${c:.4}"),
                    None => "cost unknown".to_string(),
                };
                let noun = if g.steps == 1 { "step" } else { "steps" };
                format!("{}: {} ({} {})", g.agent, cost, g.steps, noun)
            })
            .collect();
        Some(parts.join(" · "))
    }

    /// Human-readable spend line for step boundaries and the end of
    /// a run, e.g. `"$0.0123 spent / $0.5000 budget (2.5%)"`.
    ///
    /// When the total cost is unknown the line says so instead of
    /// printing a number; when no budget is set it says that too.
    pub fn spent_vs_budget(&self, budget_usd: Option<f64>) -> String {
        let spent = self.spent_usd();
        let spent_s = match spent {
            Some(c) => format!("${c:.4}"),
            None => "cost unknown".to_string(),
        };
        match budget_usd {
            Some(b) => {
                let pct = match (spent, b > 0.0) {
                    (Some(c), true) => format!(" ({:.1}%)", c / b * 100.0),
                    _ => String::new(),
                };
                format!("{spent_s} spent / ${b:.4} budget{pct}")
            }
            None => format!("{spent_s} spent / no budget set"),
        }
    }
}

/// Spend for one team agent within a run — see
/// [`SpendLedger::spend_by_agent`].
#[derive(Debug, Clone, PartialEq)]
pub struct AgentSpend {
    pub agent: String,
    pub steps: usize,
    pub usage: Usage,
    /// Total cost for this agent, or `None` when any of its steps
    /// had an unknown price — never a partial sum.
    pub cost_usd: Option<f64>,
}

/// Spend for one (provider, model) pair within a run — see
/// [`SpendLedger::spend_by_model`].
#[derive(Debug, Clone, PartialEq)]
pub struct ModelSpend {
    pub provider: String,
    pub model: String,
    pub steps: usize,
    pub usage: Usage,
    /// Total cost for this model, or `None` when any of its steps
    /// had an unknown price — never a partial sum.
    pub cost_usd: Option<f64>,
}

/// The next step, projected before it runs, for the budget gate.
///
/// The `*_so_far` fields carry what the run has already spent
/// (from the [`SpendLedger`] totals / step count); the coordinator
/// fills them in from the ledger before calling
/// [`QueryBudget::check_before_step`]. A projection is a *refusal*,
/// not a warning: `Err` means do not run the step.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedStep {
    pub provider: String,
    pub model: String,
    pub kind: StepKind,
    /// Estimated input tokens for the next step (prompt + history).
    pub estimated_input_tokens: u64,
    /// Estimated output tokens for the next step.
    pub estimated_output_tokens: u64,
    /// Tokens already spent this run (input + output).
    pub tokens_spent_so_far: u64,
    /// Cost already spent this run, or `None` when any earlier
    /// step's price was unknown.
    pub cost_spent_so_far: Option<f64>,
    /// Steps already taken this run.
    pub steps_so_far: usize,
    /// Subagents already spawned this run.
    pub subagents_so_far: usize,
    /// True when this step would spawn a subagent (the `task` tool).
    pub spawns_subagent: bool,
}

impl ProjectedStep {
    pub fn new(provider: impl Into<String>, model: impl Into<String>, kind: StepKind) -> Self {
        ProjectedStep {
            provider: provider.into(),
            model: model.into(),
            kind,
            estimated_input_tokens: 0,
            estimated_output_tokens: 0,
            tokens_spent_so_far: 0,
            cost_spent_so_far: Some(0.0),
            steps_so_far: 0,
            subagents_so_far: 0,
            spawns_subagent: false,
        }
    }
}

/// Per-query budgets: the dollars-per-task mechanical gate
/// (design doc §3).
///
/// Every limit is optional; an unset limit is not enforced. The
/// gate is checked *before* the next step runs (and before any tool
/// executes), so a run stops instead of warning after the money is
/// spent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryBudget {
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
    #[serde(default)]
    pub max_subagents: Option<usize>,
    #[serde(default)]
    pub max_steps: Option<usize>,
    /// Keep-warm policy flag.
    ///
    /// When true, the loop should prefer reusing a cached prefix
    /// over re-sending it: never re-send a full unchanged prompt
    /// prefix when a cache read is available for it. This is a
    /// policy note only — no cache machinery lives here.
    ///
    /// Cache-safe compression rule: compaction must be cache-safe.
    /// A summary may replace only the NON-cached tail content of
    /// the context; the cached prefix (system prompt, spec, plan)
    /// is left intact so the next step still hits the cache instead
    /// of paying full input price for the whole prefix again.
    /// Summarising the cached prefix would destroy the saving that
    /// [`CacheReport`] measures.
    #[serde(default)]
    pub keep_warm: bool,
}

impl Default for QueryBudget {
    fn default() -> Self {
        QueryBudget {
            max_tokens: None,
            max_cost_usd: None,
            max_subagents: None,
            max_steps: None,
            keep_warm: false,
        }
    }
}

impl QueryBudget {
    /// Build from an [`crate::agent::AgentConfig`]: its token and
    /// cost budgets and step cap map directly. `max_subagents` is
    /// intentionally NOT derived from `max_subagent_depth` — depth
    /// is how deep delegation nests, not how many subagents a run
    /// may spawn; set it explicitly when a count cap is wanted.
    pub fn from_agent_config(cfg: &crate::agent::AgentConfig) -> Self {
        QueryBudget {
            max_tokens: cfg.token_budget,
            max_cost_usd: cfg.cost_budget_usd,
            max_subagents: None,
            max_steps: Some(cfg.max_steps),
            keep_warm: false,
        }
    }

    /// The mechanical gate: `Ok(())` means the step may run,
    /// `Err(_)` means refuse it — the run stops.
    ///
    /// Checks, in order:
    /// 1. step cap (`max_steps`);
    /// 2. subagent count cap (`max_subagents`, only when the step
    ///    would spawn a subagent);
    /// 3. token cap (`max_tokens`, spent + projected input/output);
    /// 4. cost cap (`max_cost_usd`): the projected step cost is
    ///    priced from `pricing.rs` for the step's (provider, model).
    ///    When a cost cap is set and that price is **unknown**, the
    ///    gate REFUSES — a run in cost-capped mode must never spend
    ///    on a model it cannot price. When already-spent cost is
    ///    unknown, the gate also refuses, because the remaining
    ///    budget cannot be verified.
    pub fn check_before_step(&self, projected: &ProjectedStep) -> Result<()> {
        if let Some(max) = self.max_steps {
            if projected.steps_so_far + 1 > max {
                return Err(anyhow!(
                    "budget gate: step cap reached ({} steps used, max {})",
                    projected.steps_so_far,
                    max
                ));
            }
        }
        if projected.spawns_subagent {
            if let Some(max) = self.max_subagents {
                if projected.subagents_so_far + 1 > max {
                    return Err(anyhow!(
                        "budget gate: subagent cap reached ({} spawned, max {})",
                        projected.subagents_so_far,
                        max
                    ));
                }
            }
        }
        if let Some(max) = self.max_tokens {
            let projected_total = projected.tokens_spent_so_far
                + projected.estimated_input_tokens
                + projected.estimated_output_tokens;
            if projected_total > max {
                return Err(anyhow!(
                    "budget gate: token budget exceeded (projected {projected_total} tokens, max {max})"
                ));
            }
        }
        if let Some(budget) = self.max_cost_usd {
            let usage = Usage {
                input_tokens: projected.estimated_input_tokens,
                output_tokens: projected.estimated_output_tokens,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            };
            let step_cost = cost_for(&projected.provider, &projected.model, &usage)
                .ok_or_else(|| {
                    anyhow!(
                        "budget gate: refusing to run in cost-capped mode (budget ${budget:.2}) with unknown price for {}/{} — price the model in pricing.rs or remove the cost cap",
                        projected.provider,
                        projected.model
                    )
                })?;
            let spent = projected.cost_spent_so_far.ok_or_else(|| {
                anyhow!(
                    "budget gate: cannot verify remaining budget (budget ${budget:.2}) because already-spent cost is unknown — an earlier step used a model with no known price"
                )
            })?;
            if spent + step_cost > budget {
                return Err(anyhow!(
                    "budget gate: cost budget exceeded (projected ${:.4} total, budget ${:.2})",
                    spent + step_cost,
                    budget
                ));
            }
        }
        Ok(())
    }
}

/// One subagent delegation, as written to the JSONL delegation log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DelegationEntry {
    pub task: String,
    pub parent_task_id: String,
    pub depth: usize,
    pub tokens_spent: u64,
    /// Cost in USD, or `None` when the subagent model's price is unknown.
    pub cost_usd: Option<f64>,
    /// Why the delegation happened (the parent's reason).
    pub reason: String,
    /// What happened: the subagent's outcome (e.g. "completed",
    /// "failed: …", "max_steps").
    pub outcome: String,
}

/// Append-only JSONL log of subagent delegations (design doc §3:
/// delegated spend must be attributable per task, not lost inside
/// the parent's totals).
///
/// Stored under the data dir (`crate::paths::data_dir()/oah/…`, the same
/// layout `session.rs` uses), one entry per line.
pub struct DelegationLog {
    path: PathBuf,
}

impl DelegationLog {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(DelegationLog {
            path: path.to_path_buf(),
        })
    }

    /// Default location: `<data dir>/oah/delegations.jsonl`.
    pub fn default_path() -> Result<PathBuf> {
        let dir = crate::paths::data_dir()
            .ok_or_else(|| anyhow!("no data directory"))?
            .join("oah");
        Ok(dir.join("delegations.jsonl"))
    }

    pub fn open_default() -> Result<Self> {
        let path = Self::default_path()?;
        Self::open(&path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one delegation entry (one JSON line). The line is
    /// assembled in memory and written with a single `write_all`:
    /// swarm workers log concurrently, and a formatted `writeln!`
    /// can interleave its pieces with another writer's, corrupting
    /// the JSONL.
    pub fn log(&self, entry: &DelegationEntry) -> Result<()> {
        let mut line = serde_json::to_string(entry)?;
        line.push('\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(line.as_bytes())?;
        file.flush()?;
        Ok(())
    }

    /// Load every entry, in log order. A missing file loads as
    /// empty; a malformed non-blank line is an error, not silently
    /// skipped — a delegation log that drops entries silently would
    /// under-report delegated spend.
    pub fn load(&self) -> Result<Vec<DelegationEntry>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let entry: DelegationEntry = serde_json::from_str(line)
                .with_context(|| format!("parsing delegation log line {}", i + 1))?;
            out.push(entry);
        }
        Ok(out)
    }

    /// Total delegated cost for one parent task id. `None` when any
    /// matching entry's cost is unknown (same honest-cost rule as
    /// the ledger); `Some(0.0)` when nothing was delegated for it.
    pub fn total_cost_for(&self, parent_task_id: &str) -> Result<Option<f64>> {
        let mut total: Option<f64> = Some(0.0);
        for e in self.load()? {
            if e.parent_task_id == parent_task_id {
                match (total, e.cost_usd) {
                    (Some(acc), Some(c)) => total = Some(acc + c),
                    _ => total = None,
                }
            }
        }
        Ok(total)
    }
}

/// Observable emitted when a run's spend reaches its budget cap.
/// This is what goes into trace meta (see `INTEGRATION.md`) so a
/// budget cap is observable, not silent: a trace that stops on a
/// cap carries the event, and a reader can tell a capped run from
/// one that simply ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendLimitEvent {
    pub task_id: String,
    /// Spend so far, or `None` when any step's cost is unknown.
    pub spent_usd: Option<f64>,
    pub budget_usd: f64,
    /// Step count when the limit was reached.
    pub at_step: usize,
}

impl SpendLimitEvent {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Returns `Some(event)` when the ledger's known spend has reached
/// (or passed) the budget, else `None`. Unknown spend never
/// produces an event — the limit cannot be shown to be reached —
/// and the unknown-price refusal in [`QueryBudget`] is the gate for
/// that case instead.
pub fn limit_reached(
    task_id: &str,
    ledger: &SpendLedger,
    budget_usd: f64,
) -> Option<SpendLimitEvent> {
    let spent = ledger.spent_usd()?;
    if spent >= budget_usd {
        Some(SpendLimitEvent {
            task_id: task_id.to_string(),
            spent_usd: Some(spent),
            budget_usd,
            at_step: ledger.steps(),
        })
    } else {
        None
    }
}

/// Cache accounting derived from [`Usage`] cache fields.
///
/// `estimated_saved_usd` is what the cache reads saved versus
/// paying full input price for those tokens: `read_tokens *
/// (input_per_m - cache_read_per_m) / 1e6`, priced from
/// `pricing.rs` for the given model. It is `None` when the model's
/// price is unknown, and `Some(0.0)` when the price is known but
/// the model has no cache-read discount (cache reads billed at
/// input price, as `cost_for` does).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheReport {
    pub read_tokens: u64,
    pub write_tokens: u64,
    pub estimated_saved_usd: Option<f64>,
    /// Share of prompt tokens served from cache, 0–100. `None`
    /// when no prompt tokens were recorded (nothing to divide).
    /// The denominator follows each API's accounting: Gemini and
    /// OpenAI-style counts already include cache reads inside
    /// `input_tokens`; Anthropic-style counts exclude them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hit_pct: Option<f64>,
}

impl CacheReport {
    pub fn from_usage(provider: &str, model: &str, usage: &Usage) -> CacheReport {
        let saved = price_for(provider, model).map(|price| {
            let cache_read = price.cache_read_per_m.unwrap_or(price.input_per_m);
            (usage.cache_read_tokens as f64) * (price.input_per_m - cache_read) / 1_000_000.0
        });
        let cache_included_in_input = matches!(
            provider,
            "openai" | "openai-codex" | "azure" | "gemini" | "google"
        );
        let prompt_tokens = if cache_included_in_input {
            usage.input_tokens
        } else {
            usage.input_tokens + usage.cache_read_tokens
        };
        let hit_pct = if prompt_tokens > 0 {
            Some(usage.cache_read_tokens as f64 * 100.0 / prompt_tokens as f64)
        } else {
            None
        };
        CacheReport {
            read_tokens: usage.cache_read_tokens,
            write_tokens: usage.cache_write_tokens,
            estimated_saved_usd: saved,
            hit_pct,
        }
    }

    /// One-line rendering for run summaries, e.g.
    /// `"800k tokens read from cache (80% hit, saved $0.2160)"`.
    /// The saved figure is omitted when the price is unknown.
    pub fn summary_line(&self) -> String {
        let hit = self
            .hit_pct
            .map(|p| format!("{p:.0}% hit"))
            .unwrap_or_else(|| "hit rate unknown".to_string());
        let saved = self
            .estimated_saved_usd
            .map(|s| format!(", saved ${s:.4}"))
            .unwrap_or_default();
        format!("{} tokens read from cache ({hit}{saved})", self.read_tokens)
    }
}

/// Dollars per resolved task, for eval reporting: total cost
/// divided by the number of resolved tasks.
///
/// Returns `None` when the cost is unknown (`None`) or when
/// nothing was resolved (`resolved == 0`) — there is no per-task
/// figure to report in either case. `total` is the number of tasks
/// attempted (kept in the signature so callers pass the eval
/// denominator alongside the resolved count; the figure itself
/// divides by `resolved`).
pub fn dollars_per_resolved(
    total_cost_usd: Option<f64>,
    resolved: u32,
    total: u32,
) -> Option<f64> {
    let _ = total;
    let cost = total_cost_usd?;
    if resolved == 0 {
        return None;
    }
    Some(cost / resolved as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(cost: Option<f64>, input: u64, output: u64) -> SpendEntry {
        let mut u = Usage::default();
        u.input_tokens = input;
        u.output_tokens = output;
        SpendEntry::new("anthropic", "claude-sonnet-4-5", StepKind::Executor, &u, cost, 12.5)
    }

    fn known_ledger() -> SpendLedger {
        let mut l = SpendLedger::new();
        l.record(entry(Some(0.001), 100, 50));
        l.record(entry(Some(0.002), 200, 50));
        l
    }

    #[test]
    fn totals_sum_known_costs_and_usage() {
        let l = known_ledger();
        let (usage, cost) = l.totals();
        assert_eq!(usage.input_tokens, 300);
        assert_eq!(usage.output_tokens, 100);
        assert_eq!(usage.total(), 400);
        assert_eq!(cost, Some(0.003));
        assert_eq!(l.total_tokens(), 400);
        assert_eq!(l.steps(), 2);
    }

    #[test]
    fn unknown_cost_stays_unknown_through_totals() {
        let mut l = known_ledger();
        // One unknown-cost entry poisons the total: never a partial sum.
        l.record(entry(None, 10, 10));
        let (usage, cost) = l.totals();
        assert_eq!(usage.total(), 420);
        assert_eq!(cost, None, "total must stay unknown, not a partial sum");
        assert_eq!(l.spent_usd(), None);
        // And it stays unknown if more known entries follow.
        l.record(entry(Some(0.005), 10, 10));
        assert_eq!(l.totals().1, None);
    }

    #[test]
    fn empty_ledger_totals_zero_known() {
        let l = SpendLedger::new();
        assert_eq!(l.totals(), (Usage::default(), Some(0.0)));
        assert!(l.is_empty());
    }

    #[test]
    fn spend_by_model_groups_and_keeps_unknown_unknown() {
        let mut l = SpendLedger::new();
        let mut u = Usage::default();
        u.input_tokens = 100;
        u.output_tokens = 50;
        l.record(SpendEntry::new("anthropic", "claude-sonnet-4-5", StepKind::Executor, &u, Some(0.001), 1.0));
        l.record(SpendEntry::new("anthropic", "claude-sonnet-4-5", StepKind::Executor, &u, Some(0.002), 1.0));
        l.record(SpendEntry::new("openai", "gpt-5", StepKind::Executor, &u, Some(0.004), 1.0));
        // One unknown-price step on the second model poisons only
        // that model's group, not the first model's known total.
        l.record(SpendEntry::new("openai", "gpt-5", StepKind::Critic, &u, None, 1.0));
        let groups = l.spend_by_model();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].model, "claude-sonnet-4-5");
        assert_eq!(groups[0].steps, 2);
        assert_eq!(groups[0].cost_usd, Some(0.003));
        assert_eq!(groups[1].model, "gpt-5");
        assert_eq!(groups[1].steps, 2);
        assert_eq!(groups[1].cost_usd, None, "unknown must stay unknown per model");
        let line = l.spend_by_model_line().unwrap();
        assert!(line.contains("anthropic/claude-sonnet-4-5: $0.0030 (2 steps)"), "{line}");
        assert!(line.contains("openai/gpt-5: cost unknown (2 steps)"), "{line}");
    }

    #[test]
    fn spend_by_agent_groups_stamped_entries_only() {
        let mut l = SpendLedger::new();
        // Unstamped (lead) entries never appear in the by-agent view.
        l.record(entry(Some(0.001), 10, 5));
        assert!(l.spend_by_agent().is_empty());
        assert_eq!(l.spend_by_agent_line(), None);
        l.record(entry(Some(0.002), 10, 5).with_agent("alice"));
        l.record(entry(Some(0.003), 10, 5).with_agent("alice"));
        // Unknown price in bob's group: his total stays unknown.
        l.record(entry(None, 10, 5).with_agent("bob"));
        let groups = l.spend_by_agent();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].agent, "alice");
        assert_eq!(groups[0].steps, 2);
        assert_eq!(groups[0].cost_usd, Some(0.005));
        assert_eq!(groups[1].agent, "bob");
        assert_eq!(groups[1].cost_usd, None);
        let line = l.spend_by_agent_line().unwrap();
        assert!(line.contains("alice: $0.0050 (2 steps)"), "{line}");
        assert!(line.contains("bob: cost unknown (1 step)"), "{line}");
        // The by-model view is untouched by agent attribution.
        assert_eq!(l.spend_by_model().len(), 1);
        // stamp_agent attributes a whole member ledger at once.
        let mut member = SpendLedger::new();
        member.record(entry(Some(0.001), 1, 1));
        member.record(entry(Some(0.001), 1, 1).with_agent("alice"));
        member.stamp_agent("carol");
        let g = member.spend_by_agent();
        assert_eq!(g.len(), 2, "existing attribution is kept: {g:?}");
        assert_eq!(g[0].agent, "carol");
    }

    #[test]
    fn spend_by_model_line_is_none_for_a_single_model() {
        let l = known_ledger();
        assert_eq!(l.spend_by_model().len(), 1);
        assert_eq!(l.spend_by_model_line(), None);
        assert_eq!(SpendLedger::new().spend_by_model_line(), None);
    }

    #[test]
    fn spent_vs_budget_line_matches_shape() {
        let l = known_ledger();
        // 0.003 / 0.50 = 0.6%
        assert_eq!(
            l.spent_vs_budget(Some(0.50)),
            "$0.0030 spent / $0.5000 budget (0.6%)"
        );
        assert_eq!(l.spent_vs_budget(None), "$0.0030 spent / no budget set");
    }

    #[test]
    fn spent_vs_budget_unknown_cost_says_so() {
        let mut l = SpendLedger::new();
        l.record(entry(None, 10, 10));
        assert_eq!(
            l.spent_vs_budget(Some(0.50)),
            "cost unknown spent / $0.5000 budget"
        );
        assert_eq!(
            l.spent_vs_budget(None),
            "cost unknown spent / no budget set"
        );
    }

    #[test]
    fn spent_vs_budget_zero_budget_has_no_percentage() {
        let l = known_ledger();
        assert_eq!(
            l.spent_vs_budget(Some(0.0)),
            "$0.0030 spent / $0.0000 budget"
        );
    }

    fn capped_budget() -> QueryBudget {
        QueryBudget {
            max_tokens: Some(1_000),
            max_cost_usd: Some(0.50),
            max_subagents: Some(2),
            max_steps: Some(5),
            keep_warm: true,
        }
    }

    fn projected(cost_spent: Option<f64>) -> ProjectedStep {
        let mut p = ProjectedStep::new("anthropic", "claude-sonnet-4-5", StepKind::Executor);
        p.estimated_input_tokens = 100;
        p.estimated_output_tokens = 50;
        p.tokens_spent_so_far = 100;
        p.cost_spent_so_far = cost_spent;
        p.steps_so_far = 1;
        p
    }

    #[test]
    fn gate_allows_step_under_budget() {
        // claude-sonnet-4-5: input $3/1M, output $15/1M.
        // Step cost = 100*3/1e6 + 50*15/1e6 = 0.00105; spent 0.01.
        let b = capped_budget();
        assert!(b.check_before_step(&projected(Some(0.01))).is_ok());
    }

    #[test]
    fn gate_blocks_over_cost_budget() {
        let b = capped_budget();
        // Spent 0.4999 + step 0.00105 > 0.50.
        let err = b
            .check_before_step(&projected(Some(0.4999)))
            .unwrap_err();
        assert!(err.to_string().contains("cost budget exceeded"));
    }

    #[test]
    fn gate_blocks_over_token_budget() {
        let b = capped_budget();
        let mut p = projected(Some(0.01));
        // 100 spent + 900 in + 50 out = 1050 > 1000.
        p.estimated_input_tokens = 900;
        let err = b.check_before_step(&p).unwrap_err();
        assert!(err.to_string().contains("token budget exceeded"));
    }

    #[test]
    fn gate_blocks_over_step_cap() {
        let b = capped_budget();
        let mut p = projected(Some(0.01));
        p.steps_so_far = 5;
        let err = b.check_before_step(&p).unwrap_err();
        assert!(err.to_string().contains("step cap reached"));
    }

    #[test]
    fn gate_blocks_over_subagent_cap() {
        let b = capped_budget();
        let mut p = projected(Some(0.01));
        p.spawns_subagent = true;
        p.subagents_so_far = 2;
        let err = b.check_before_step(&p).unwrap_err();
        assert!(err.to_string().contains("subagent cap reached"));
        // Same projection without spawning is allowed.
        p.spawns_subagent = false;
        assert!(b.check_before_step(&p).is_ok());
    }

    #[test]
    fn gate_refuses_unknown_price_in_cost_capped_mode() {
        let b = capped_budget();
        let mut p = projected(Some(0.01));
        p.provider = "ollama".to_string();
        p.model = "llama3.1".to_string();
        let err = b.check_before_step(&p).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown price"), "{msg}");
        assert!(msg.contains("cost-capped mode"), "{msg}");
    }

    #[test]
    fn gate_allows_unknown_price_without_cost_cap() {
        let mut b = capped_budget();
        b.max_cost_usd = None;
        let mut p = projected(None);
        p.provider = "ollama".to_string();
        p.model = "llama3.1".to_string();
        assert!(b.check_before_step(&p).is_ok());
    }

    #[test]
    fn gate_refuses_when_spent_cost_unknown_under_cost_cap() {
        let b = capped_budget();
        let err = b.check_before_step(&projected(None)).unwrap_err();
        assert!(
            err.to_string().contains("already-spent cost is unknown"),
            "{}",
            err
        );
    }

    #[test]
    fn query_budget_serde_roundtrip_and_defaults() {
        let b = capped_budget();
        let json = serde_json::to_string(&b).unwrap();
        let back: QueryBudget = serde_json::from_str(&json).unwrap();
        assert_eq!(b, back);
        assert!(back.keep_warm);
        // Missing fields default: unlimited, keep_warm false.
        let minimal: QueryBudget = serde_json::from_str("{}").unwrap();
        assert_eq!(minimal, QueryBudget::default());
        assert!(!minimal.keep_warm);
    }

    #[test]
    fn query_budget_from_agent_config_maps_budgets() {
        let mut cfg = crate::agent::AgentConfig::default();
        cfg.token_budget = Some(10_000);
        cfg.cost_budget_usd = Some(1.25);
        cfg.max_steps = 7;
        let b = QueryBudget::from_agent_config(&cfg);
        assert_eq!(b.max_tokens, Some(10_000));
        assert_eq!(b.max_cost_usd, Some(1.25));
        assert_eq!(b.max_steps, Some(7));
        assert_eq!(b.max_subagents, None);
        assert!(!b.keep_warm);
    }

    #[test]
    fn delegation_log_roundtrip_and_total_cost() {
        let dir =
            std::env::temp_dir().join(format!("oah-econ-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("delegations.jsonl");
        let log = DelegationLog::open(&path).unwrap();
        assert!(log.load().unwrap().is_empty(), "missing file loads empty");
        let e1 = DelegationEntry {
            task: "research X".into(),
            parent_task_id: "task-1".into(),
            depth: 1,
            tokens_spent: 500,
            cost_usd: Some(0.004),
            reason: "independent research chunk".into(),
            outcome: "completed".into(),
        };
        let e2 = DelegationEntry {
            task: "research Y".into(),
            parent_task_id: "task-1".into(),
            depth: 1,
            tokens_spent: 300,
            cost_usd: Some(0.001),
            reason: "independent research chunk".into(),
            outcome: "completed".into(),
        };
        let e3 = DelegationEntry {
            task: "other parent".into(),
            parent_task_id: "task-2".into(),
            depth: 1,
            tokens_spent: 100,
            cost_usd: Some(0.010),
            reason: "split".into(),
            outcome: "completed".into(),
        };
        log.log(&e1).unwrap();
        log.log(&e2).unwrap();
        log.log(&e3).unwrap();
        let loaded = log.load().unwrap();
        assert_eq!(loaded, vec![e1, e2, e3]);
        assert_eq!(log.total_cost_for("task-1").unwrap(), Some(0.005));
        assert_eq!(log.total_cost_for("task-2").unwrap(), Some(0.010));
        assert_eq!(log.total_cost_for("task-9").unwrap(), Some(0.0));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn delegation_log_total_cost_unknown_when_any_entry_unknown() {
        let dir =
            std::env::temp_dir().join(format!("oah-econ-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("delegations.jsonl");
        let log = DelegationLog::open(&path).unwrap();
        log.log(&DelegationEntry {
            task: "a".into(),
            parent_task_id: "t".into(),
            depth: 1,
            tokens_spent: 10,
            cost_usd: Some(0.001),
            reason: "r".into(),
            outcome: "completed".into(),
        })
        .unwrap();
        log.log(&DelegationEntry {
            task: "b".into(),
            parent_task_id: "t".into(),
            depth: 1,
            tokens_spent: 10,
            cost_usd: None,
            reason: "r".into(),
            outcome: "completed".into(),
        })
        .unwrap();
        assert_eq!(log.total_cost_for("t").unwrap(), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn spend_limit_event_fires_at_budget_and_serializes() {
        let l = known_ledger(); // spent 0.003
        assert!(limit_reached("task-1", &l, 0.50).is_none());
        assert!(limit_reached("task-1", &l, 0.003).is_some());
        let ev = limit_reached("task-1", &l, 0.002).unwrap();
        assert_eq!(ev.task_id, "task-1");
        assert_eq!(ev.spent_usd, Some(0.003));
        assert_eq!(ev.budget_usd, 0.002);
        assert_eq!(ev.at_step, 2);
        let v: serde_json::Value = serde_json::from_str(&ev.to_json()).unwrap();
        assert_eq!(v["task_id"], "task-1");
        assert_eq!(v["budget_usd"], 0.002);
        assert_eq!(v["at_step"], 2);
    }

    #[test]
    fn spend_limit_event_never_fires_on_unknown_cost() {
        let mut l = SpendLedger::new();
        l.record(entry(None, 1_000_000, 1_000_000));
        assert!(limit_reached("task-1", &l, 0.0001).is_none());
    }

    #[test]
    fn cache_report_math() {
        // claude-sonnet-4-5: input $3/1M, cache read $0.30/1M.
        // 1M cache-read tokens save 1M * (3.00 - 0.30) / 1e6 = $2.70.
        let mut u = Usage::default();
        u.input_tokens = 2_000_000;
        u.cache_read_tokens = 1_000_000;
        u.cache_write_tokens = 50_000;
        let r = CacheReport::from_usage("anthropic", "claude-sonnet-4-5", &u);
        assert_eq!(r.read_tokens, 1_000_000);
        assert_eq!(r.write_tokens, 50_000);
        assert!((r.estimated_saved_usd.unwrap() - 2.70).abs() < 1e-9);
    }

    #[test]
    fn cache_hit_pct_uses_each_apis_denominator() {
        // Gemini/OpenAI: cache reads are inside input_tokens, so
        // 800k of 1M prompt tokens from cache = 80% hit.
        let mut u = Usage::default();
        u.input_tokens = 1_000_000;
        u.cache_read_tokens = 800_000;
        let r = CacheReport::from_usage("gemini", "gemini-3.5-flash-lite", &u);
        assert!((r.hit_pct.unwrap() - 80.0).abs() < 1e-9);
        assert!(r.summary_line().contains("80% hit"), "{}", r.summary_line());
        // Anthropic: cache reads sit outside input_tokens, so the
        // prompt total is input + reads: 1M / (2M + 1M) = 33%.
        let mut u = Usage::default();
        u.input_tokens = 2_000_000;
        u.cache_read_tokens = 1_000_000;
        let r = CacheReport::from_usage("anthropic", "claude-sonnet-4-5", &u);
        assert!((r.hit_pct.unwrap() - 100.0 / 3.0).abs() < 1e-9);
        // No prompt tokens: no invented percentage.
        let r = CacheReport::from_usage("gemini", "gemini-4-hydrogen", &Usage::default());
        assert_eq!(r.hit_pct, None);
    }

    #[test]
    fn cache_report_unknown_model_is_none() {
        let mut u = Usage::default();
        u.cache_read_tokens = 1_000_000;
        let r = CacheReport::from_usage("ollama", "llama3.1", &u);
        assert_eq!(r.read_tokens, 1_000_000);
        assert_eq!(r.estimated_saved_usd, None);
    }

    #[test]
    fn cache_report_no_cache_discount_saves_zero() {
        // mistral-large has no cache_read price: reads billed at input
        // price, so the saving is $0.00, not unknown.
        let mut u = Usage::default();
        u.cache_read_tokens = 1_000_000;
        let r = CacheReport::from_usage("mistral", "mistral-large", &u);
        assert_eq!(r.estimated_saved_usd, Some(0.0));
    }

    #[test]
    fn cache_report_zero_reads_saves_zero() {
        let u = Usage::default();
        let r = CacheReport::from_usage("anthropic", "claude-sonnet-4-5", &u);
        assert_eq!(r.estimated_saved_usd, Some(0.0));
    }

    #[test]
    fn dollars_per_resolved_math_and_none_cases() {
        assert_eq!(dollars_per_resolved(Some(1.00), 4, 5), Some(0.25));
        assert_eq!(dollars_per_resolved(Some(0.0), 2, 2), Some(0.0));
        assert_eq!(dollars_per_resolved(None, 4, 5), None, "unknown cost");
        assert_eq!(dollars_per_resolved(Some(1.00), 0, 5), None, "none resolved");
        assert_eq!(dollars_per_resolved(None, 0, 0), None);
    }

    #[test]
    fn ledger_cache_report_uses_totals() {
        let mut l = SpendLedger::new();
        let mut u = Usage::default();
        u.input_tokens = 100;
        u.cache_read_tokens = 1_000_000;
        l.record(SpendEntry::new(
            "anthropic",
            "claude-sonnet-4-5",
            StepKind::Planner,
            &u,
            Some(0.001),
            5.0,
        ));
        let r = l.cache_report("anthropic", "claude-sonnet-4-5");
        assert_eq!(r.read_tokens, 1_000_000);
        assert!((r.estimated_saved_usd.unwrap() - 2.70).abs() < 1e-9);
    }
}
