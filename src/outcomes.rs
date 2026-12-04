//! Outcome-fed routing: the run-outcome ledger and its aggregates.
//!
//! The router (`crate::router`) decides from the static catalogue.
//! This module is the feedback path: every finished run that used
//! a model leaves one record in `outcomes.jsonl` (the oah data
//! dir, next to `lessons.jsonl`), extracted deterministically from
//! trace facts — the same capture points and the same signal
//! definitions the lessons loop uses (`crate::lessons`). No model
//! calls, no free-form judgement: a record is counts and verdicts
//! that were already in the trace.
//!
//! Aggregation is per (provider, model, task class). A run is a
//! **strong success** when it completed AND carried at least one
//! positive evaluative signal (checks ran and all passed, an eval
//! pass, a critic pass) AND no negative one; a **strong failure**
//! when any negative signal is present (a failed check, an eval
//! failure, a critic BLOCK). A run with no evaluative signal at
//! all still records its completion and provider-error facts, but
//! it is *weak evidence* and never moves a ranking — see
//! `router::decide_with_outcomes` for what the aggregates may and
//! may not do.
//!
//! Attribution: one record per run, credited to the model the run
//! STARTED on (the router's pick, or the manual/pinned model).
//! When a run switched models mid-run, the record for the start
//! model carries `provider_error_switch` (for a provider-error
//! switch away from it), which is exactly the reliability signal
//! the router demotes on; the completion facts of a switched run
//! are shared with the fallback model in reality, and the switch
//! flag is how the ledger says so instead of hiding it.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::eval::EvalVerdict;
use crate::lessons::{check_observations, critic_verdict, eval_outcome_from_trace, CriticOutcome};
use crate::trace::Trace;

/// Strong outcomes (successes + failures) a (model, class) needs
/// before its track record may affect a ranking at all.
pub const MIN_STRONG_OUTCOMES: u32 = 3;
/// Reliability is judged over a model's most recent runs (any
/// class): this many provider-error switches inside the window
/// marks the model unreliable for routing.
pub const RELIABILITY_WINDOW: usize = 10;
pub const UNRELIABLE_SWITCHES: usize = 2;
/// The task-class label for runs no router decision chose
/// (manual mode, `/model` pins, team spawn pins): the model was
/// human-chosen, but the run is still evidence about the model.
pub const UNROUTED_CLASS: &str = "unrouted";

/// One finished run's outcome, as recorded in `outcomes.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutcomeRecord {
    /// Run start (unix seconds, from the trace).
    pub ts: f64,
    pub provider: String,
    pub model: String,
    /// The router decision's task class, or `"unrouted"` when the
    /// model was manually chosen / pinned.
    pub task_class: String,
    /// The run reached a completed stop.
    pub completed: bool,
    /// Check counts when any check ran in the trace (verify/check
    /// spans or a loop check); `None` when no check ran.
    pub checks_passed: Option<u32>,
    pub checks_failed: Option<u32>,
    /// `"pass"` / `"block"` when a critic verdict is in the trace.
    pub critic: Option<String>,
    /// The eval verdict when the run was graded.
    pub eval_passed: Option<bool>,
    /// The run had to switch AWAY from this model because of
    /// provider errors.
    pub provider_error_switch: bool,
    /// The trace's final status, in words ("completed", "failed",
    /// "incomplete", ...). A run paused on a human action reads
    /// `"waiting_human"` here — its own status, never a failure.
    pub stop_reason: String,
    /// For a `waiting_human` run: the blocked command and the
    /// human action that unblocks it, from the trace's
    /// `human_wait` meta. `None` for every other run (and absent
    /// from the JSON, so old ledgers and new ones mix cleanly).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_action: Option<String>,
}

impl OutcomeRecord {
    /// Any negative evaluative signal: a failed check, an eval
    /// failure, or a critic BLOCK.
    pub fn has_negative_signal(&self) -> bool {
        self.checks_failed.map(|f| f > 0).unwrap_or(false)
            || self.eval_passed == Some(false)
            || self.critic.as_deref() == Some("block")
    }

