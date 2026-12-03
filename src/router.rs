//! Auto-decision layer: the model-choice router.
//!
//! When `[models] mode = "router"` is set, the harness decides which
//! model runs a task instead of asking the user to pick blindly.
//! The decision is deterministic and costs zero model calls:
//!
//! 1. **Classify** the task text (plus the run's prompt size) into
//!    one of five classes with a small keyword/signal table — no ML,
//!    no embeddings, no LLM judge. The signals that fired are
//!    recorded with the decision, so a pick is always explainable.
//! 2. **Score** every configured candidate from the harness's own
//!    catalogue: capability tier for the class (`spec::model_caps`),
//!    then estimated cost from the catalogue price (`pricing`), then
//!    context window where the class needs one.
//! 3. **Record** the decision — class, pick, the reason in words,
//!    and every candidate considered with its fit/cost marked known
//!    or unknown — in the session log and `trace.meta`.
//!
//! Honesty rules, same as the rest of the harness: a model with no
//! tier data is "unknown fit" and never outranks a known-fit model
//! on fit; an unknown price is unknown cost — neutral, never $0 and
//! never "free". The classifier is a heuristic: it reads the task
//! text the user wrote, nothing more, and it will sometimes be
//! wrong. `/model` in chat overrides it, and the override is
//! recorded as a manual decision.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::pricing;
use crate::provider::Provider;
use crate::spec::{self, CapabilityTier};

/// Input tokens assumed for the cost estimate when the real prompt
/// size is not known yet (a dry run, a chat turn before the prompt
/// is assembled). Documented, not hidden: the estimate in the
/// decision record always says which token counts it used.
pub const ASSUMED_INPUT_TOKENS: u64 = 4_000;
/// Output tokens assumed for every cost estimate. Routing compares
/// candidates on the same footing; it does not predict how long a
/// particular answer will be.
pub const ASSUMED_OUTPUT_TOKENS: u64 = 1_000;
/// Estimated prompt size at or above which a task is treated as
/// long-context regardless of its wording.
pub const LONG_CONTEXT_TOKEN_THRESHOLD: u64 = 32_000;
/// File references at or above which a task is treated as
/// long-context (it is pointing at a lot of material).
pub const LONG_CONTEXT_FILE_THRESHOLD: usize = 6;

/// What kind of work a task is, as far as model choice cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskClass {
    /// Edit / build / fix / test work, usually naming files.
    Code,
    /// Plan / design / analyze / compare / prove work.
    Reasoning,
    /// Short mechanical work: summarize, extract, format, rename.
    Quick,
    /// The input itself is large (many files or a big prompt).
    LongContext,
    /// Nothing matched strongly enough; the fallback class.
    General,
}

impl TaskClass {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskClass::Code => "code",
            TaskClass::Reasoning => "reasoning",
            TaskClass::Quick => "quick",
            TaskClass::LongContext => "long_context",
            TaskClass::General => "general",
        }
    }
}

/// A classification plus the signals that produced it, kept so the
/// decision record can show its working.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub class: TaskClass,
    pub signals: Vec<String>,
}

const CODE_WORDS: &[&str] = &[
    "fix", "bug", "bugs", "debug", "debugging", "implement", "implements", "implementation",
    "refactor", "refactoring", "compile", "compiles", "compiler", "build", "builds", "test",
    "tests", "testing", "code", "coding", "function", "functions", "patch", "failing", "fails",
    "failed", "crash", "crashes", "lint", "edit", "edits", "repo", "repository",
];
const REASONING_WORDS: &[&str] = &[
    "plan", "planning", "design", "analyze", "analyse", "analysis", "compare", "comparison",
    "prove", "proof", "explain", "why", "tradeoff", "tradeoffs", "evaluate", "evaluation",
    "architecture", "strategy", "decide", "decision", "review", "research", "think", "reasoning",
    "pros", "cons",
];
const QUICK_WORDS: &[&str] = &[
    "summarize", "summarise", "summary", "extract", "format", "formatting", "translate", "list",
    "rename", "convert", "shorten", "sort", "count", "spell", "reword",
];

