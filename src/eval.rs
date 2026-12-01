//! Auto-evals: grade a run's own trace with OpenAgentEval (`oae replay`).
//!
//! Design (design doc §8, `docs/plans/unified-loop-orchestrator.md`):
//! after a run finishes, its OpenAgentEval-format trace is graded by
//! `oae replay` and the verdict is appended to the run outcome as an
//! eval span. A run that fails its eval is reported as failed, not
//! completed. No new eval framework — reuse the one already built
//! (github.com/Sangeeth-Talluri/open-agent-eval).
//!
//! Honesty rules, same as `verify.rs`:
//! - The evaluator is never faked. If no `oae` is found, `run()`
//!   returns a skipped verdict (`passed = false`, `total = 0`) that
//!   says so in plain text — never a grade.
//! - `oae replay` exits 0 even when 0% of runs resolve, so the exit
//!   code is never the verdict: the real stdout is parsed.
//! - The dollars figure comes from `oae`'s own "cost per resolved"
//!   line. When nothing resolved, `oae` prints an em dash there, so
//!   `dollars_per_resolved` is `None` — unknown, never $0.
//!
//! What `oae replay` needs, and how this module supplies it
//! (verified against open-agent-eval 1.1.0, `src/openagenteval/cli.py`):
//! - Invocation: `oae replay --traces <jsonl> --dataset <jsonl>
//!   --evaluators <a,b> --out <dir>`. The `oae` entry point is the
//!   console script `oae = openagenteval.cli:main`; from a repo
//!   checkout the equivalent is
//!   `PYTHONPATH=<repo>/src python3 -m openagenteval`
//!   (note: the module is `openagenteval`, one word — not
//!   `open_agent_eval`).
//! - Real stdout, captured 2026-12-01 by running the repo's replay on
//!   an `oah`-format trace (see the `parse_replay_output` tests):
//!   ```text
//!   resolved: 100% (1/1 runs, 1 tasks)
//!   total cost: $0.01 · cost per resolved: $0.01
//!     tool_called: 1/1 passed, 0 not assessed
//!     contains: 1/1 passed, 0 not assessed
//!   ```
//!   A failing run prints `resolved: 0% (0/1 runs, 1 tasks)` and
//!   `cost per resolved: —`.
//! - A dataset file is mandatory, so `run()` synthesises a one-case
//!   dataset from the trace itself: `{id: <trace.task_id>,
//!   input: <trace.task_id>, expected: {}}`. The default evaluators
//!   (`loop_detection,max_steps,cost_budget`) are trajectory checks
//!   that need no expected output — they grade the run's behaviour
//!   (loops, step count, cost), not a known answer. Callers with a
//!   real dataset (expected outputs, tools, final state) should use
//!   `run_with_dataset` instead: grading against a made-up expected
//!   answer would be a fake grade.
//! - `oae replay` also writes `report.json` into `--out`; its
//!   `summary` is used only as a fallback when stdout cannot be
//!   parsed (e.g. a future `oae` changes its print format).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::trace::{Span, Trace};

/// The verdict when no evaluator could be found. Kept exact: callers
/// and tests match on this string.
pub const EVAL_SKIPPED_MESSAGE: &str = "eval skipped: oae not found — install OpenAgentEval (github.com/Sangeeth-Talluri/open-agent-eval) or set OAH_OAE_PATH";

/// Default evaluators for grading a run's own trace: trajectory checks
/// that need no expected output (see module docs).
pub const DEFAULT_EVALUATORS: &str = "loop_detection,max_steps,cost_budget";

/// Default location of the open-agent-eval checkout on this machine,
/// used as the last-resort locator (step 3).
pub const DEFAULT_OAE_REPO: &str = "/home/hatch/workspace/open-agent-eval";