    /// Any positive evaluative signal: checks ran and all passed,
    /// an eval pass, or a critic pass.
    pub fn has_positive_signal(&self) -> bool {
        let checks_all_passed =
            self.checks_failed == Some(0) && self.checks_passed.map(|p| p > 0).unwrap_or(false);
        checks_all_passed || self.eval_passed == Some(true) || self.critic.as_deref() == Some("pass")
    }

    /// Completed, at least one positive signal, no negative one.
    pub fn is_strong_success(&self) -> bool {
        self.completed && self.has_positive_signal() && !self.has_negative_signal()
    }

    /// Any negative evaluative signal, whatever else happened.
    pub fn is_strong_failure(&self) -> bool {
        self.has_negative_signal()
    }

    /// Strong outcomes this record contributes (0 or 1).
    pub fn strong_outcomes(&self) -> u32 {
        (self.is_strong_success() || self.is_strong_failure()) as u32
    }

    /// No evaluative signal either way: completion/provider facts
    /// only. Weak evidence — counted in run totals, never in a
    /// success rate.
    pub fn is_weak(&self) -> bool {
        !self.has_positive_signal() && !self.has_negative_signal()
    }
}

// ---------------------------------------------------------------------------
// Extraction (trace facts only)
// ---------------------------------------------------------------------------

/// The outcome records one finished trace yields: exactly one,
/// for the model the run started on — or none when the trace
/// names no provider (verify bookkeeping traces, synthetic
/// traces: no model ran, so there is nothing to learn about one).
pub fn records_from_trace(trace: &Trace, eval: Option<&EvalVerdict>) -> Vec<OutcomeRecord> {
    let Some(provider) = trace.meta.get("provider").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    if provider.is_empty() || trace.model.is_empty() {
        return Vec::new();
    }
    let provider = provider.to_string();
    let model = trace.model.clone();

    // Task class: the FIRST recorded decision is the run's own
    // start decision. A router decision contributes its class; a
    // manual decision (or no decision at all) is "unrouted".
    let mut task_class = UNROUTED_CLASS.to_string();
    if let Some(first) = trace
        .meta
        .get("model_decisions")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
    {
        let source = first.get("source").and_then(|v| v.as_str()).unwrap_or("");
        if source == "router" {
            if let Some(class) = first.get("task_class").and_then(|v| v.as_str()) {
                task_class = class.to_string();
            }
        }
    }

    // Check counts (the lessons loop's observation rule, shared
    // so "a check" means the same thing in both loops).
    let observations = check_observations(trace);
    let (checks_passed, checks_failed) = if observations.is_empty() {
        (None, None)
    } else {
        (
            Some(observations.iter().filter(|o| o.passed).count() as u32),
            Some(observations.iter().filter(|o| !o.passed).count() as u32),
        )
    };

    let critic = critic_verdict(trace).map(|v| match v {
        CriticOutcome::Pass => "pass".to_string(),
        CriticOutcome::Block(_) => "block".to_string(),
    });

    let eval_passed = match eval {
        Some(v) => Some(v.passed),
        None => eval_outcome_from_trace(trace).map(|(passed, _, _)| passed),
    };

    // A provider-error switch AWAY from the model this run
    // started on (a switch for another reason, e.g. a critic
    // rejection, is not a reliability signal against the model).
    let provider_error_switch = trace
        .meta
        .get("model_switches")
        .and_then(|v| v.as_array())
        .map(|switches| {
            switches.iter().any(|s| {
                s.get("reason").and_then(|v| v.as_str()) == Some("provider_errors")
                    && s.get("from_provider").and_then(|v| v.as_str()) == Some(provider.as_str())
                    && s.get("from_model").and_then(|v| v.as_str()) == Some(model.as_str())
            })
        })
        .unwrap_or(false);

    // A paused run's block (humanwait.rs): the trace meta the
    // agent loop set when it stopped as waiting_human.
    let (blocked_command, human_action) = match trace.meta.get("human_wait") {
        Some(hw) => (
            hw.get("command")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            hw.get("instructions")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        ),
        None => (None, None),
    };

    vec![OutcomeRecord {
        ts: trace.started_at,
        provider,
        model,
        task_class,
        completed: trace.status == "completed",
        checks_passed,
        checks_failed,
        critic,
        eval_passed,
        provider_error_switch,
        stop_reason: trace.status.clone(),
        blocked_command,
        human_action,
    }]
}

