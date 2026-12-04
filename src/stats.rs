//! `oah stats`: rollups over the data the harness already
//! records — no new instrumentation.
//!
//! Two existing sources, kept separate because they measure
//! different things:
//!
//! - the **outcomes ledger** (`outcomes.jsonl`) is the run
//!   ledger: one record per finished run that used a model,
//!   with its task class and evaluative signals. Run counts and
//!   strong-success rates come from here, and only from here,
//!   so a run is never double-counted.
//! - the **trace files** (`traces/trace-*.json`) carry the
//!   token and cost facts. Token/cost columns aggregate traces
//!   in the window, matched to models by (provider, model).
//!   A trace whose price was unknown contributes its tokens
//!   and an *unknown-cost run* count — never $0 (the harness's
//!   honest-cost rule).
//!
//! A model seen in only one source still gets a row; the
//! missing side reads as 0 / "—", not as invented data.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::outcomes::OutcomeRecord;

/// Token/cost facts from one trace file.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceFact {
    pub started_at: f64,
    pub provider: String,
    pub model: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// `None` when the trace's price was unknown.
    pub cost_usd: Option<f64>,
}

fn span_totals(v: &serde_json::Value, tin: &mut u64, tout: &mut u64, cost: &mut f64) {
    *tin += v.get("tokens_in").and_then(|x| x.as_u64()).unwrap_or(0);
    *tout += v.get("tokens_out").and_then(|x| x.as_u64()).unwrap_or(0);
    *cost += v.get("cost_usd").and_then(|x| x.as_f64()).unwrap_or(0.0);
    if let Some(children) = v.get("children").and_then(|c| c.as_array()) {
        for c in children {
            span_totals(c, tin, tout, cost);
        }
    }
}

/// Extract the facts from one parsed trace JSON. `None` when
/// the value is not a trace (no numeric `started_at`).
pub fn trace_fact(v: &serde_json::Value) -> Option<TraceFact> {
    let started_at = v.get("started_at").and_then(|x| x.as_f64())?;
    let (mut tin, mut tout, mut cost) = (0u64, 0u64, 0f64);
    if let Some(spans) = v.get("spans").and_then(|s| s.as_array()) {
        for s in spans {
            span_totals(s, &mut tin, &mut tout, &mut cost);
        }
    }
    let unknown = v
        .get("meta")
        .and_then(|m| m.get("cost_unknown"))
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    Some(TraceFact {
        started_at,
        provider: v
            .get("meta")
            .and_then(|m| m.get("provider"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        model: v
            .get("model")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        tokens_in: tin,
        tokens_out: tout,
        cost_usd: if unknown { None } else { Some(cost) },
    })
}

/// Load every trace fact in a traces dir. Unreadable or
/// non-trace files are skipped (a traces dir is user data; one
/// bad file must not break the rollup).
pub fn load_trace_facts(dir: &Path) -> Vec<TraceFact> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().map(|x| x != "json").unwrap_or(true) {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(f) = trace_fact(&v) {
                    out.push(f);
                }
            }
        }
    }
    out
}