const FILE_EXTENSIONS: &[&str] = &[
    ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".go", ".java", ".rb", ".c", ".h", ".cpp", ".hpp",
    ".toml", ".json", ".yaml", ".yml", ".md", ".sql", ".sh",
];

/// Words of the task, lowercased, split on anything that is not a
/// letter, digit, or underscore (so "trade-off" becomes two tokens;
/// the classifier checks the raw text for it separately).
fn tokens(task: &str) -> Vec<String> {
    task.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// Whitespace-separated chunks that look like file references: they
/// contain a path separator, or end in a known source/config
/// extension (trailing punctuation stripped first).
fn file_refs(task: &str) -> Vec<String> {
    task.split_whitespace()
        .map(|w| w.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ':' | ')' | '(' | '"' | '\'')))
        .filter(|w| {
            w.contains('/') || FILE_EXTENSIONS.iter().any(|ext| w.to_lowercase().ends_with(ext))
        })
        .map(|w| w.to_string())
        .collect()
}

fn hits<'a>(tokens: &[String], table: &'a [&'a str]) -> Vec<&'a str> {
    table
        .iter()
        .filter(|w| tokens.iter().any(|t| t == *w))
        .copied()
        .collect()
}

/// Classify a task. Deterministic and table-driven; the precedence
/// is part of the contract and is documented in ORCHESTRATOR.md:
///
/// 1. `long_context` when the estimated prompt is at least
///    [`LONG_CONTEXT_TOKEN_THRESHOLD`] tokens, or the task names at
///    least [`LONG_CONTEXT_FILE_THRESHOLD`] files — the input size
///    dominates wording, because a window that cannot hold the input
///    fails no matter how the task is phrased.
/// 2. Otherwise the class with the most keyword hits wins; ties
///    break code → reasoning → quick (code first because a missed
///    code signal usually also names files, and code is where a
///    weak pick costs the most). File references add to the code
///    score only when the task also has a code keyword or names at
///    least three files, so "summarize src/main.rs" stays quick.
/// 3. `general` when nothing scores.
pub fn classify(task: &str, prompt_tokens: u64) -> Classification {
    let toks = tokens(task);
    let files = file_refs(task);
    let mut signals: Vec<String> = Vec::new();

    if prompt_tokens >= LONG_CONTEXT_TOKEN_THRESHOLD {
        signals.push(format!(
            "estimated input {prompt_tokens} tokens ≥ {LONG_CONTEXT_TOKEN_THRESHOLD}"
        ));
        return Classification { class: TaskClass::LongContext, signals };
    }
    if files.len() >= LONG_CONTEXT_FILE_THRESHOLD {
        signals.push(format!("{} file references", files.len()));
        return Classification { class: TaskClass::LongContext, signals };
    }

    let code_hits = hits(&toks, CODE_WORDS);
    let mut reasoning_hits = hits(&toks, REASONING_WORDS);
    if task.to_lowercase().contains("trade-off") || task.to_lowercase().contains("trade off") {
        if !reasoning_hits.contains(&"tradeoff") {
            reasoning_hits.push("tradeoff");
        }
    }
    let quick_hits = hits(&toks, QUICK_WORDS);

    let mut code_score = code_hits.len();
    if !files.is_empty() && (!code_hits.is_empty() || files.len() >= 3) {
        code_score += files.len();
    }
    let scores = [
        (TaskClass::Code, code_score, &code_hits),
        (TaskClass::Reasoning, reasoning_hits.len(), &reasoning_hits),
        (TaskClass::Quick, quick_hits.len(), &quick_hits),
    ];
    // Highest score wins; iteration order is the tie-break order.
    let mut best: Option<&(TaskClass, usize, &Vec<&str>)> = None;
    for entry in &scores {
        if entry.1 > 0 && best.map(|b| entry.1 > b.1).unwrap_or(true) {
            best = Some(entry);
        }
    }
    match best {
        Some((class, _, hit_list)) => {
            let label = match class {
                TaskClass::Code => "code",
                TaskClass::Reasoning => "reasoning",
                _ => "quick",
            };
            signals.push(format!("{label} keywords: {}", hit_list.join(", ")));
            if *class == TaskClass::Code && !files.is_empty() {
                signals.push(format!("file references: {}", files.join(", ")));
            }
            Classification { class: *class, signals }
        }
        None => Classification {
            class: TaskClass::General,
            signals: vec!["no class keywords matched".to_string()],
        },
    }
}

/// One configured candidate model, identified by provider + model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub provider: String,
    pub model: String,
}