/// The outcome of grading one trace with OpenAgentEval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalVerdict {
    /// Runs `oae` reported resolved.
    pub resolved: u32,
    /// Runs `oae` scored (`runs` in its output).
    pub total: u32,
    /// `oae`'s "cost per resolved" figure, when it reported one.
    /// `None` when nothing resolved (oae prints an em dash) or when
    /// the eval was skipped — unknown, never $0.
    pub dollars_per_resolved: Option<f64>,
    /// `resolved == total` (all cases resolved), unless the caller
    /// overrode the bar with a threshold (see `EvalRunner`).
    /// A skipped eval is never passed.
    pub passed: bool,
    /// The evaluator's raw output verbatim (or the skip message).
    pub raw_output: String,
    /// Which evaluator graded this, e.g.
    /// `oae replay (loop_detection,max_steps,cost_budget) via PATH oae`.
    pub evaluator: String,
}

impl EvalVerdict {
    /// The honest skipped verdict: no evaluator found, no grade.
    pub fn skipped() -> Self {
        EvalVerdict {
            resolved: 0,
            total: 0,
            dollars_per_resolved: None,
            passed: false,
            raw_output: EVAL_SKIPPED_MESSAGE.to_string(),
            evaluator: "open-agent-eval (not found)".to_string(),
        }
    }
}

/// `[eval]` section of `oah.toml`.
///
/// ```toml
/// [eval]
/// auto_eval = true
/// oae_path = "/path/to/oae-or-open-agent-eval-checkout"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EvalConfig {
    /// Grade every run's trace automatically (default false).
    #[serde(default)]
    pub auto_eval: bool,
    /// Path to an `oae` binary, or to an open-agent-eval checkout.
    /// Same meaning as the `OAH_OAE_PATH` env var; the config value
    /// wins when both are set.
    #[serde(default)]
    pub oae_path: Option<String>,
}

/// Parse the `[eval]` section out of an already-parsed `oah.toml`
/// value. Follows the `checks_from_toml` pattern in `verify.rs`;
/// unknown fields are ignored and missing fields take their defaults.
pub fn eval_config_from_toml(value: &toml::Value) -> EvalConfig {
    match value.get("eval") {
        Some(section) => section
            .clone()
            .try_into()
            .unwrap_or_default(),
        None => EvalConfig::default(),
    }
}

/// Best-effort load of the `[eval]` section from the same `oah.toml`
/// `config::load` reads (see `config::candidate_paths`). Returns
/// defaults when no config file exists; a file that exists but fails
/// to parse is ignored here because `config::load` surfaces that
/// error to the caller.
pub fn load_eval_config() -> EvalConfig {
    for path in crate::config::candidate_paths() {
        if path.exists() {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(value) = text.parse::<toml::Value>() {
                    return eval_config_from_toml(&value);
                }
            }
            return EvalConfig::default();
        }
    }
    EvalConfig::default()
}

/// How `oae replay` will be invoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvaluatorLocation {
    /// An `oae` binary to run directly.
    Binary(PathBuf),
    /// An open-agent-eval checkout: run
    /// `PYTHONPATH=<repo>/src python3 -m openagenteval`.
    PythonModule { repo: PathBuf },
    /// Nothing found — `run()` returns the skipped verdict.
    NotFound,
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Resolve one explicit path (config `oae_path` or `OAH_OAE_PATH`)
/// to a location: an executable file is an `oae` binary; a directory
/// containing `src/openagenteval/__main__.py` is a repo checkout; a
/// directory containing an executable `oae` is a binary install dir.
pub fn resolve_oae_path(path: &Path) -> Option<EvaluatorLocation> {
    if path.is_file() {
        if is_executable(path) {
            return Some(EvaluatorLocation::Binary(path.to_path_buf()));
        }
        return None;
    }
    if path.is_dir() {
        if path.join("src/openagenteval/__main__.py").is_file() {
            return Some(EvaluatorLocation::PythonModule {
                repo: path.to_path_buf(),
            });
        }
        let bin = path.join("oae");
        if is_executable(&bin) {
            return Some(EvaluatorLocation::Binary(bin));
        }
    }
    None
}

fn find_on_path(path_var: &str) -> Option<EvaluatorLocation> {
    for dir in path_var.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join("oae");
        if is_executable(&candidate) {
            return Some(EvaluatorLocation::Binary(candidate));
        }
    }
    None
}