// ---------------------------------------------------------------------------
// Ledger IO (append-only JSONL; loading skips corrupt lines)
// ---------------------------------------------------------------------------

/// The ledger path: the oah data dir, next to `lessons.jsonl`.
pub fn default_outcomes_path() -> Result<PathBuf> {
    Ok(crate::lessons::default_lessons_dir()?.join("outcomes.jsonl"))
}

/// Append records to the ledger at `path` (creating the dir and
/// file as needed). Append-only: history is never rewritten.
pub fn append_records_at(path: &Path, records: &[OutcomeRecord]) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating outcomes dir {}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening outcomes ledger {}", path.display()))?;
    for record in records {
        writeln!(file, "{}", serde_json::to_string(record)?)?;
    }
    Ok(())
}

/// Load every record in the ledger at `path`, in file order.
/// A missing file is an empty ledger; a corrupt line is skipped,
/// never fatal — a damaged ledger must not break routing.
pub fn load_records_at(path: &Path) -> Vec<OutcomeRecord> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Extract a finished trace's outcome and append it to the
/// default ledger. Returns how many records were written.
pub fn record_trace(trace: &Trace, eval: Option<&EvalVerdict>) -> Result<usize> {
    let records = records_from_trace(trace, eval);
    if records.is_empty() {
        return Ok(0);
    }
    let path = default_outcomes_path()?;
    let n = records.len();
    append_records_at(&path, &records)?;
    Ok(n)
}

// ---------------------------------------------------------------------------
// Aggregation
// ---------------------------------------------------------------------------

/// Aggregated track record for one (provider, model, task class).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassStats {
    pub provider: String,
    pub model: String,
    pub task_class: String,
    /// All recorded runs, weak evidence included.
    pub runs: u32,
    pub strong_successes: u32,
    pub strong_failures: u32,
    /// Runs (in this class) that switched away from this model
    /// over provider errors.
    pub provider_error_switches: u32,
    /// Most recent run start in this row.
    pub last_seen: f64,
}

impl ClassStats {
    pub fn strong_outcomes(&self) -> u32 {
        self.strong_successes + self.strong_failures
    }

    /// Strong successes / strong outcomes; `None` when there is
    /// no strong evidence at all (a rate over zero outcomes would
    /// be a fabricated number).
    pub fn success_rate(&self) -> Option<f64> {
        let strong = self.strong_outcomes();
        if strong == 0 {
            None
        } else {
            Some(self.strong_successes as f64 / strong as f64)
        }
    }