/// The default traces dir: `<data dir>/oah/traces`.
pub fn default_traces_dir() -> anyhow::Result<PathBuf> {
    let dir = crate::paths::data_dir()
        .ok_or_else(|| anyhow::anyhow!("no data directory"))?
        .join("oah")
        .join("traces");
    Ok(dir)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelRow {
    pub provider: String,
    pub model: String,
    /// Finished runs (outcomes ledger).
    pub runs: u32,
    /// Runs with a strong evaluative outcome (success or failure).
    pub strong: u32,
    pub successes: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub known_cost: f64,
    /// Traces whose cost was unknown (kept apart from the sum).
    pub unknown_cost_runs: u32,
}

impl ModelRow {
    /// Strong-success rate in [0, 1]; `None` with no strong
    /// outcomes (a rate over zero evidence is not a rate).
    pub fn success_rate(&self) -> Option<f64> {
        if self.strong == 0 {
            None
        } else {
            Some(self.successes as f64 / self.strong as f64)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClassRow {
    pub class: String,
    pub runs: u32,
    pub strong: u32,
    pub successes: u32,
}

impl ClassRow {
    pub fn success_rate(&self) -> Option<f64> {
        if self.strong == 0 {
            None
        } else {
            Some(self.successes as f64 / self.strong as f64)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatsReport {
    pub days: u32,
    /// Total finished runs in the window (outcomes ledger).
    pub total_runs: u32,
    pub total_tokens_in: u64,
    pub total_tokens_out: u64,
    pub total_known_cost: f64,
    pub total_unknown_cost_runs: u32,
    pub models: Vec<ModelRow>,
    pub classes: Vec<ClassRow>,
}

impl StatsReport {
    pub fn is_empty(&self) -> bool {
        self.total_runs == 0 && self.models.is_empty()
    }
}

/// Aggregate the window [now - days, now] from both sources.
pub fn aggregate(
    outcomes: &[OutcomeRecord],
    traces: &[TraceFact],
    days: u32,
    now: f64,
) -> StatsReport {
    let since = now - (days as f64) * 86_400.0;
    let mut models: BTreeMap<(String, String), ModelRow> = BTreeMap::new();
    let mut classes: BTreeMap<String, ClassRow> = BTreeMap::new();
    let mut report = StatsReport {
        days,
        ..Default::default()
    };

    for r in outcomes.iter().filter(|r| r.ts >= since) {
        report.total_runs += 1;
        let row = models
            .entry((r.provider.clone(), r.model.clone()))
            .or_insert_with(|| ModelRow {
                provider: r.provider.clone(),
                model: r.model.clone(),
                ..Default::default()
            });
        row.runs += 1;
        if r.is_strong_success() {
            row.strong += 1;
            row.successes += 1;
        } else if r.is_strong_failure() {
            row.strong += 1;
        }
        let crow = classes.entry(r.task_class.clone()).or_insert_with(|| ClassRow {
            class: r.task_class.clone(),
            ..Default::default()
        });
        crow.runs += 1;
        if r.is_strong_success() {
            crow.strong += 1;
            crow.successes += 1;
        } else if r.is_strong_failure() {
            crow.strong += 1;
        }
    }

    for t in traces.iter().filter(|t| t.started_at >= since) {
        report.total_tokens_in += t.tokens_in;
        report.total_tokens_out += t.tokens_out;
        match t.cost_usd {
            Some(c) => report.total_known_cost += c,
            None => report.total_unknown_cost_runs += 1,
        }
        if t.model.is_empty() {
            continue;
        }
        let row = models
            .entry((t.provider.clone(), t.model.clone()))
            .or_insert_with(|| ModelRow {
                provider: t.provider.clone(),
                model: t.model.clone(),
                ..Default::default()
            });
        row.tokens_in += t.tokens_in;
        row.tokens_out += t.tokens_out;
        match t.cost_usd {
            Some(c) => row.known_cost += c,
            None => row.unknown_cost_runs += 1,
        }
    }

    report.models = models.into_values().collect();
    report.models.sort_by(|a, b| b.runs.cmp(&a.runs).then(a.model.cmp(&b.model)));
    report.classes = classes.into_values().collect();
    report.classes.sort_by(|a, b| b.runs.cmp(&a.runs).then(a.class.cmp(&b.class)));
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn outcome(provider: &str, model: &str, class: &str, ts: f64, checks: Option<(u32, u32)>) -> OutcomeRecord {
        OutcomeRecord {
            ts,
            provider: provider.to_string(),
            model: model.to_string(),
            task_class: class.to_string(),
            completed: true,
            checks_passed: checks.map(|c| c.0),
            checks_failed: checks.map(|c| c.1),
            critic: None,
            eval_passed: None,
            provider_error_switch: false,
            stop_reason: "completed".to_string(),
            blocked_command: None,
            human_action: None,
        }
    }

    const NOW: f64 = 1_796_400_000.0;

    #[test]
    fn aggregates_models_classes_and_totals() {
        let outcomes = vec![
            outcome("fake", "fake-1", "code", NOW - 100.0, Some((3, 0))), // strong success
            outcome("fake", "fake-1", "code", NOW - 200.0, Some((1, 2))), // strong failure
            outcome("fake", "fake-1", "quick", NOW - 300.0, None),        // weak
            outcome("other", "m2", "code", NOW - 40.0 * 86_400.0, Some((1, 0))), // outside 30d
        ];
        let traces = vec![
            TraceFact {
                started_at: NOW - 50.0,
                provider: "fake".into(),
                model: "fake-1".into(),
                tokens_in: 100,
                tokens_out: 40,
                cost_usd: Some(0.5),
            },
            TraceFact {
                started_at: NOW - 60.0,
                provider: "fake".into(),
                model: "fake-1".into(),
                tokens_in: 10,
                tokens_out: 5,
                cost_usd: None, // unknown price
            },
        ];
        let r = aggregate(&outcomes, &traces, 30, NOW);
        assert_eq!(r.total_runs, 3, "the out-of-window run is excluded");
        assert_eq!(r.models.len(), 1);
        let m = &r.models[0];
        assert_eq!(m.runs, 3);
        assert_eq!(m.strong, 2);
        assert_eq!(m.successes, 1);
        assert_eq!(m.success_rate(), Some(0.5));
        assert_eq!(m.tokens_in, 110);
        assert_eq!(m.tokens_out, 45);
        assert_eq!(m.known_cost, 0.5);
        assert_eq!(m.unknown_cost_runs, 1, "unknown cost is counted apart, never $0");
        assert_eq!(r.total_known_cost, 0.5);
        assert_eq!(r.total_unknown_cost_runs, 1);
        let code = r.classes.iter().find(|c| c.class == "code").unwrap();
        assert_eq!((code.runs, code.strong, code.successes), (2, 2, 1));
        let quick = r.classes.iter().find(|c| c.class == "quick").unwrap();
        assert_eq!(quick.success_rate(), None, "no strong outcomes → no rate");
    }

    #[test]
    fn empty_inputs_make_an_empty_report() {
        let r = aggregate(&[], &[], 30, NOW);
        assert!(r.is_empty());
        assert_eq!(r.total_runs, 0);
    }

    #[test]
    fn trace_fact_reads_spans_and_unknown_cost() {
        let v = json!({
            "started_at": NOW, "model": "fake-1",
            "meta": {"provider": "fake", "cost_unknown": true},
            "spans": [
                {"tokens_in": 5, "tokens_out": 2, "cost_usd": 0.0, "children": [
                    {"tokens_in": 3, "tokens_out": 1, "cost_usd": 0.0, "children": []}
                ]}
            ]
        });
        let f = trace_fact(&v).unwrap();
        assert_eq!(f.tokens_in, 8);
        assert_eq!(f.tokens_out, 3);
        assert_eq!(f.cost_usd, None, "cost_unknown=true → unknown, not $0");
        assert_eq!(f.provider, "fake");
        assert!(trace_fact(&json!({"nope": 1})).is_none());
    }
}