/// How one candidate scored for a task class. Every field that the
/// catalogue cannot answer is `None` and renders as "unknown" —
/// never as zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateScore {
    pub provider: String,
    pub model: String,
    /// Catalogue tier name ("frontier"/"strong"/"standard"/"fast"),
    /// or `None` when the model has no tier data.
    pub tier: Option<String>,
    /// Fit rank of the tier FOR THIS CLASS (higher is better fit).
    /// `None` exactly when `tier` is `None`.
    pub fit_rank: Option<u8>,
    pub price_known: bool,
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    /// Estimated task cost at the decision's assumed token counts.
    pub est_cost_usd: Option<f64>,
    pub context_window: Option<u64>,
    /// Whether the candidate survived the class/budget filters.
    pub eligible: bool,
    /// Why it was filtered out, when it was.
    pub note: Option<String>,
}

impl CandidateScore {
    /// One-line rendering for `oah route` and reports.
    pub fn summary_line(&self) -> String {
        let fit = match (&self.tier, self.fit_rank) {
            (Some(t), Some(r)) => format!("fit {t} (rank {r})"),
            _ => "fit unknown".to_string(),
        };
        let price = match (self.input_per_m, self.output_per_m, self.est_cost_usd) {
            (Some(i), Some(o), Some(e)) => {
                format!("${i:.2} in / ${o:.2} out per 1M · est. task ${e:.4}")
            }
            _ => "price unknown".to_string(),
        };
        let window = match self.context_window {
            Some(w) => format!("window {w}"),
            None => "window unknown".to_string(),
        };
        let mut line = format!("{}/{} — {fit} · {price} · {window}", self.provider, self.model);
        if !self.eligible {
            line.push_str(&format!(
                " · NOT ELIGIBLE{}",
                self.note.as_ref().map(|n| format!(": {n}")).unwrap_or_default()
            ));
        }
        line
    }
}

/// Where a recorded decision came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSource {
    /// The router picked the model.
    Router,
    /// A human picked it (`/model` in chat); the router recorded it.
    Manual,
}

/// One recorded model decision: what ran, why, and what else was
/// considered. Stored in the session log (`ModelSelected`) and in
/// `trace.meta.model_decisions`, so evals and reports can see it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelDecision {
    pub task_class: TaskClass,
    pub chosen_provider: String,
    pub chosen_model: String,
    /// The winning factors in words, built from the actual scores.
    pub reason: String,
    pub source: DecisionSource,
    /// True when a configured per-task budget existed and even the
    /// cheapest known-price candidate exceeded it.
    pub over_budget: bool,
    /// Every candidate considered, best first; the winner is first
    /// among the eligible ones.
    pub candidates: Vec<CandidateScore>,
}

impl ModelDecision {
    /// The one-line notice shown to the user when a decision lands.
    pub fn notice_line(&self) -> String {
        match self.source {
            DecisionSource::Router => format!(
                "router: auto-picked {}/{} for a {} task — {}",
                self.chosen_provider,
                self.chosen_model,
                self.task_class.as_str(),
                self.reason
            ),
            DecisionSource::Manual => format!(
                "router: manual model {}/{} in use for this {} task — {}",
                self.chosen_provider,
                self.chosen_model,
                self.task_class.as_str(),
                self.reason
            ),
        }
    }
}