/// Locate the evaluator, in this order:
/// 1. an `oae` binary on PATH,
/// 2. an explicit path (config `oae_path`, else `OAH_OAE_PATH`),
/// 3. `python3 -m openagenteval` with the default repo checkout on
///    PYTHONPATH, when that checkout exists.
///
/// The `_in` form takes every input as a parameter so tests can drive
/// it without touching process environment; `locate_evaluator` is the
/// thin wrapper that reads the real environment.
pub fn locate_evaluator_in(
    explicit_path: Option<&str>,
    path_var: &str,
    env_oae_path: Option<&str>,
    default_repo: Option<&Path>,
) -> EvaluatorLocation {
    if let Some(loc) = find_on_path(path_var) {
        return loc;
    }
    let explicit = explicit_path.or(env_oae_path);
    if let Some(p) = explicit {
        if let Some(loc) = resolve_oae_path(Path::new(p)) {
            return loc;
        }
    }
    if let Some(repo) = default_repo {
        if let Some(loc) = resolve_oae_path(repo) {
            return loc;
        }
    }
    EvaluatorLocation::NotFound
}

pub fn locate_evaluator(oae_path: Option<&str>) -> EvaluatorLocation {
    let path_var = std::env::var("PATH").unwrap_or_default();
    let env_oae_path = std::env::var("OAH_OAE_PATH").ok();
    locate_evaluator_in(
        oae_path,
        &path_var,
        env_oae_path.as_deref(),
        Some(Path::new(DEFAULT_OAE_REPO)),
    )
}

/// Parsed numbers from one `oae replay` stdout.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedReplay {
    pub resolved: u32,
    pub total: u32,
    pub dollars_per_resolved: Option<f64>,
}

fn parse_count_pair(text: &str) -> Option<(u32, u32)> {
    // "(1/1 runs" / "(0/1 runs" — the part between '(' and " runs".
    let start = text.find('(')? + 1;
    let rest = &text[start..];
    let end = rest.find(" runs")?;
    let pair = &rest[..end];
    let (a, b) = pair.split_once('/')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// Parse `oae replay` stdout. Real format (open-agent-eval 1.1.0,
/// `cli._print_summary`):
/// ```text
/// resolved: 100% (1/1 runs, 1 tasks)
/// total cost: $0.01 · cost per resolved: $0.01
/// ```
/// When nothing resolved, the dollars figure is an em dash (`—`),
/// which parses to `None`. Returns `None` when the resolved line is
/// absent — the caller must then treat the eval as failed, not passed.
pub fn parse_replay_output(output: &str) -> Option<ParsedReplay> {
    let mut resolved_total: Option<(u32, u32)> = None;
    let mut dollars: Option<Option<f64>> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("resolved:") {
            resolved_total = parse_count_pair(trimmed);
        }
        if let Some(idx) = trimmed.find("cost per resolved:") {
            let rest = trimmed[idx + "cost per resolved:".len()..].trim();
            if let Some(stripped) = rest.strip_prefix('$') {
                let num: String = stripped
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.')
                    .collect();
                dollars = Some(num.parse::<f64>().ok());
            } else {
                // "—" (em dash) or anything else: no dollars figure.
                dollars = Some(None);
            }
        }
    }
    let (resolved, total) = resolved_total?;
    Some(ParsedReplay {
        resolved,
        total,
        dollars_per_resolved: dollars.flatten(),
    })
}

/// Fallback parse of the `report.json` `oae replay` writes into
/// `--out`, used only when stdout cannot be parsed.
fn parse_report_json(path: &Path) -> Option<ParsedReplay> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let s = value.get("summary")?;
    let resolved = s.get("resolved_runs")?.as_u64()? as u32;
    let total = s.get("runs")?.as_u64()? as u32;
    Some(ParsedReplay {
        resolved,
        total,
        dollars_per_resolved: s.get("cost_per_resolved_usd")?.as_f64(),
    })
}

/// Grades traces with OpenAgentEval.
#[derive(Debug, Clone)]
pub struct EvalRunner {
    pub location: EvaluatorLocation,
    /// Comma-separated evaluator names passed to `oae replay
    /// --evaluators` (default [`DEFAULT_EVALUATORS`]).
    pub evaluators: String,
    /// Minimum resolved fraction for `passed` (default 1.0: every
    /// case must resolve). A caller may lower it, e.g. 0.8 for a
    /// gate; `passed` is never true when `total == 0`.
    pub min_resolved: f64,
}

