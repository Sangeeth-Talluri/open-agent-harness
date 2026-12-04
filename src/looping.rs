//! `oah loop`: run-check-act cycles. One cycle is one ordinary
//! agent run of the task; after each cycle the loop runs a check
//! command, and the loop stops as soon as the check passes. A
//! failed check feeds its (tail-capped) output into the next
//! cycle's prompt as a follow-up instruction.
//!
//! This module holds the pieces that do not need an agent: the
//! check runner, the cross-cycle budget tracker, the stop
//! taxonomy, and the summary rendering. The driver itself lives
//! in `main.rs` (`cmd_loop`), where agents are built.
//!
//! Stop conditions (all recorded with their reason in the loop
//! summary): the check passes; `max_cycles` is reached; the
//! loop's total budget is exhausted (one budget across all
//! cycles, enforced per cycle as the remaining budget); the
//! check command cannot be run at all (a spawn error is an
//! honest stop, never a fake pass or fail); a cycle errors; or
//! a cycle was denied a human-only action and the check still
//! fails — the loop stops at the gate and reports the blocked
//! action. It never retries around the human-only gate and never
//! asks the model to evade it.

use std::path::{Path, PathBuf};

use crate::types::Usage;

/// How much of a failed check's output is carried into the next
/// cycle's prompt (and the summary): the tail, budget-capped.
pub const CHECK_TAIL_CHARS: usize = 4_000;

/// The outcome of one check run.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckOutcome {
    pub passed: bool,
    /// The process exit code (`None` when the shell was killed by
    /// a signal).
    pub exit_code: Option<i32>,
    /// Combined stdout+stderr, tail-capped (see [`tail`]).
    pub output_tail: String,
}

/// Run a check command through `bash -c` in `cwd` — the same
/// shell path the agent's bash tool uses for its `command` form —
/// and report its exit status and combined output. A spawn
/// failure (the shell cannot be started, e.g. a working directory
/// that does not exist) is `Err`: the check did not run, so it
/// neither passed nor failed.
pub fn run_check(command: &str, cwd: &Path) -> Result<CheckOutcome, String> {
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("could not run check command `{command}`: {e}"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(CheckOutcome {
        passed: out.status.success(),
        exit_code: out.status.code(),
        output_tail: tail(&text, CHECK_TAIL_CHARS),
    })
}

/// The preflight verdict for a check-driven loop or diagnose
/// run (the diagnosing-bugs discipline, mechanized): before any
/// cycle is spent, the check must be RED — capable of failing,
/// and failing now. A check that already passes means the bug
/// is absent or the check cannot catch it; a check that cannot
/// run at all means the loop would spin on noise. Both refuse.
#[derive(Debug, Clone, PartialEq)]
pub enum Preflight {
    /// The check ran and failed: there is a red loop to work.
    Ready(CheckOutcome),
    /// The check already passes — refuse (bug absent, or the
    /// check cannot catch it).
    RefusePassed(CheckOutcome),
    /// The check could not run — refuse, with the reason.
    RefuseNotRun(String),
}

/// Run the preflight: `command` once, before cycle 1.
pub fn preflight_check(command: &str, cwd: &Path) -> Preflight {
    match run_check(command, cwd) {
        Ok(outcome) if outcome.passed => Preflight::RefusePassed(outcome),
        Ok(outcome) => Preflight::Ready(outcome),
        Err(e) => Preflight::RefuseNotRun(e),
    }
}

/// Keep the last `max_chars` characters of `text`, marking the
/// cut honestly when anything was dropped.
pub fn tail(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().skip(count - max_chars).collect();
    format!(
        "[… {} earlier characters omitted]\n{kept}",
        count - max_chars
    )
}

/// Find an executable on `PATH` (used for the `--watch-pr`
/// pre-flight: a missing `gh` is an honest stop before cycle 1,
/// not a check that "fails" forever).
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() && is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_p: &Path) -> bool {
    true
}

