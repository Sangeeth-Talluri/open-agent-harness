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
//!
//! **Outcome-fed adjustment** (`decide_with_outcomes`): when the
//! caller supplies the run-outcome aggregates (`crate::outcomes`),
//! a candidate's recorded track record may reorder candidates
//! WITHIN a fit group — never across fit groups, never past the
//! budget/window filters, never onto the throne alone. A track
//! record speaks only with at least
//! `outcomes::MIN_STRONG_OUTCOMES` strong outcomes behind it;
//! below that the record says "insufficient history" and the
//! catalogue ranking stands. The evidence for every candidate is
//! attached to the decision, so the pick stays fully explainable.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::outcomes::OutcomeBook;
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

/// The thinking level a task class asks for on models that take
/// one (see `spec::thinking_level_for_model`). Thinking tokens
/// bill at the output rate and can dominate a call's cost, and at
/// least one current family defaults to `high` when the field is
/// absent — so the level is always chosen, never inherited:
/// mechanical work thinks little, code and reasoning think hard,
/// and `xhigh` is reserved for explicit escalation (a run that
/// already switched models after provider errors).
pub fn thinking_level_for(class: TaskClass, escalated: bool) -> &'static str {
    if escalated {
        return "xhigh";
    }
    match class {
        TaskClass::Quick => "low",
        TaskClass::General | TaskClass::LongContext => "medium",
        TaskClass::Code | TaskClass::Reasoning => "high",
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

/// One candidate's recorded track record for the decision's task
/// class, attached by `decide_with_outcomes` (never by plain
/// `decide`, and never when the ledger is empty — a decision made
/// without history serializes exactly as it always has).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutcomeEvidence {
    /// Recorded runs of this model on this task class.
    pub runs: u32,
    pub strong_successes: u32,
    pub strong_failures: u32,
    /// Strong success rate — present only when the evidence
    /// threshold was met; below it there is no rate to quote.
    pub success_rate: Option<f64>,
    /// Provider-error switches in the model's last 10 runs (any
    /// class): the reliability signal, which is per-model.
    pub recent_switches: u32,
    /// Enough recent provider-error switches to demote the model
    /// below equally-fitting reliable candidates.
    pub unreliable: bool,
    /// The threshold was met, so this evidence was allowed to
    /// move rankings within the fit group.
    pub applied: bool,
    /// The evidence, in words (also what `oah route` prints).
    pub note: String,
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
    /// The thinking level this candidate would run at for the
    /// class, when the model takes one (Gemini 4 family). `None`
    /// = the field is omitted for this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// Whether the candidate survived the class/budget filters.
    pub eligible: bool,
    /// Why it was filtered out, when it was.
    pub note: Option<String>,
    /// The candidate's outcome history for this class, when the
    /// decision was made with an outcome book. Absent (and absent
    /// from the serialized record) otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<OutcomeEvidence>,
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
        if let Some(level) = &self.thinking_level {
            line.push_str(&format!(" · thinking {level}"));
        }
        if let Some(o) = &self.outcome {
            line.push_str(&format!(" · history: {}", o.note));
            if o.unreliable {
                line.push_str(&format!(
                    " · UNRELIABLE: {} provider-error switches in its last 10 runs",
                    o.recent_switches
                ));
            }
        }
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
    } else if price.as_ref().map(|p| p.free_tier).unwrap_or(false) {
        note = Some("free tier — $0 within the provider allowance".to_string());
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
        thinking_level: spec::thinking_level_for_model(
            &cand.model,
            thinking_level_for(class, false),
        )
        .map(|s| s.to_string()),
        eligible: true,
        note,
        outcome: None,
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

/// Decide which candidate runs a task, from the catalogue alone.
/// Returns `None` only for an empty pool (a caller bug — setup
/// guarantees a non-empty pool).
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
    decide_impl(task, prompt_tokens, candidates, budget_per_task, None)
}

/// Decide with the run-outcome ledger applied
/// (`crate::outcomes`): the catalogue decision, adjusted by
/// recorded track records under the rules on
/// [`apply_outcome_history`]. A missing or empty book is exactly
/// [`decide`] — same pick, same reason, no evidence attached.
pub fn decide_with_outcomes(
    task: &str,
    prompt_tokens: u64,
    candidates: &[Candidate],
    budget_per_task: Option<f64>,
    book: Option<&OutcomeBook>,
) -> Option<ModelDecision> {
    match book {
        Some(book) if !book.is_empty() => {
            decide_impl(task, prompt_tokens, candidates, budget_per_task, Some(book))
        }
        _ => decide_impl(task, prompt_tokens, candidates, budget_per_task, None),
    }
}