impl Default for EvalRunner {
    fn default() -> Self {
        EvalRunner {
            location: locate_evaluator(None),
            evaluators: DEFAULT_EVALUATORS.to_string(),
            min_resolved: 1.0,
        }
    }
}

impl EvalRunner {
    pub fn new(location: EvaluatorLocation) -> Self {
        EvalRunner {
            location,
            evaluators: DEFAULT_EVALUATORS.to_string(),
            min_resolved: 1.0,
        }
    }

    /// Locate the evaluator from the environment / default checkout,
    /// honouring `config.oae_path` (step 2) when set.
    pub fn from_config(config: &EvalConfig) -> Self {
        let mut runner = EvalRunner::default();
        if config.oae_path.is_some() {
            runner.location = locate_evaluator(config.oae_path.as_deref());
        }
        runner
    }

    pub fn with_evaluators(mut self, evaluators: &str) -> Self {
        self.evaluators = evaluators.to_string();
        self
    }

    pub fn with_min_resolved(mut self, min_resolved: f64) -> Self {
        self.min_resolved = min_resolved.clamp(0.0, 1.0);
        self
    }

    fn describe(&self) -> String {
        match &self.location {
            EvaluatorLocation::Binary(p) => format!("oae replay ({}) via {}", self.evaluators, p.display()),
            EvaluatorLocation::PythonModule { repo } => format!(
                "oae replay ({}) via python3 -m openagenteval ({})",
                self.evaluators,
                repo.display()
            ),
            EvaluatorLocation::NotFound => "open-agent-eval (not found)".to_string(),
        }
    }

    fn verdict_from_parsed(&self, parsed: ParsedReplay, raw_output: String) -> EvalVerdict {
        let passed = parsed.total > 0
            && (parsed.resolved as f64 / parsed.total as f64) >= self.min_resolved;
        EvalVerdict {
            resolved: parsed.resolved,
            total: parsed.total,
            dollars_per_resolved: parsed.dollars_per_resolved,
            passed,
            raw_output,
            evaluator: self.describe(),
        }
    }

    /// Honest-cost rule, applied at the verdict layer: when the trace
    /// itself says its cost is unknown (`meta.cost_unknown`), no
    /// per-resolved dollar figure is reported, even if `oae` printed
    /// one — `oae` prices models from its own table and reports $0
    /// for models it does not know, which would present an unknown
    /// cost as free. Unknown stays unknown.
    fn apply_cost_unknown(&self, mut verdict: EvalVerdict, trace: &Trace) -> EvalVerdict {
        let cost_unknown = trace
            .meta
            .get("cost_unknown")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if cost_unknown {
            verdict.dollars_per_resolved = None;
        }
        verdict
    }

    /// Grade one trace against its own synthesised one-case dataset
    /// (see module docs): trajectory evaluators only, no expected
    /// answer. For a real dataset, use [`EvalRunner::run_with_dataset`].
    pub fn run(&self, trace: &Trace) -> EvalVerdict {
        let dataset = serde_json::json!({
            "id": trace.task_id,
            "input": trace.task_id,
            "expected": {},
            "meta": {},
        });
        let dataset_jsonl = format!("{}\n", dataset);
        self.run_with_dataset(trace, &dataset_jsonl, &self.evaluators.clone())
    }