/// One budget across all cycles of a loop. Cycles are ledgered
/// individually (each cycle's outcome keeps its own spend
/// ledger); this tracker sums them and answers the two questions
/// the driver asks: what budget remains for the next cycle, and
/// has the total run out?
///
/// Cost follows the harness's honesty rule: when any cycle's
/// cost is unknown (an unpriced model), the total cost is
/// unknown, and a cost budget cannot be enforced against it —
/// `exhausted` then never fires on cost, exactly like the
/// per-run gate, which warns instead of pretending.
#[derive(Debug, Clone)]
pub struct LoopBudget {
    pub max_tokens: Option<u64>,
    pub max_cost_usd: Option<f64>,
    pub spent_tokens: u64,
    /// `None` once any cycle's cost was unknown.
    pub spent_cost: Option<f64>,
}

impl LoopBudget {
    pub fn new(max_tokens: Option<u64>, max_cost_usd: Option<f64>) -> Self {
        LoopBudget {
            max_tokens,
            max_cost_usd,
            spent_tokens: 0,
            spent_cost: Some(0.0),
        }
    }

    /// Ledger one finished cycle into the total.
    pub fn record(&mut self, usage: &Usage, cost_usd: Option<f64>) {
        self.spent_tokens += usage.total();
        self.spent_cost = match (self.spent_cost, cost_usd) {
            (Some(acc), Some(c)) => Some(acc + c),
            _ => None,
        };
    }

    /// Why the budget is exhausted, when it is. Checked before a
    /// cycle starts (a cycle that would begin already over budget
    /// never runs) and after a failed check.
    pub fn exhausted(&self) -> Option<String> {
        if let Some(max) = self.max_tokens {
            if self.spent_tokens >= max {
                return Some(format!(
                    "token budget exhausted: {} of {} tokens spent across the loop's cycles",
                    self.spent_tokens, max
                ));
            }
        }
        if let (Some(max), Some(spent)) = (self.max_cost_usd, self.spent_cost) {
            if spent >= max {
                return Some(format!(
                    "cost budget exhausted: ${spent:.4} of ${max:.4} spent across the loop's cycles"
                ));
            }
        }
        None
    }

    /// Token budget for the next cycle: the loop remainder, so
    /// the per-run gate enforces the *total*, not a fresh budget
    /// per cycle. `None` = no token budget binds the loop.
    pub fn remaining_tokens(&self) -> Option<u64> {
        self.max_tokens
            .map(|max| max.saturating_sub(self.spent_tokens))
    }

    /// Cost budget for the next cycle (the loop remainder), when
    /// a cost budget is set and the spend so far is known.
    pub fn remaining_cost(&self) -> Option<f64> {
        match (self.max_cost_usd, self.spent_cost) {
            (Some(max), Some(spent)) => Some((max - spent).max(0.0)),
            _ => None,
        }
    }
}

/// Why a loop stopped. Every variant renders as one plain reason
/// line in the summary; only `CheckPassed` is a success.
#[derive(Debug, Clone, PartialEq)]
pub enum LoopStop {
    /// The check exited 0 after a cycle.
    CheckPassed,
    /// The configured cycle cap was reached with the check
    /// still failing.
    MaxCycles,
    /// The loop's total budget ran out (reason in words).
    Budget(String),
    /// The check command could not be run at all.
    CheckSpawnError(String),
    /// A cycle was denied one or more human-only actions and
    /// the check still fails: the fix needs a human at the gate.
    HumanOnly(Vec<String>),
    /// A cycle paused on an out-of-band human action (an
    /// interactive sign-in — see `humanwait.rs`): the run ended
    /// `waiting_human`, so there is nothing for the check to
    /// judge and no next cycle can get past the wall. The loop
    /// stops; the session carries the pending wait for a resume.
    WaitingHuman(crate::humanwait::HumanBlock),
    /// A cycle's run itself errored (e.g. provider failure).
    CycleError(String),
    /// A pre-flight requirement failed before cycle 1 (the
    /// `--watch-pr` recipe: no `gh`, or no PR for the branch).
    Preflight(String),
}

impl LoopStop {
    pub fn success(&self) -> bool {
        matches!(self, LoopStop::CheckPassed)
    }