fn decide_impl(
    task: &str,
    prompt_tokens: u64,
    candidates: &[Candidate],
    budget_per_task: Option<f64>,
    book: Option<&OutcomeBook>,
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
    let mut ranked: Vec<CandidateScore> = indexed.into_iter().map(|(_, s)| s).collect();

    // Outcome history (when a book was supplied): attach the
    // evidence to every candidate, then let proven track records
    // reorder WITHIN fit groups. With no book this is skipped
    // entirely and the decision is the catalogue's alone.
    let outcome_note = book.map(|book| apply_outcome_history(class, &mut ranked, book));

    let winner = ranked.iter().find(|s| s.eligible).cloned()?;

    let reason = build_reason(
        class,
        &winner,
        &ranked,
        window_note.as_deref(),
        budget_note.as_deref(),
        outcome_note.as_deref(),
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

/// The success rate an unproven candidate is treated as having
/// when proven and unproven candidates share a fit group: no
/// evidence is neutral — a proven candidate must beat a coin
/// flip to outrank an unproven one, and falls below it when its
/// record is worse than that.
const NEUTRAL_RATE: f64 = 0.5;

/// Build one candidate's outcome evidence for this class from
/// the book. The note is the words the decision record (and
/// `oah route`) shows.
fn evidence_for(book: &OutcomeBook, class: TaskClass, cand: &CandidateScore) -> OutcomeEvidence {
    let stats = book.stats_for(&cand.provider, &cand.model, class.as_str());
    let recent_switches = book.recent_switches(&cand.provider, &cand.model) as u32;
    let unreliable = book.is_unreliable(&cand.provider, &cand.model);
    match stats {
        None => OutcomeEvidence {
            runs: 0,
            strong_successes: 0,
            strong_failures: 0,
            success_rate: None,
            recent_switches,
            unreliable,
            applied: false,
            note: format!("no recorded history for {} tasks", class.as_str()),
        },
        Some(s) => {
            let strong = s.strong_outcomes();
            let applied = s.meets_threshold();
            let note = if applied {
                format!(
                    "track record: {}/{} strong successes ({:.2}) over {} runs",
                    s.strong_successes,
                    strong,
                    s.success_rate().unwrap_or(0.0),
                    s.runs
                )
            } else {
                format!(
                    "insufficient history ({} strong outcomes in {} runs)",
                    strong, s.runs
                )
            };
            OutcomeEvidence {
                runs: s.runs,
                strong_successes: s.strong_successes,
                strong_failures: s.strong_failures,
                success_rate: if applied { s.success_rate() } else { None },
                recent_switches,
                unreliable,
                applied,
                note,
            }
        }
    }
}

/// One candidate's evidence as a sentence for the decision
/// reason.
fn evidence_sentence(c: &CandidateScore, class: TaskClass) -> String {
    match &c.outcome {
        Some(o) if o.applied => format!(
            "{}/{} has {}/{} strong successes ({:.2}) on {} tasks",
            c.provider,
            c.model,
            o.strong_successes,
            o.strong_successes + o.strong_failures,
            o.success_rate.unwrap_or(0.0),
            class.as_str()
        ),
        Some(o) => format!(
            "{}/{} has insufficient history ({} strong outcomes)",
            c.provider,
            c.model,
            o.strong_successes + o.strong_failures
        ),
        None => format!("{}/{} has no recorded history", c.provider, c.model),
    }
}

/// Apply the outcome book to a catalogue-ranked candidate list:
/// attach evidence to everyone, then reorder ELIGIBLE candidates
/// within each fit group (equal `fit_rank`; unknown-fit is its
/// own group, so history can never lift a model across the
/// known/unknown fit line). Within a group: reliable candidates
/// first (a model with ≥ `outcomes::UNRELIABLE_SWITCHES`
/// provider-error switches in its last 10 runs is demoted below
/// equally-fitting reliable ones), then proven candidates by
/// strong success rate, with unproven candidates standing at
/// [`NEUTRAL_RATE`]. The sort is stable, so full ties keep the
/// catalogue order. Eligibility is never changed — outcomes
/// cannot filter anyone in or out, rescue an over-budget
/// candidate, or move the only eligible candidate. Returns the
/// reason sentence describing what the history did.
fn apply_outcome_history(
    class: TaskClass,
    ranked: &mut Vec<CandidateScore>,
    book: &OutcomeBook,
) -> String {
    for cand in ranked.iter_mut() {
        cand.outcome = Some(evidence_for(book, class, cand));
    }
    let catalogue_winner = ranked.iter().find(|s| s.eligible).cloned();
    let eligible = ranked.iter().filter(|s| s.eligible).count();
    if eligible > 1 {
        // Segments of eligible candidates sharing a fit_rank are
        // contiguous in the catalogue ranking (eligible first,
        // then fit known-before-unknown, then fit descending).
        let mut start = 0;
        while start < ranked.len() {
            if !ranked[start].eligible {
                break;
            }
            let fit = ranked[start].fit_rank;
            let mut end = start + 1;
            while end < ranked.len() && ranked[end].eligible && ranked[end].fit_rank == fit {
                end += 1;
            }
            if end - start > 1 {
                ranked[start..end].sort_by(|a, b| {
                    let (ea, eb) = (a.outcome.as_ref(), b.outcome.as_ref());
                    let rate = |e: Option<&OutcomeEvidence>| -> f64 {
                        e.and_then(|e| if e.applied { e.success_rate } else { None })
                            .unwrap_or(NEUTRAL_RATE)
                    };
                    let unreliable =
                        |e: Option<&OutcomeEvidence>| e.map(|e| e.unreliable).unwrap_or(false);
                    unreliable(ea)
                        .cmp(&unreliable(eb))
                        .then(
                            rate(eb)
                                .partial_cmp(&rate(ea))
                                .unwrap_or(std::cmp::Ordering::Equal),
                        )
                });
            }
            start = end;
        }
    }
    let winner = ranked.iter().find(|s| s.eligible);
    match (catalogue_winner, winner) {
        (Some(old), Some(new))
            if old.provider != new.provider || old.model != new.model =>
        {
            let mut note = format!(
                "outcome history moved the pick from {}/{} to {}/{}: {}; {}",
                old.provider,
                old.model,
                new.provider,
                new.model,
                evidence_sentence(new, class),
                evidence_sentence(&old, class)
            );
            if old.outcome.as_ref().map(|o| o.unreliable).unwrap_or(false)
                && !new.outcome.as_ref().map(|o| o.unreliable).unwrap_or(false)
            {
                note.push_str(&format!(
                    "; {}/{} was demoted for reliability ({} provider-error switches in its last 10 runs)",
                    old.provider,
                    old.model,
                    old.outcome.as_ref().map(|o| o.recent_switches).unwrap_or(0)
                ));
            }
            note
        }
        (_, Some(new)) => match &new.outcome {
            Some(o) if o.applied => format!(
                "outcome history confirms the pick: {}",
                evidence_sentence(new, class)
            ),
            Some(o) => format!(
                "insufficient history ({} strong outcomes) for the pick — ranked on the catalogue alone",
                o.strong_successes + o.strong_failures
            ),
            None => "ranked on the catalogue alone".to_string(),
        },
        _ => "ranked on the catalogue alone".to_string(),
    }
}

fn build_reason(
    class: TaskClass,
    winner: &CandidateScore,
    ranked: &[CandidateScore],
    window_note: Option<&str>,
    budget_note: Option<&str>,
    outcome_note: Option<&str>,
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
    if let Some(n) = outcome_note {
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
    /// The run-outcome aggregates loaded at setup, when any:
    /// decisions over this pool are outcome-fed. `None` (tests,
    /// embedding) is the catalogue alone.
    pub outcomes: Option<OutcomeBook>,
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

    fn outcome_rec(
        provider: &str,
        model: &str,
        class: &str,
        eval_passed: Option<bool>,
        provider_error_switch: bool,
    ) -> crate::outcomes::OutcomeRecord {
        crate::outcomes::OutcomeRecord {
            ts: 100.0,
            provider: provider.to_string(),
            model: model.to_string(),
            task_class: class.to_string(),
            completed: true,
            checks_passed: None,
            checks_failed: None,
            critic: None,
            eval_passed,
            provider_error_switch,
            stop_reason: "completed".to_string(),
            blocked_command: None,
            human_action: None,
        }
    }

    fn book_with(records: Vec<crate::outcomes::OutcomeRecord>) -> OutcomeBook {
        OutcomeBook::aggregate(&records)
    }

    fn strong(provider: &str, model: &str, class: &str, passed: bool, n: usize) -> Vec<crate::outcomes::OutcomeRecord> {
        (0..n).map(|_| outcome_rec(provider, model, class, Some(passed), false)).collect()
    }

    #[test]
    fn empty_book_decides_exactly_like_no_book() {
        let pool = &[
            cand("anthropic", "claude-sonnet-4-5"),
            cand("cohere", "command-a"),
            cand("openai", "gpt-4.1"),
        ];
        let plain = decide("draft the weekly update", 4_000, pool, None).unwrap();
        let with_none =
            decide_with_outcomes("draft the weekly update", 4_000, pool, None, None).unwrap();
        let with_empty = decide_with_outcomes(
            "draft the weekly update",
            4_000,
            pool,
            None,
            Some(&OutcomeBook::default()),
        )
        .unwrap();
        assert_eq!(plain, with_none);
        assert_eq!(plain, with_empty);
        assert!(plain.candidates.iter().all(|c| c.outcome.is_none()));
    }

    #[test]
    fn below_threshold_history_changes_nothing() {
        // Sonnet has 2 strong successes on general tasks — below
        // the threshold of 3, so the catalogue pick stands.
        let book = book_with(strong("anthropic", "claude-sonnet-4-5", "general", true, 2));
        let pool = &[cand("anthropic", "claude-sonnet-4-5"), cand("openai", "gpt-4.1")];
        let d = decide_with_outcomes("draft the weekly update", 4_000, pool, None, Some(&book))
            .unwrap();
        assert_eq!(d.chosen_model, "gpt-4.1", "cheapest in fit still wins: {}", d.reason);
        let sonnet = d.candidates.iter().find(|c| c.model == "claude-sonnet-4-5").unwrap();
        let ev = sonnet.outcome.as_ref().unwrap();
        assert!(!ev.applied);
        assert_eq!(ev.success_rate, None);
        assert!(ev.note.contains("insufficient history (2 strong outcomes"), "{}", ev.note);
        assert!(
            d.reason.contains("insufficient history (0 strong outcomes)"),
            "reason: {}",
            d.reason
        );
    }

    #[test]
    fn proven_history_reorders_within_the_fit_group() {
        // Same fit (all Strong for a general task): today the
        // cheapest (gpt-4.1) wins. Sonnet is 5/5, gpt-4.1 is 0/5 —
        // the track record moves the pick to sonnet.
        let mut records = strong("anthropic", "claude-sonnet-4-5", "general", true, 5);
        records.extend(strong("openai", "gpt-4.1", "general", false, 5));
        let book = book_with(records);
        let pool = &[
            cand("anthropic", "claude-sonnet-4-5"),
            cand("cohere", "command-a"),
            cand("openai", "gpt-4.1"),
        ];
        let d = decide_with_outcomes("draft the weekly update", 4_000, pool, None, Some(&book))
            .unwrap();
        assert_eq!(d.chosen_model, "claude-sonnet-4-5", "reason: {}", d.reason);
        assert!(d.reason.contains("outcome history moved the pick"), "reason: {}", d.reason);
        assert!(d.reason.contains("5/5 strong successes (1.00)"), "reason: {}", d.reason);
        let winner = &d.candidates[0];
        let ev = winner.outcome.as_ref().unwrap();
        assert!(ev.applied);
        assert_eq!(ev.success_rate, Some(1.0));
        assert!(winner.summary_line().contains("history: track record"), "{}", winner.summary_line());
        let loser = d.candidates.iter().find(|c| c.model == "gpt-4.1").unwrap();
        assert_eq!(loser.outcome.as_ref().unwrap().success_rate, Some(0.0));
    }

    #[test]
    fn history_never_crosses_fit_groups() {
        // Reasoning: opus (frontier fit) is 0/5, haiku (fast fit)
        // is 5/5. Fit still decides — history only orders WITHIN
        // a fit group.
        let mut records = strong("anthropic", "claude-opus-4-5", "reasoning", false, 5);
        records.extend(strong("anthropic", "claude-haiku-4-5", "reasoning", true, 5));
        let book = book_with(records);
        let pool = &[cand("anthropic", "claude-sonnet-4-5"), cand("anthropic", "claude-opus-4-5"), cand("anthropic", "claude-haiku-4-5")];
        let d = decide_with_outcomes(
            "Analyze these results and explain why the latency regressed",
            4_000,
            pool,
            None,
            Some(&book),
        )
        .unwrap();
        assert_eq!(d.chosen_model, "claude-opus-4-5", "reason: {}", d.reason);
    }

    #[test]
    fn unknown_fit_is_never_rescued_by_history() {
        // A perfect record cannot lift an unknown-fit model above
        // a known-fit one.
        let book = book_with(strong("custom", "mystery-1", "general", true, 6));
        let pool = &[cand("custom", "mystery-1"), cand("anthropic", "claude-haiku-4-5")];
        let d = decide_with_outcomes("draft the weekly update", 4_000, pool, None, Some(&book))
            .unwrap();
        assert_eq!(d.chosen_model, "claude-haiku-4-5", "reason: {}", d.reason);
        let mystery = d.candidates.iter().find(|c| c.model == "mystery-1").unwrap();
        assert!(mystery.outcome.as_ref().unwrap().applied, "its evidence is real, just outranked on fit");
    }

    #[test]
    fn reliability_demotion_within_the_fit_group() {
        // gpt-4.1 is the cheapest in its fit group but its runs
        // keep switching away over provider errors (2 in its last
        // 10, weak-evidence runs — reliability needs no verdicts).
        let switches: Vec<_> = (0..2)
            .map(|_| outcome_rec("openai", "gpt-4.1", "general", None, true))
            .collect();
        let book = book_with(switches);
        let pool = &[cand("anthropic", "claude-sonnet-4-5"), cand("openai", "gpt-4.1")];
        let plain = decide("draft the weekly update", 4_000, pool, None).unwrap();
        assert_eq!(plain.chosen_model, "gpt-4.1");
        let d = decide_with_outcomes("draft the weekly update", 4_000, pool, None, Some(&book))
            .unwrap();
        assert_eq!(d.chosen_model, "claude-sonnet-4-5", "reason: {}", d.reason);
        assert!(d.reason.contains("demoted for reliability"), "reason: {}", d.reason);
        let gpt = d.candidates.iter().find(|c| c.model == "gpt-4.1").unwrap();
        assert!(gpt.outcome.as_ref().unwrap().unreliable);
    }

    #[test]
    fn the_only_candidate_is_never_demoted_away() {
        let mut records = strong("openai", "gpt-4.1", "general", false, 5);
        records[0].provider_error_switch = true;
        records[1].provider_error_switch = true;
        let book = book_with(records);
        let pool = &[cand("openai", "gpt-4.1")];
        let d = decide_with_outcomes("draft the weekly update", 4_000, pool, None, Some(&book))
            .unwrap();
        assert_eq!(d.chosen_model, "gpt-4.1");
        assert!(d.candidates[0].eligible);
    }

    #[test]
    fn manual_decision_carries_no_outcome_evidence() {
        let d = manual_decision("anthropic", "claude-sonnet-4-5", TaskClass::Code);
        assert!(d.candidates[0].outcome.is_none());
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

    #[test]
    fn thinking_level_follows_task_class() {
        assert_eq!(thinking_level_for(TaskClass::Quick, false), "low");
        assert_eq!(thinking_level_for(TaskClass::General, false), "medium");
        assert_eq!(thinking_level_for(TaskClass::LongContext, false), "medium");
        assert_eq!(thinking_level_for(TaskClass::Code, false), "high");
        assert_eq!(thinking_level_for(TaskClass::Reasoning, false), "high");
        // xhigh only on explicit escalation, whatever the class.
        assert_eq!(thinking_level_for(TaskClass::Quick, true), "xhigh");
        assert_eq!(thinking_level_for(TaskClass::Code, true), "xhigh");
    }

    #[test]
    fn dry_run_line_shows_thinking_level_for_gemini_4() {
        let pool = &[cand("gemini", "gemini-4-hydrogen"), cand("gemini", "gemini-3.5-flash-lite")];
        let d = decide("Summarize this paragraph in one sentence", 100, pool, None).unwrap();
        let hydrogen = d.candidates.iter().find(|c| c.model == "gemini-4-hydrogen").unwrap();
        assert_eq!(hydrogen.thinking_level.as_deref(), Some("low"));
        assert!(hydrogen.summary_line().contains("thinking low"), "{}", hydrogen.summary_line());
        // Models that do not take the field show nothing.
        let lite = d.candidates.iter().find(|c| c.model == "gemini-3.5-flash-lite").unwrap();
        assert_eq!(lite.thinking_level, None);
        assert!(!lite.summary_line().contains("thinking"), "{}", lite.summary_line());
    }
}