    /// Grade one trace against a caller-supplied dataset (JSONL, one
    /// case per line) with the given comma-separated evaluators.
    /// The trace's `task_id` must match a dataset case `id` — `oae
    /// replay` silently skips traces with no matching case, so a
    /// mismatch surfaces here as an unparseable/empty result, never
    /// as a pass.
    pub fn run_with_dataset(
        &self,
        trace: &Trace,
        dataset_jsonl: &str,
        evaluators: &str,
    ) -> EvalVerdict {
        if matches!(self.location, EvaluatorLocation::NotFound) {
            return EvalVerdict::skipped();
        }
        let workdir = std::env::temp_dir()
            .join(format!("oah-eval-{}", uuid::Uuid::new_v4()));
        let run_inner = || -> Result<(String, PathBuf)> {
            std::fs::create_dir_all(&workdir)?;
            let traces_path = workdir.join("traces.jsonl");
            let dataset_path = workdir.join("dataset.jsonl");
            let out_dir = workdir.join("oae-out");
            std::fs::write(&traces_path, format!("{}\n", trace.to_json()))?;
            std::fs::write(&dataset_path, dataset_jsonl)?;
            let mut cmd = match &self.location {
                EvaluatorLocation::Binary(p) => {
                    let mut c = std::process::Command::new(p);
                    c.arg("replay");
                    c
                }
                EvaluatorLocation::PythonModule { repo } => {
                    let mut c = std::process::Command::new("python3");
                    c.arg("-m").arg("openagenteval").arg("replay");
                    let src = repo.join("src");
                    let pythonpath = match std::env::var("PYTHONPATH") {
                        Ok(existing) if !existing.is_empty() => {
                            format!("{}:{}", src.display(), existing)
                        }
                        _ => src.display().to_string(),
                    };
                    c.env("PYTHONPATH", pythonpath);
                    c
                }
                EvaluatorLocation::NotFound => unreachable!(),
            };
            cmd.arg("--traces")
                .arg(&traces_path)
                .arg("--dataset")
                .arg(&dataset_path)
                .arg("--evaluators")
                .arg(evaluators)
                .arg("--out")
                .arg(&out_dir);
            let output = cmd.output()?;
            let mut raw = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.trim().is_empty() {
                raw.push_str("\n[stderr]\n");
                raw.push_str(&stderr);
            }
            Ok((raw, out_dir))
        };
        let verdict = match run_inner() {
            Ok((raw, out_dir)) => {
                if let Some(parsed) = parse_replay_output(&raw) {
                    self.verdict_from_parsed(parsed, raw)
                } else if let Some(parsed) = parse_report_json(&out_dir.join("report.json")) {
                    self.verdict_from_parsed(parsed, raw)
                } else {
                    EvalVerdict {
                        resolved: 0,
                        total: 0,
                        dollars_per_resolved: None,
                        passed: false,
                        raw_output: format!(
                            "eval failed: could not parse oae replay output:\n{raw}"
                        ),
                        evaluator: self.describe(),
                    }
                }
            }
            Err(e) => EvalVerdict {
                resolved: 0,
                total: 0,
                dollars_per_resolved: None,
                passed: false,
                raw_output: format!("eval failed to run oae: {e}"),
                evaluator: self.describe(),
            },
        };
        std::fs::remove_dir_all(&workdir).ok();
        self.apply_cost_unknown(verdict, trace)
    }
}