    /// Enough strong evidence for the router to act on.
    pub fn meets_threshold(&self) -> bool {
        self.strong_outcomes() >= MIN_STRONG_OUTCOMES
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ModelReliability {
    provider: String,
    model: String,
    /// Provider-error switches inside the model's last
    /// [`RELIABILITY_WINDOW`] runs (any class).
    recent_switches: usize,
}

/// The aggregated ledger the router queries. Cheap to build
/// (one pass over the records) and failure-tolerant to load.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OutcomeBook {
    classes: Vec<ClassStats>,
    reliability: Vec<ModelReliability>,
    total_records: usize,
}

impl OutcomeBook {
    /// Aggregate records (in ledger order — recency for the
    /// reliability window is file order, which is append order).
    pub fn aggregate(records: &[OutcomeRecord]) -> OutcomeBook {
        let mut by_class: BTreeMap<(String, String, String), ClassStats> = BTreeMap::new();
        let mut switches_by_model: BTreeMap<(String, String), Vec<bool>> = BTreeMap::new();
        for r in records {
            let key = (r.provider.clone(), r.model.clone(), r.task_class.clone());
            let stats = by_class.entry(key).or_insert_with(|| ClassStats {
                provider: r.provider.clone(),
                model: r.model.clone(),
                task_class: r.task_class.clone(),
                runs: 0,
                strong_successes: 0,
                strong_failures: 0,
                provider_error_switches: 0,
                last_seen: 0.0,
            });
            stats.runs += 1;
            if r.is_strong_success() {
                stats.strong_successes += 1;
            }
            if r.is_strong_failure() {
                stats.strong_failures += 1;
            }
            if r.provider_error_switch {
                stats.provider_error_switches += 1;
            }
            if r.ts > stats.last_seen {
                stats.last_seen = r.ts;
            }
            switches_by_model
                .entry((r.provider.clone(), r.model.clone()))
                .or_default()
                .push(r.provider_error_switch);
        }
        let reliability = switches_by_model
            .into_iter()
            .map(|((provider, model), switches)| {
                let recent: &[bool] = if switches.len() > RELIABILITY_WINDOW {
                    &switches[switches.len() - RELIABILITY_WINDOW..]
                } else {
                    &switches
                };
                ModelReliability {
                    provider,
                    model,
                    recent_switches: recent.iter().filter(|s| **s).count(),
                }
            })
            .collect();
        OutcomeBook {
            classes: by_class.into_values().collect(),
            reliability,
            total_records: records.len(),
        }
    }

    /// Load and aggregate the ledger at `path` (empty book when
    /// the file is missing or unreadable).
    pub fn load_from(path: &Path) -> OutcomeBook {
        OutcomeBook::aggregate(&load_records_at(path))
    }