    pub fn reason(&self) -> String {
        match self {
            LoopStop::CheckPassed => "check passed".to_string(),
            LoopStop::MaxCycles => "max cycles reached, check still failing".to_string(),
            LoopStop::Budget(why) => why.clone(),
            LoopStop::CheckSpawnError(why) => {
                format!("check could not run: {why}")
            }
            LoopStop::HumanOnly(actions) => format!(
                "fix prepared, blocked on a human-only action: {}",
                actions.join("; ")
            ),
            LoopStop::WaitingHuman(block) => format!(
                "cycle paused — waiting on a human: {} (blocked command: {}); do it in your terminal, then resume the loop session to retry the step",
                block.instructions, block.command
            ),
            LoopStop::CycleError(why) => format!("cycle errored: {why}"),
            LoopStop::Preflight(why) => why.clone(),
        }
    }
}

/// One cycle's record in the loop summary.
#[derive(Debug, Clone)]
pub struct CycleRecord {
    pub cycle: usize,
    /// The cycle run's stop (`AgentStop::as_str`).
    pub run_stop: String,
    pub steps: usize,
    pub tokens: u64,
    /// The cycle's cost, or `None` when unknown.
    pub cost_usd: Option<f64>,
    /// The check's verdict after this cycle (`None` when the
    /// check never ran — a cycle error or a pre-budget stop).
    pub check_passed: Option<bool>,
    /// Human-only subjects the gate denied during this cycle.
    pub human_only_blocks: Vec<String>,
    /// For a cycle that paused on a human action: the human
    /// instructions (e.g. `gcloud auth login`).
    pub waiting_human: Option<String>,
}