/// Fit of a tier for a class. For most classes a stronger tier is a
/// better fit. `quick` inverts the scale on purpose: the router's
/// job there is adequacy — the smallest tier that does the job well
/// ranks first, so a frontier model is not burned on a rename.
/// Code tasks get a +1 bump (capped at frontier) for code-specialized
/// model names, and reasoning tasks for reasoning-specialized names:
/// specialization is a real fit signal the tier alone misses.
fn class_fit(class: TaskClass, model: &str, tier: CapabilityTier) -> u8 {
    let rank = tier.rank();
    let m = model.to_lowercase();
    match class {
        TaskClass::Quick => 5 - rank,
        TaskClass::Code => {
            if m.contains("codex") || m.contains("codestral") || m.contains("coder") {
                (rank + 1).min(4)
            } else {
                rank
            }
        }
        TaskClass::Reasoning => {
            if m.contains("reasoner") || m.contains("deepseek-r1") || m.contains("-r1") {
                (rank + 1).min(4)
            } else {
                rank
            }
        }
        _ => rank,
    }
    .max(1)
}

/// Score one candidate for a class at a given prompt size.
pub fn score_candidate(
    class: TaskClass,
    cand: &Candidate,
    prompt_tokens: u64,
) -> CandidateScore {
    let caps = spec::model_caps(&cand.provider, &cand.model);
    let price = pricing::price_for(&cand.provider, &cand.model);
    let input_tokens = if prompt_tokens == 0 { ASSUMED_INPUT_TOKENS } else { prompt_tokens };
    let (input_per_m, output_per_m, est_cost_usd) = match &price {
        Some(p) => (
            Some(p.input_per_m),
            Some(p.output_per_m),
            Some(
                input_tokens as f64 * p.input_per_m / 1_000_000.0
                    + ASSUMED_OUTPUT_TOKENS as f64 * p.output_per_m / 1_000_000.0,
            ),
        ),
        None => (None, None, None),
    };
    let mut note = None;
    if caps.is_none() {
        note = Some("no tier data in the catalogue — fit unknown".to_string());
    } else if caps.map(|c| c.context_window.is_none()).unwrap_or(false) {
        note = Some("context window unverified".to_string());
    } else if price.is_none() {
        note = Some("price unknown in the catalogue".to_string());
    }
    CandidateScore {
        provider: cand.provider.clone(),
        model: cand.model.clone(),
        tier: caps.map(|c| c.tier.as_str().to_string()),
        fit_rank: caps.map(|c| class_fit(class, &cand.model, c.tier)),
        price_known: price.is_some(),
        input_per_m,
        output_per_m,
        est_cost_usd,
        context_window: caps.and_then(|c| c.context_window),
        eligible: true,
        note,
    }
}

/// Candidate ordering: known fit before unknown fit, better fit
/// first; within the same fit, a known price before an unknown one
/// (an unknown price is not a cheap price), then estimated cost
/// ascending, then pool order so the result is stable.
fn cmp_candidates(
    a: &(usize, CandidateScore),
    b: &(usize, CandidateScore),
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    b.1.eligible
        .cmp(&a.1.eligible)
        .then(a.1.fit_rank.is_none().cmp(&b.1.fit_rank.is_none()))
        .then(b.1.fit_rank.cmp(&a.1.fit_rank))
        .then(a.1.est_cost_usd.is_none().cmp(&b.1.est_cost_usd.is_none()))
        .then(
            a.1.est_cost_usd
                .unwrap_or(f64::INFINITY)
                .partial_cmp(&b.1.est_cost_usd.unwrap_or(f64::INFINITY))
                .unwrap_or(Ordering::Equal),
        )
        .then(a.0.cmp(&b.0))
}