/// Build the trace span that makes an eval visible in the trace
/// (design doc §7): kind `"other"`, name `"eval"`, the verdict in
/// `outputs` and in `meta`. A failed eval sets `error`, so the span
/// reads as a failure in the trace — it never rewrites the run's own
/// spans.
pub fn eval_span(verdict: &EvalVerdict) -> Span {
    let mut span = Span::new("other", "eval");
    span.outputs = serde_json::to_value(verdict).unwrap_or(serde_json::Value::Null);
    span.meta = serde_json::json!({
        "evaluator": verdict.evaluator,
        "resolved": verdict.resolved,
        "total": verdict.total,
        "dollars_per_resolved": verdict.dollars_per_resolved,
        "passed": verdict.passed,
    });
    if !verdict.passed {
        span.error = Some(if verdict.total == 0 {
            verdict.raw_output.clone()
        } else {
            format!(
                "eval failed: {}/{} runs resolved",
                verdict.resolved, verdict.total
            )
        });
    }
    span
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::TraceBuilder;
    use serde_json::json;

    /// Real `oae replay` stdout, captured 2026-12-01 by running the
    /// open-agent-eval repo's replay on an oah-format trace
    /// (1/1 resolved, $0.01 cost per resolved).
    const REAL_PASS_OUTPUT: &str = "resolved: 100% (1/1 runs, 1 tasks)\n\
        total cost: $0.01 · cost per resolved: $0.01\n\
        \u{20} tool_called: 1/1 passed, 0 not assessed\n\
        \u{20} contains: 1/1 passed, 0 not assessed\n";

    /// Real `oae replay` stdout for the same trace against a dataset
    /// it fails (0/1 resolved; cost per resolved is an em dash).
    const REAL_FAIL_OUTPUT: &str = "resolved: 0% (0/1 runs, 1 tasks)\n\
        total cost: $0.01 · cost per resolved: —\n\
        \u{20} tool_called: 0/1 passed, 0 not assessed\n\
        \u{20} contains: 1/1 passed, 0 not assessed\n";

    /// README example (open-agent-eval Quickstart).
    const README_OUTPUT: &str = "resolved: 50% (2/4 runs, 4 tasks)\n\
        total cost: $0.05 · cost per resolved: $0.03\n\
        \u{20} tool_called: 3/4 passed ... loop_detection: 3/4 passed ...\n";

    fn sample_trace() -> Trace {
        let mut b = TraceBuilder::new("refund-1042", "fake-1");
        b.push(Span::new("tool", "issue_refund"));
        b.finish("completed", json!("Refund issued for order 1042"), false)
    }

    #[test]
    fn parses_real_pass_output() {
        let p = parse_replay_output(REAL_PASS_OUTPUT).expect("parse");
        assert_eq!(
            p,
            ParsedReplay {
                resolved: 1,
                total: 1,
                dollars_per_resolved: Some(0.01)
            }
        );
    }

    #[test]
    fn parses_real_fail_output_with_em_dash_dollars() {
        let p = parse_replay_output(REAL_FAIL_OUTPUT).expect("parse");
        assert_eq!(
            p,
            ParsedReplay {
                resolved: 0,
                total: 1,
                dollars_per_resolved: None
            }
        );
    }

    #[test]
    fn parses_readme_example() {
        let p = parse_replay_output(README_OUTPUT).expect("parse");
        assert_eq!(
            p,
            ParsedReplay {
                resolved: 2,
                total: 4,
                dollars_per_resolved: Some(0.03)
            }
        );
    }

    #[test]
    fn unparseable_output_is_none() {
        assert_eq!(parse_replay_output("nothing here\n"), None);
        assert_eq!(parse_replay_output(""), None);
        // A resolved line without the counts is not a grade.
        assert_eq!(parse_replay_output("resolved: 100%\n"), None);
    }

    #[test]
    fn skipped_verdict_is_honest() {
        let runner = EvalRunner::new(EvaluatorLocation::NotFound);
        let verdict = runner.run(&sample_trace());
        assert!(!verdict.passed);
        assert_eq!(verdict.resolved, 0);
        assert_eq!(verdict.total, 0);
        assert_eq!(verdict.dollars_per_resolved, None);
        assert_eq!(verdict.raw_output, EVAL_SKIPPED_MESSAGE);
    }

    #[test]
    fn threshold_overrides_all_resolved() {
        let runner = EvalRunner::new(EvaluatorLocation::NotFound).with_min_resolved(0.5);
        // Threshold never rescues a skipped eval.
        assert!(!runner.run(&sample_trace()).passed);
        // But it lowers the bar on a real parsed verdict.
        let parsed = ParsedReplay {
            resolved: 2,
            total: 4,
            dollars_per_resolved: Some(0.03),
        };
        let v = runner.verdict_from_parsed(parsed, README_OUTPUT.to_string());
        assert!(v.passed);
        assert_eq!(v.resolved, 2);
        assert_eq!(v.total, 4);
        let strict = EvalRunner::new(EvaluatorLocation::NotFound);
        let v2 = strict.verdict_from_parsed(
            ParsedReplay {
                resolved: 2,
                total: 4,
                dollars_per_resolved: Some(0.03),
            },
            README_OUTPUT.to_string(),
        );
        assert!(!v2.passed, "default bar is all cases resolved");
    }

    #[test]
    fn unknown_trace_cost_clears_dollars_per_resolved() {
        // oae prices unknown models at $0; the harness must not
        // present that as a real per-resolved figure.
        let runner = EvalRunner::new(EvaluatorLocation::NotFound);
        let verdict = EvalVerdict {
            resolved: 1,
            total: 1,
            dollars_per_resolved: Some(0.01),
            passed: true,
            raw_output: REAL_PASS_OUTPUT.to_string(),
            evaluator: "test".to_string(),
        };
        let mut b = TraceBuilder::new("t-unknown", "fake-1");
        b.push(Span::new("tool", "bash"));
        let unknown = b.finish("completed", json!("done"), true);
        let cleared = runner.apply_cost_unknown(verdict.clone(), &unknown);
        assert_eq!(cleared.dollars_per_resolved, None);
        assert!(cleared.passed, "only the dollar figure is cleared, not the grade");
        let known = sample_trace();
        let kept = runner.apply_cost_unknown(verdict, &known);
        assert_eq!(kept.dollars_per_resolved, Some(0.01));
    }

    #[test]
    fn eval_span_shape() {
        let verdict = EvalVerdict {
            resolved: 1,
            total: 1,
            dollars_per_resolved: Some(0.01),
            passed: true,
            raw_output: REAL_PASS_OUTPUT.to_string(),
            evaluator: "oae replay (loop_detection) via PATH oae".to_string(),
        };
        let span = eval_span(&verdict);
        assert_eq!(span.kind, "other");
        assert_eq!(span.name, "eval");
        assert_eq!(span.outputs["resolved"], json!(1));
        assert_eq!(span.outputs["total"], json!(1));
        assert_eq!(span.outputs["passed"], json!(true));
        assert_eq!(span.meta["passed"], json!(true));
        assert!(span.error.is_none(), "a passing eval sets no error");
    }

    #[test]
    fn eval_span_marks_failure() {
        let verdict = EvalVerdict {
            resolved: 0,
            total: 1,
            dollars_per_resolved: None,
            passed: false,
            raw_output: REAL_FAIL_OUTPUT.to_string(),
            evaluator: "oae replay via test".to_string(),
        };
        let span = eval_span(&verdict);
        assert_eq!(span.kind, "other");
        assert_eq!(span.name, "eval");
        assert!(span.error.as_ref().unwrap().contains("0/1"));
        assert_eq!(span.meta["passed"], json!(false));
    }

    #[test]
    fn eval_config_parses_from_toml() {
        let value: toml::Value = r#"
[eval]
auto_eval = true
oae_path = "/opt/oae"
"#
        .parse()
        .unwrap();
        let cfg = eval_config_from_toml(&value);
        assert!(cfg.auto_eval);
        assert_eq!(cfg.oae_path.as_deref(), Some("/opt/oae"));
        let empty: toml::Value = "provider = \"fake\"".parse().unwrap();
        let cfg = eval_config_from_toml(&empty);
        assert!(!cfg.auto_eval);
        assert_eq!(cfg.oae_path, None);
    }

    #[test]
    fn resolve_oae_path_kinds() {
        let dir = std::env::temp_dir().join(format!("oah-eval-loc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src/openagenteval")).unwrap();
        std::fs::write(dir.join("src/openagenteval/__main__.py"), "").unwrap();
        assert_eq!(
            resolve_oae_path(&dir),
            Some(EvaluatorLocation::PythonModule { repo: dir.clone() })
        );
        let bin = dir.join("my-oae");
        std::fs::write(&bin, "#!/bin/sh\necho hi\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            resolve_oae_path(&bin),
            Some(EvaluatorLocation::Binary(bin.clone()))
        );
        assert_eq!(resolve_oae_path(&dir.join("missing")), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn locate_prefers_path_then_explicit_then_repo() {
        let dir = std::env::temp_dir().join(format!("oah-eval-loc2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let bin = dir.join("bin/oae");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_var = dir.join("bin").display().to_string();
        assert_eq!(
            locate_evaluator_in(None, &path_var, None, None),
            EvaluatorLocation::Binary(bin.clone())
        );
        assert_eq!(
            locate_evaluator_in(None, "", None, None),
            EvaluatorLocation::NotFound
        );
        assert_eq!(
            locate_evaluator_in(Some(dir.join("bin").as_os_str().to_str().unwrap()), "", None, None),
            EvaluatorLocation::Binary(bin.clone())
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