/// Render the end-of-loop summary: cycles run with per-cycle
/// outcome + spend, totals, and the final state with its reason.
pub fn render_summary(
    loop_id: &str,
    check_desc: &str,
    cycles: &[CycleRecord],
    budget: &LoopBudget,
    stop: &LoopStop,
) -> String {
    let mut out = format!("[oah] loop {loop_id} — check: {check_desc}\n");
    for c in cycles {
        let check = match c.check_passed {
            Some(true) => "check passed",
            Some(false) => "check failed",
            None => "check not run",
        };
        let cost = match c.cost_usd {
            Some(v) => format!("${v:.4}"),
            None => "cost unknown".to_string(),
        };
        out.push_str(&format!(
            "[oah]   cycle {}: run {} | {} steps | {} tokens | {} | {}\n",
            c.cycle, c.run_stop, c.steps, c.tokens, cost, check
        ));
        if !c.human_only_blocks.is_empty() {
            out.push_str(&format!(
                "[oah]     human-only denied: {}\n",
                c.human_only_blocks.join("; ")
            ));
        }
        if let Some(action) = &c.waiting_human {
            out.push_str(&format!(
                "[oah]     waiting on a human: {action}\n"
            ));
        }
    }
    let total_cost = match budget.spent_cost {
        Some(v) => format!("${v:.4}"),
        None => "unknown".to_string(),
    };
    out.push_str(&format!(
        "[oah] loop finished: {} cycle(s) | {} tokens total | {} total | final state: {} — {}",
        cycles.len(),
        budget.spent_tokens,
        total_cost,
        if stop.success() { "SUCCESS" } else { "STOPPED" },
        stop.reason()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, output: u64) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }
    }

    #[test]
    fn tail_keeps_the_end_and_marks_the_cut() {
        assert_eq!(tail("short", 10), "short");
        let long = "x".repeat(100);
        let t = tail(&long, 10);
        assert!(t.starts_with("[… 90 earlier characters omitted]"), "{t}");
        assert!(t.ends_with(&"x".repeat(10)));
        // Multi-byte characters count as characters, not bytes.
        let uni = "é".repeat(50);
        assert_eq!(tail(&uni, 50), uni);
    }

    #[test]
    fn check_pass_and_fail_are_reported_with_output() {
        let dir = std::env::temp_dir();
        let ok = run_check("echo all-good", &dir).unwrap();
        assert!(ok.passed);
        assert_eq!(ok.exit_code, Some(0));
        assert!(ok.output_tail.contains("all-good"));
        let bad = run_check("echo still-broken; exit 3", &dir).unwrap();
        assert!(!bad.passed);
        assert_eq!(bad.exit_code, Some(3));
        assert!(bad.output_tail.contains("still-broken"));
    }

    #[test]
    fn preflight_requires_a_red_check() {
        let dir = std::env::temp_dir();
        // Failing check → ready to work.
        assert!(matches!(
            preflight_check("exit 1", &dir),
            Preflight::Ready(_)
        ));
        // Passing check → refuse: nothing to fix, or the check
        // cannot catch the bug.
        assert!(matches!(
            preflight_check("true", &dir),
            Preflight::RefusePassed(_)
        ));
        // Unrunnable check → refuse as not-run.
        let missing = std::env::temp_dir().join(format!(
            "oah-loop-no-such-dir-{}",
            uuid::Uuid::new_v4()
        ));
        assert!(matches!(
            preflight_check("true", &missing),
            Preflight::RefuseNotRun(_)
        ));
    }

    #[test]
    fn check_spawn_error_is_an_error_not_a_verdict() {
        // A working directory that does not exist makes the shell
        // spawn fail: the check never ran, so the runner must say
        // so instead of inventing a pass or a fail.
        let missing = std::env::temp_dir().join(format!(
            "oah-loop-no-such-dir-{}",
            uuid::Uuid::new_v4()
        ));
        let err = run_check("true", &missing).unwrap_err();
        assert!(err.contains("could not run check command"), "{err}");
    }

    #[test]
    fn budget_tracker_sums_cycles_and_reports_remainders() {
        let mut b = LoopBudget::new(Some(1_000), Some(0.10));
        assert_eq!(b.remaining_tokens(), Some(1_000));
        b.record(&usage(300, 100), Some(0.03));
        assert_eq!(b.spent_tokens, 400);
        assert_eq!(b.remaining_tokens(), Some(600));
        assert!(b.exhausted().is_none());
        b.record(&usage(500, 100), Some(0.04));
        assert_eq!(b.spent_tokens, 1_000);
        let why = b.exhausted().expect("token budget spent");
        assert!(why.contains("token budget exhausted"), "{why}");
        assert_eq!(b.remaining_tokens(), Some(0));
    }

    #[test]
    fn budget_cost_exhaustion_and_unknown_cost_honesty() {
        let mut b = LoopBudget::new(None, Some(0.05));
        b.record(&usage(10, 5), Some(0.05));
        let why = b.exhausted().expect("cost budget spent");
        assert!(why.contains("cost budget exhausted"), "{why}");
        // An unknown price anywhere makes the total unknown: a
        // cost budget can then no longer be enforced, and the
        // tracker must not claim exhaustion it cannot know.
        let mut b = LoopBudget::new(None, Some(0.05));
        b.record(&usage(10, 5), None);
        assert_eq!(b.spent_cost, None);
        assert!(b.exhausted().is_none());
        assert_eq!(b.remaining_cost(), None);
    }

    #[test]
    fn find_on_path_reports_absence() {
        assert!(find_on_path("oah-no-such-binary-zzz-123").is_none());
    }

    #[test]
    fn stop_reasons_are_plain() {
        assert_eq!(LoopStop::CheckPassed.reason(), "check passed");
        assert!(LoopStop::CheckPassed.success());
        let ho = LoopStop::HumanOnly(vec!["bash: git push origin main".to_string()]);
        assert!(!ho.success());
        assert_eq!(
            ho.reason(),
            "fix prepared, blocked on a human-only action: bash: git push origin main"
        );
    }

    #[test]
    fn waiting_human_stop_names_the_action_and_the_resume() {
        let block = crate::humanwait::HumanBlock {
            tool: "bash".to_string(),
            command: "gcloud alloydb instances list".to_string(),
            input: serde_json::json!({"command": "gcloud alloydb instances list"}),
            instructions: "gcloud auth login".to_string(),
            reason: "phrase: cannot prompt during non-interactive".to_string(),
            detail: "Reauthentication failed".to_string(),
        };
        let stop = LoopStop::WaitingHuman(block);
        assert!(!stop.success());
        let reason = stop.reason();
        assert!(reason.contains("waiting on a human"), "{reason}");
        assert!(reason.contains("gcloud auth login"), "{reason}");
        assert!(reason.contains("resume the loop session"), "{reason}");
    }
}