    /// Load and aggregate the default ledger. Never fails: any
    /// IO problem reads as an empty book, and an empty book means
    /// routing behaves exactly as the static catalogue alone.
    pub fn load_default() -> OutcomeBook {
        match default_outcomes_path() {
            Ok(path) => OutcomeBook::load_from(&path),
            Err(_) => OutcomeBook::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.total_records == 0
    }

    pub fn total_records(&self) -> usize {
        self.total_records
    }

    /// Every (provider, model, class) row, sorted by provider,
    /// model, class (the `oah models` track-record table).
    pub fn class_rows(&self) -> &[ClassStats] {
        &self.classes
    }

    /// Distinct models with at least one recorded run.
    pub fn models_with_records(&self) -> usize {
        let mut models: Vec<(&str, &str)> =
            self.classes.iter().map(|c| (c.provider.as_str(), c.model.as_str())).collect();
        models.sort();
        models.dedup();
        models.len()
    }

    pub fn stats_for(&self, provider: &str, model: &str, task_class: &str) -> Option<&ClassStats> {
        self.classes
            .iter()
            .find(|c| c.provider == provider && c.model == model && c.task_class == task_class)
    }

    /// Provider-error switches in the model's last
    /// [`RELIABILITY_WINDOW`] runs, any class.
    pub fn recent_switches(&self, provider: &str, model: &str) -> usize {
        self.reliability
            .iter()
            .find(|r| r.provider == provider && r.model == model)
            .map(|r| r.recent_switches)
            .unwrap_or(0)
    }

    /// Reliability is per-model, not per-class: enough recent
    /// provider-error switches anywhere marks the model.
    pub fn is_unreliable(&self, provider: &str, model: &str) -> bool {
        self.recent_switches(provider, model) >= UNRELIABLE_SWITCHES
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{Span, TraceBuilder};
    use serde_json::json;

    fn rec(model: &str, class: &str, eval_passed: Option<bool>) -> OutcomeRecord {
        OutcomeRecord {
            ts: 100.0,
            provider: "anthropic".to_string(),
            model: model.to_string(),
            task_class: class.to_string(),
            completed: true,
            checks_passed: None,
            checks_failed: None,
            critic: None,
            eval_passed,
            provider_error_switch: false,
            stop_reason: "completed".to_string(),
            blocked_command: None,
            human_action: None,
        }
    }

    #[test]
    fn strong_classification() {
        // Eval pass, completed: strong success.
        assert!(rec("m", "code", Some(true)).is_strong_success());
        // Eval fail: strong failure even though it completed.
        let f = rec("m", "code", Some(false));
        assert!(f.is_strong_failure() && !f.is_strong_success());
        // No signals: weak.
        let w = rec("m", "code", None);
        assert!(w.is_weak() && w.strong_outcomes() == 0);
        // A positive AND a negative signal is a failure, never a success.
        let mut mixed = rec("m", "code", Some(true));
        mixed.critic = Some("block".to_string());
        assert!(mixed.is_strong_failure() && !mixed.is_strong_success());
        // Checks all passed but the run did not complete: it has
        // a positive signal (so not weak), but completion is part
        // of a strong success — it counts as neither.
        let mut incomplete = rec("m", "code", None);
        incomplete.completed = false;
        incomplete.checks_passed = Some(3);
        incomplete.checks_failed = Some(0);
        assert!(!incomplete.is_strong_success() && !incomplete.is_strong_failure());
        assert!(!incomplete.is_weak() && incomplete.strong_outcomes() == 0);
        // A failed check alone is a strong failure.
        let mut check_fail = rec("m", "code", None);
        check_fail.checks_passed = Some(2);
        check_fail.checks_failed = Some(1);
        assert!(check_fail.is_strong_failure());
    }

    #[test]
    fn aggregation_counts_and_rates() {
        let mut records = vec![
            rec("m1", "code", Some(true)),
            rec("m1", "code", Some(true)),
            rec("m1", "code", Some(false)),
            rec("m1", "code", None), // weak: runs only
            rec("m1", "quick", Some(true)),
            rec("m2", "code", Some(false)),
        ];
        records[3].ts = 500.0; // most recent m1/code run
        let book = OutcomeBook::aggregate(&records);
        assert_eq!(book.total_records(), 6);
        assert_eq!(book.models_with_records(), 2);
        let s = book.stats_for("anthropic", "m1", "code").unwrap();
        assert_eq!(s.runs, 4);
        assert_eq!(s.strong_successes, 2);
        assert_eq!(s.strong_failures, 1);
        assert_eq!(s.strong_outcomes(), 3);
        assert!(s.meets_threshold());
        assert!((s.success_rate().unwrap() - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(s.last_seen, 500.0);
        let q = book.stats_for("anthropic", "m1", "quick").unwrap();
        assert_eq!(q.runs, 1);
        assert!(!q.meets_threshold());
        assert!(book.stats_for("anthropic", "m1", "reasoning").is_none());
        // Rows are sorted provider, model, class.
        let keys: Vec<&str> = book.class_rows().iter().map(|c| c.task_class.as_str()).collect();
        assert_eq!(keys, ["code", "quick", "code"]);
    }

    #[test]
    fn reliability_window_counts_only_recent_runs() {
        // 12 runs for m1: switches on runs 1 and 2 only — outside
        // the last-10 window, so NOT unreliable.
        let mut records: Vec<OutcomeRecord> = (0..12).map(|_| rec("m1", "code", Some(true))).collect();
        records[0].provider_error_switch = true;
        records[1].provider_error_switch = true;
        let book = OutcomeBook::aggregate(&records);
        assert_eq!(book.recent_switches("anthropic", "m1"), 0);
        assert!(!book.is_unreliable("anthropic", "m1"));
        // Two switches inside the window: unreliable.
        let mut records: Vec<OutcomeRecord> = (0..12).map(|_| rec("m1", "code", Some(true))).collect();
        records[5].provider_error_switch = true;
        records[11].provider_error_switch = true;
        let book = OutcomeBook::aggregate(&records);
        assert_eq!(book.recent_switches("anthropic", "m1"), 2);
        assert!(book.is_unreliable("anthropic", "m1"));
        // Reliability spans classes (it is a per-model judgement).
        let mut records = vec![rec("m1", "code", Some(true)), rec("m1", "quick", Some(true))];
        records[0].provider_error_switch = true;
        records[1].provider_error_switch = true;
        let book = OutcomeBook::aggregate(&records);
        assert!(book.is_unreliable("anthropic", "m1"));
        let s = book.stats_for("anthropic", "m1", "code").unwrap();
        assert_eq!(s.provider_error_switches, 1);
    }

    #[test]
    fn corrupt_lines_are_skipped_never_fatal() {
        let dir = std::env::temp_dir().join(format!("oah-outcomes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("outcomes.jsonl");
        let good = serde_json::to_string(&rec("m1", "code", Some(true))).unwrap();
        std::fs::write(
            &path,
            format!("{good}\nnot json at all\n{{\"provider\":1}}\n\n{good}\n"),
        )
        .unwrap();
        let records = load_records_at(&path);
        assert_eq!(records.len(), 2);
        let book = OutcomeBook::load_from(&path);
        assert_eq!(book.total_records(), 2);
        // Missing file: empty, not an error.
        assert!(load_records_at(&dir.join("nope.jsonl")).is_empty());
        assert!(OutcomeBook::load_from(&dir.join("nope.jsonl")).is_empty());
        // Append round-trips.
        append_records_at(&path, &[rec("m2", "quick", Some(false))]).unwrap();
        assert_eq!(load_records_at(&path).len(), 3);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn check_span(name: &str, error: Option<&str>) -> Span {
        let mut s = Span::new("tool", "bash");
        s.name = format!("verify: {name}");
        s.inputs = json!({"check": name});
        s.error = error.map(|e| e.to_string());
        s
    }

    #[test]
    fn extraction_from_trace_facts() {
        let mut b = TraceBuilder::new("task-1", "claude-sonnet-4-5");
        b.trace.meta["provider"] = json!("anthropic");
        b.trace.meta["model_decisions"] = json!([{
            "task_class": "code",
            "chosen_provider": "anthropic",
            "chosen_model": "claude-sonnet-4-5",
            "reason": "r",
            "source": "router",
            "over_budget": false,
            "candidates": [],
        }]);
        b.trace.meta["model_switches"] = json!([{
            "from_provider": "anthropic",
            "from_model": "claude-sonnet-4-5",
            "to_provider": "anthropic",
            "to_model": "claude-haiku-4-5",
            "reason": "critic_rejected",
        }]);
        b.push(check_span("cargo test", None));
        let mut critic = Span::new("llm", "critic");
        critic.outputs = json!("VERDICT: PASS");
        b.push(critic);
        let trace = b.finish("completed", json!("done"), false);
        let records = records_from_trace(&trace, None);
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert_eq!(r.provider, "anthropic");
        assert_eq!(r.model, "claude-sonnet-4-5");
        assert_eq!(r.task_class, "code");
        assert!(r.completed);
        assert_eq!(r.checks_passed, Some(1));
        assert_eq!(r.checks_failed, Some(0));
        assert_eq!(r.critic.as_deref(), Some("pass"));
        // A critic_rejected switch is NOT a provider-error switch.
        assert!(!r.provider_error_switch);
        assert!(r.is_strong_success());

        // Same trace, but the switch was provider_errors away
        // from the start model: flagged.
        let mut b = TraceBuilder::new("task-2", "claude-sonnet-4-5");
        b.trace.meta["provider"] = json!("anthropic");
        b.trace.meta["model_switches"] = json!([{
            "from_provider": "anthropic",
            "from_model": "claude-sonnet-4-5",
            "to_provider": "openai",
            "to_model": "gpt-5-mini",
            "reason": "provider_errors",
        }]);
        let trace = b.finish("failed", json!("x"), false);
        let r = &records_from_trace(&trace, None)[0];
        assert!(r.provider_error_switch);
        assert!(!r.completed);
        assert_eq!(r.stop_reason, "failed");
        // No decision recorded: unrouted.
        assert_eq!(r.task_class, "unrouted");
        assert!(r.is_weak());
    }

    #[test]
    fn extraction_waiting_human_carries_the_block() {
        // A run paused on a human action: its own stop_reason,
        // not completed, no evaluative signal (weak evidence —
        // a pause is neither a success nor a failure), and the
        // blocked command + human action ride along.
        let mut b = TraceBuilder::new("task-wait", "claude-sonnet-4-5");
        b.trace.meta["provider"] = json!("anthropic");
        b.trace.meta["human_wait"] = json!({
            "tool": "bash",
            "command": "gcloud alloydb instances list",
            "instructions": "gcloud auth login",
            "reason": "phrase: cannot prompt during non-interactive",
            "detail": "Reauthentication failed",
        });
        let trace = b.finish("waiting_human", json!(""), false);
        let r = &records_from_trace(&trace, None)[0];
        assert_eq!(r.stop_reason, "waiting_human");
        assert!(!r.completed);
        assert!(r.is_weak(), "a pause is weak evidence, not a failure");
        assert_eq!(r.blocked_command.as_deref(), Some("gcloud alloydb instances list"));
        assert_eq!(r.human_action.as_deref(), Some("gcloud auth login"));
        // The record round-trips through the ledger JSON, and a
        // pre-feature ledger line (no wait fields) still parses.
        let line = serde_json::to_string(r).unwrap();
        let back: OutcomeRecord = serde_json::from_str(&line).unwrap();
        // Field-wise, not whole-record: ts is an f64 epoch, and
        // its JSON round-trip can land one ulp off the in-memory
        // value — whole-record equality flakes on that.
        assert_eq!(back.stop_reason, r.stop_reason);
        assert_eq!(back.blocked_command, r.blocked_command);
        assert_eq!(back.human_action, r.human_action);
        assert_eq!(back.completed, r.completed);
        assert!((back.ts - r.ts).abs() < 0.001, "ts survives the round-trip");
        let old = r#"{"ts":1.0,"provider":"anthropic","model":"m","task_class":"unrouted","completed":true,"checks_passed":null,"checks_failed":null,"critic":null,"eval_passed":null,"provider_error_switch":false,"stop_reason":"completed"}"#;
        let old_rec: OutcomeRecord = serde_json::from_str(old).unwrap();
        assert!(old_rec.blocked_command.is_none() && old_rec.human_action.is_none());
    }

    #[test]
    fn extraction_manual_decision_is_unrouted_and_eval_param_wins() {
        let mut b = TraceBuilder::new("task-3", "gpt-5-mini");
        b.trace.meta["provider"] = json!("openai");
        b.trace.meta["model_decisions"] = json!([{
            "task_class": "code",
            "chosen_provider": "openai",
            "chosen_model": "gpt-5-mini",
            "reason": "r",
            "source": "manual",
            "over_budget": false,
            "candidates": [],
        }]);
        let trace = b.finish("completed", json!("done"), false);
        let verdict = EvalVerdict {
            resolved: 0,
            total: 2,
            dollars_per_resolved: None,
            passed: false,
            raw_output: String::new(),
            evaluator: "test".to_string(),
        };
        let r = &records_from_trace(&trace, Some(&verdict))[0];
        assert_eq!(r.task_class, "unrouted", "a manual pick is evidence, labelled unrouted");
        assert_eq!(r.eval_passed, Some(false));
        assert!(r.is_strong_failure());
    }

    #[test]
    fn extraction_skips_traces_with_no_model() {
        // A verify bookkeeping trace: model named, no provider.
        let trace = TraceBuilder::new("verify", "oah-verify").finish("completed", json!("x"), false);
        assert!(records_from_trace(&trace, None).is_empty());
    }
}