/// Decide which candidate runs a task. Returns `None` only for an
/// empty pool (a caller bug — setup guarantees a non-empty pool).
///
/// Order of operations: score everyone; apply the long-context
/// window filter (only when at least one candidate's window is
/// verified sufficient — otherwise nothing is filtered and the
/// reason says so); apply the per-task budget (only known prices
/// can be compared against it); rank what remains.
pub fn decide(
    task: &str,
    prompt_tokens: u64,
    candidates: &[Candidate],
    budget_per_task: Option<f64>,
) -> Option<ModelDecision> {
    if candidates.is_empty() {
        return None;
    }
    let classification = classify(task, prompt_tokens);
    let class = classification.class;
    let mut scores: Vec<CandidateScore> =
        candidates.iter().map(|c| score_candidate(class, c, prompt_tokens)).collect();

    // Long-context: a candidate whose verified window cannot hold
    // the input is out — but only when some candidate CAN hold it.
    // If none can (or none is verified), filtering would leave an
    // empty pool, so everyone stays and the reason records it.
    let required = prompt_tokens.max(ASSUMED_INPUT_TOKENS) + ASSUMED_OUTPUT_TOKENS;
    let mut window_note: Option<String> = None;
    if class == TaskClass::LongContext {
        let any_sufficient =
            scores.iter().any(|s| s.context_window.map(|w| w >= required).unwrap_or(false));
        if any_sufficient {
            for s in &mut scores {
                let sufficient = s.context_window.map(|w| w >= required).unwrap_or(false);
                if !sufficient {
                    s.eligible = false;
                    s.note = Some(match s.context_window {
                        Some(w) => {
                            format!("context window {w} < required {required}")
                        }
                        None => format!(
                            "context window unverified; another candidate's window is verified ≥ {required}"
                        ),
                    });
                }
            }
        } else {
            window_note = Some(format!(
                "no candidate has a verified context window ≥ {required} tokens; ranked on fit and cost"
            ));
        }
    }

    // Budget: only known prices can be tested against it. If some
    // eligible candidate fits, the rest are out. If none fits, the
    // cheapest known-price candidate runs and the decision records
    // the over-budget fact instead of hiding it.
    let mut over_budget = false;
    let mut budget_note: Option<String> = None;
    if let Some(budget) = budget_per_task {
        let known: Vec<usize> = scores
            .iter()
            .enumerate()
            .filter(|(_, s)| s.eligible && s.est_cost_usd.is_some())
            .map(|(i, _)| i)
            .collect();
        if known.is_empty() {
            budget_note = Some(format!(
                "router budget ${budget:.4} not applied: no eligible candidate has a known price"
            ));
        } else {
            let within: Vec<usize> = known
                .iter()
                .copied()
                .filter(|&i| scores[i].est_cost_usd.map(|c| c <= budget).unwrap_or(false))
                .collect();
            if !within.is_empty() {
                let mut keep = vec![false; scores.len()];
                for &i in &within {
                    keep[i] = true;
                }
                for (i, s) in scores.iter_mut().enumerate() {
                    if s.eligible && !keep[i] {
                        s.eligible = false;
                        s.note = Some(format!(
                            "estimated cost exceeds the router budget ${budget:.4}"
                        ));
                    }
                }
                budget_note = Some(format!(
                    "router budget ${budget:.4} applied: only candidates within it were considered"
                ));
            } else {
                over_budget = true;
                let cheapest = *known
                    .iter()
                    .min_by(|&&a, &&b| {
                        scores[a]
                            .est_cost_usd
                            .unwrap_or(f64::INFINITY)
                            .partial_cmp(&scores[b].est_cost_usd.unwrap_or(f64::INFINITY))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .expect("known is non-empty");
                for (i, s) in scores.iter_mut().enumerate() {
                    if s.eligible && i != cheapest {
                        s.eligible = false;
                        s.note = Some(
                            "over the router budget; the cheapest known-price candidate was picked instead"
                                .to_string(),
                        );
                    }
                }
                budget_note = Some(format!(
                    "all known-price candidates exceed the router budget ${budget:.4}; picked the cheapest known"
                ));
            }
        }
    }

    // Rank: eligible candidates first, each group in rank order.
    let mut indexed: Vec<(usize, CandidateScore)> = scores.into_iter().enumerate().collect();
    indexed.sort_by(cmp_candidates);
    let ranked: Vec<CandidateScore> = indexed.into_iter().map(|(_, s)| s).collect();
    let winner = ranked.iter().find(|s| s.eligible).cloned()?;

    let reason = build_reason(
        class,
        &winner,
        &ranked,
        window_note.as_deref(),
        budget_note.as_deref(),
        prompt_tokens,
    );
    Some(ModelDecision {
        task_class: class,
        chosen_provider: winner.provider.clone(),
        chosen_model: winner.model.clone(),
        reason,
        source: DecisionSource::Router,
        over_budget,
        candidates: ranked,
    })
}

fn build_reason(
    class: TaskClass,
    winner: &CandidateScore,
    ranked: &[CandidateScore],
    window_note: Option<&str>,
    budget_note: Option<&str>,
    prompt_tokens: u64,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    match (&winner.tier, winner.fit_rank) {
        (Some(tier), Some(rank)) => {
            parts.push(format!("{tier} tier (fit rank {rank}) for a {} task", class.as_str()));
        }
        _ => {
            parts.push(format!(
                "fit unknown for a {} task — no candidate in the pool has catalogue tier data, so pool order decided",
                class.as_str()
            ));
        }
    }
    match winner.est_cost_usd {
        Some(est) => {
            let input_tokens =
                if prompt_tokens == 0 { ASSUMED_INPUT_TOKENS } else { prompt_tokens };
            let cheapest_in_fit = ranked
                .iter()
                .filter(|s| s.eligible && s.fit_rank == winner.fit_rank)
                .filter_map(|s| s.est_cost_usd)
                .fold(f64::INFINITY, f64::min);
            if (est - cheapest_in_fit).abs() < f64::EPSILON {
                parts.push(format!(
                    "cheapest known estimated cost among equally-fitting candidates (${est:.4} for ~{input_tokens} input + {ASSUMED_OUTPUT_TOKENS} output tokens)"
                ));
            } else {
                parts.push(format!(
                    "estimated cost ${est:.4} (~{input_tokens} input + {ASSUMED_OUTPUT_TOKENS} output tokens)"
                ));
            }
        }
        None => {
            parts.push(
                "price unknown in the catalogue — recorded as unknown, never treated as free"
                    .to_string(),
            );
        }
    }
    if class == TaskClass::LongContext {
        if let Some(w) = winner.context_window {
            parts.push(format!("context window {w} verified for this input size"));
        }
    }
    if let Some(n) = window_note {
        parts.push(n.to_string());
    }
    if let Some(n) = budget_note {
        parts.push(n.to_string());
    }
    parts.join("; ")
}

/// A decision recorded for a model a human picked (`/model`). The
/// candidate is still scored, so the record shows what the manual
/// pick's fit and cost look like next to the pool.
pub fn manual_decision(provider: &str, model: &str, task_class: TaskClass) -> ModelDecision {
    let cand = Candidate { provider: provider.to_string(), model: model.to_string() };
    let score = score_candidate(task_class, &cand, 0);
    ModelDecision {
        task_class,
        chosen_provider: provider.to_string(),
        chosen_model: model.to_string(),
        reason: "chosen manually with /model; the router did not pick this turn's model"
            .to_string(),
        source: DecisionSource::Manual,
        over_budget: false,
        candidates: vec![score],
    }
}

/// A caller-chosen model for a team member (agent teams): the
/// spawning call picked the model — an explicit pin, or the
/// session default — not the router. Recorded on the member's
/// config so its run never re-decides its own start (the member
/// keeps the pool for resolving teammates and its own
/// delegations) and its trace shows why it ran on that model.
pub fn spawn_decision(provider: &str, model: &str, task_class: TaskClass) -> ModelDecision {
    let cand = Candidate {
        provider: provider.to_string(),
        model: model.to_string(),
    };
    let score = score_candidate(task_class, &cand, 0);
    ModelDecision {
        task_class,
        chosen_provider: provider.to_string(),
        chosen_model: model.to_string(),
        reason: "chosen by the team spawn (pin or session default); the router did not pick this agent's model"
            .to_string(),
        source: DecisionSource::Manual,
        over_budget: false,
        candidates: vec![score],
    }
}

/// The router's candidate pool with live providers attached — what
/// `setup` builds and the agent routes over.
#[derive(Clone)]
pub struct RouterPool {
    pub candidates: Vec<RouterCandidate>,
    pub budget_per_task: Option<f64>,
}

/// One pool entry: the identity the router scores, plus the built
/// provider to run when it wins.
#[derive(Clone)]
pub struct RouterCandidate {
    pub provider_id: String,
    pub model: String,
    pub provider: Arc<dyn Provider>,
}

impl RouterPool {
    pub fn specs(&self) -> Vec<Candidate> {
        self.candidates
            .iter()
            .map(|c| Candidate { provider: c.provider_id.clone(), model: c.model.clone() })
            .collect()
    }

    pub fn provider_for(&self, provider_id: &str, model: &str) -> Option<Arc<dyn Provider>> {
        self.candidates
            .iter()
            .find(|c| c.provider_id == provider_id && c.model == model)
            .map(|c| c.provider.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(provider: &str, model: &str) -> Candidate {
        Candidate { provider: provider.to_string(), model: model.to_string() }
    }

    #[test]
    fn classifier_table() {
        let class = |task: &str| classify(task, 100).class;
        assert_eq!(class("Fix the bug in src/agent.rs and make the tests pass"), TaskClass::Code);
        assert_eq!(
            class("Design a caching strategy and compare the trade-offs"),
            TaskClass::Reasoning
        );
        assert_eq!(class("Summarize this paragraph in one sentence"), TaskClass::Quick);
        assert_eq!(class("hello there"), TaskClass::General);
        // A file mention alone does not make a quick task a code task.
        assert_eq!(class("summarize src/main.rs"), TaskClass::Quick);
        // Long context by size, whatever the wording.
        assert_eq!(classify("summarize this", 40_000).class, TaskClass::LongContext);
        // Long context by file count.
        assert_eq!(
            class("read a.rs b.rs c.rs d.rs e.rs f.rs and tell me what changed"),
            TaskClass::LongContext
        );
    }

    #[test]
    fn known_fit_beats_unknown_fit() {
        let d = decide(
            "write a short status update",
            100,
            &[cand("custom", "mystery-1"), cand("anthropic", "claude-haiku-4-5")],
            None,
        )
        .unwrap();
        assert_eq!(d.chosen_model, "claude-haiku-4-5");
        assert_eq!(d.source, DecisionSource::Router);
        // The unknown-fit candidate is still recorded, marked unknown.
        let unknown = d.candidates.iter().find(|c| c.model == "mystery-1").unwrap();
        assert_eq!(unknown.tier, None);
        assert_eq!(unknown.fit_rank, None);
    }

    #[test]
    fn cheaper_wins_within_same_tier() {
        // All Strong for a general task: sonnet $3/$15, command-a
        // $2.50/$10, gpt-4.1 $2/$8 → gpt-4.1 is cheapest.
        let d = decide(
            "draft the weekly update",
            4_000,
            &[
                cand("anthropic", "claude-sonnet-4-5"),
                cand("cohere", "command-a"),
                cand("openai", "gpt-4.1"),
            ],
            None,
        )
        .unwrap();
        assert_eq!(d.task_class, TaskClass::General);
        assert_eq!(d.chosen_model, "gpt-4.1");
        assert!(d.reason.contains("cheapest"), "reason: {}", d.reason);
    }

    #[test]
    fn fit_beats_price_across_tiers() {
        // Reasoning wants the frontier model even though it costs more.
        let d = decide(
            "Analyze these results and explain why the latency regressed",
            4_000,
            &[cand("anthropic", "claude-sonnet-4-5"), cand("anthropic", "claude-opus-4-5")],
            None,
        )
        .unwrap();
        assert_eq!(d.task_class, TaskClass::Reasoning);
        assert_eq!(d.chosen_model, "claude-opus-4-5");
    }

    #[test]
    fn quick_prefers_the_smallest_adequate_tier() {
        let d = decide(
            "Summarize this changelog in three bullets",
            500,
            &[cand("anthropic", "claude-opus-4-5"), cand("anthropic", "claude-haiku-4-5")],
            None,
        )
        .unwrap();
        assert_eq!(d.task_class, TaskClass::Quick);
        assert_eq!(d.chosen_model, "claude-haiku-4-5");
    }

    #[test]
    fn budget_cap_picks_within_budget() {
        // At 4,000 input tokens: opus est. $0.045, haiku est. $0.009.
        let pool = &[cand("anthropic", "claude-opus-4-5"), cand("anthropic", "claude-haiku-4-5")];
        let d = decide("Analyze the design and compare the options", 4_000, pool, Some(0.01))
            .unwrap();
        assert_eq!(d.chosen_model, "claude-haiku-4-5");
        assert!(!d.over_budget);
    }

    #[test]
    fn budget_cap_over_budget_is_honest() {
        // Budget below every known price: the cheapest known runs
        // and the decision says it is over budget.
        let pool = &[cand("anthropic", "claude-opus-4-5"), cand("anthropic", "claude-sonnet-4-5")];
        let d = decide("Analyze the design and compare the options", 4_000, pool, Some(0.001))
            .unwrap();
        assert_eq!(d.chosen_model, "claude-sonnet-4-5");
        assert!(d.over_budget);
        assert!(d.reason.contains("exceed the router budget"), "reason: {}", d.reason);
    }

    #[test]
    fn unknown_price_is_never_treated_as_free() {
        // Same tier (Standard): the local model has no price; the
        // priced model must win on cost, not lose to a phantom $0.
        let d = decide(
            "draft the weekly update",
            4_000,
            &[cand("ollama", "llama3.3"), cand("openai", "gpt-5-mini")],
            None,
        )
        .unwrap();
        assert_eq!(d.chosen_model, "gpt-5-mini");
        let local = d.candidates.iter().find(|c| c.model == "llama3.3").unwrap();
        assert_eq!(local.est_cost_usd, None);
        assert!(!local.price_known);
    }

    #[test]
    fn long_context_filters_windows_that_cannot_hold_the_input() {
        let d = decide(
            "read all of this carefully",
            150_000,
            &[
                cand("anthropic", "claude-sonnet-4-5"), // 200k window, Strong
                cand("groq", "llama-3.1-8b-instant"),   // 128k window — too small
                cand("google", "gemini-2.5-pro"),       // 1M window, Frontier
            ],
            None,
        )
        .unwrap();
        assert_eq!(d.task_class, TaskClass::LongContext);
        assert_eq!(d.chosen_model, "gemini-2.5-pro");
        let small = d.candidates.iter().find(|c| c.model == "llama-3.1-8b-instant").unwrap();
        assert!(!small.eligible);
    }

    #[test]
    fn long_context_with_no_sufficient_window_still_decides() {
        let d = decide(
            "read all of this carefully",
            150_000,
            &[cand("groq", "llama-3.1-8b-instant")],
            None,
        )
        .unwrap();
        assert_eq!(d.chosen_model, "llama-3.1-8b-instant");
        assert!(d.reason.contains("no candidate has a verified context window"), "{}", d.reason);
    }

    #[test]
    fn manual_decision_is_marked_manual() {
        let d = manual_decision("anthropic", "claude-sonnet-4-5", TaskClass::Code);
        assert_eq!(d.source, DecisionSource::Manual);
        assert_eq!(d.chosen_model, "claude-sonnet-4-5");
        assert!(d.notice_line().contains("manual model"));
    }

    #[test]
    fn empty_pool_decides_nothing() {
        assert!(decide("anything", 10, &[], None).is_none());
    }
}
