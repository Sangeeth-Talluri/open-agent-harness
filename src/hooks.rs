//! Auto events + user hooks: the harness's lifecycle event layer.
//!
//! The agent loop emits lifecycle events (see [`EVENT_NAMES`]).
//! Every event lands in the run's trace as a span (kind `"other"`,
//! name = the event kind, payload in `output`), so OpenAgentEval
//! can see and grade them like any other step.
//!
//! On top of that, users can attach shell hooks in `oah.toml`:
//!
//! ```toml
//! [[hooks]]
//! event = "pre_tool"
//! command = "./guard.sh"
//! timeout_secs = 5   # optional, default 10
//! ```
//!
//! A hook receives the event as JSON on stdin. Its stdout is
//! captured into the event's trace span (truncated, see
//! [`HOOK_OUTPUT_CAP`]). Hook failure or timeout NEVER crashes the
//! run — with one exception: a `pre_tool` hook exiting with code 2
//! denies that tool call, with the same semantics as the
//! human-only gate (the model sees a denial result and the run
//! continues). Any other non-zero exit just warns.
//!
//! Hooks run with the user's own permissions — they are the user's
//! code, configured by the user, not a sandbox.
//!
//! Approval provenance is a hard rule, not a convention: hooks
//! exist only where a human wrote them (`[[hooks]]` in the user's
//! own config). Content the model can write or load — a skill, an
//! agent definition, a prompt — cannot define a hook, and no hook
//! can approve anything: the only decision a hook may make is the
//! `pre_tool` exit-2 denial. Approval stays with the human-only
//! gate; a hook exiting 0, or printing "approve", changes nothing.
//!
//! Every event payload also carries the model context (see
//! [`enrich_with_model_context`]): `provider`, `model`,
//! `canonical_model`, and `context_window_size` (null when the
//! catalogue cannot honestly state a window — never guessed), so
//! a hook policy can act on which model is running and how much
//! context it has, not just on the tool name.
//!
//! Hook warnings are advisories, and a broken hook tends to fail
//! the same way on every event: an identical warning is shown
//! once per run, repeats are counted instead of re-printed, and
//! the run surfaces the count before it finishes (see
//! [`HookRunner::take_repeated_warning_summaries`]). Nothing is
//! silently dropped, and every firing still lands in the trace
//! with its captured output, repeated or not.

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Every lifecycle event the loop emits. `[[hooks]]` entries naming
/// anything else are rejected with a warning at setup.
pub const EVENT_NAMES: &[&str] = &[
    "run_started",
    "run_finished",
    "pre_tool",
    "post_tool",
    "pre_compaction",
    "budget_warning",
    "budget_stopped",
    "eval_finished",
    "model_switched",
    "skill_loaded",
    "human_wait",
    "tool_calls_refused",
    "degenerate_output_breaker",
];

/// Default hook timeout when `timeout_secs` is not configured.
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;

/// Cap on hook stdout captured into the trace (chars). Hook output
/// is evidence, not a data channel; the cap keeps a chatty hook
/// from bloating every trace it touches.
pub const HOOK_OUTPUT_CAP: usize = 4000;

/// Add the running model's context to an event payload, in place:
/// `provider`, `model`, `canonical_model` (one spelling across
/// providers, see `spec::canonical_model_name`), and
/// `context_window_size` in tokens — null when the catalogue has
/// no honest window for this model, never a guessed number.
/// Fields the payload already carries win: an event that names
/// its own model (a switch record) is not overwritten.
pub fn enrich_with_model_context(payload: &mut Value, provider: &str, model: &str) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let window = crate::spec::model_caps(provider, model).and_then(|c| c.context_window);
    obj.entry("provider".to_string())
        .or_insert_with(|| json!(provider));
    obj.entry("model".to_string())
        .or_insert_with(|| json!(model));
    obj.entry("canonical_model".to_string())
        .or_insert_with(|| json!(crate::spec::canonical_model_name(model)));
    obj.entry("context_window_size".to_string())
        .or_insert_with(|| json!(window));
}

/// One configured user hook (a `[[hooks]]` entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookDef {
    pub event: String,
    pub command: String,
    pub timeout_secs: u64,
}

/// What firing the hooks for one event decided / observed.
#[derive(Debug, Clone, Default)]
pub struct HookOutcome {
    /// A `pre_tool` hook exited 2: deny this tool call.
    pub deny: bool,
    /// The denial reason (the denying hook's last stdout line, or a
    /// default message).
    pub deny_reason: Option<String>,
    /// Human-readable warnings (hook failed, timed out, bad event
    /// name). Never fatal. An identical warning already shown
    /// earlier in the run is not repeated here; it is counted
    /// instead (see [`HookRunner::take_repeated_warning_summaries`]).
    pub warnings: Vec<String>,
    /// Per-hook captured stdout, for the trace span.
    pub outputs: Vec<HookOutput>,
}

/// One hook's captured result, recorded in the event's trace span.
#[derive(Debug, Clone)]
pub struct HookOutput {
    pub command: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub timed_out: bool,
}

impl HookOutput {
    pub fn to_json(&self) -> Value {
        json!({
            "command": self.command,
            "exit_code": self.exit_code,
            "stdout": self.stdout,
            "timed_out": self.timed_out,
        })
    }
}

/// How often one distinct warning text has fired since the last
/// [`HookRunner::begin_run`], and how much of that count a
/// summary has already reported.
#[derive(Debug, Default)]
struct WarningTally {
    count: usize,
    reported: usize,
}

/// Runs the user's configured hooks for lifecycle events.
///
/// Held in an `Arc` and shared by a run's subagents and team
/// members, so its warning tallies cover the whole run, not one
/// agent. An empty runner is the common case and costs one Vec
/// check per event.
#[derive(Debug, Default)]
pub struct HookRunner {
    hooks: Vec<HookDef>,
    /// Identical-warning counts for the current run, keyed by the
    /// exact warning text. Interior state because `fire` takes
    /// `&self` (the runner is shared through an `Arc`).
    warning_tallies: Mutex<HashMap<String, WarningTally>>,
    /// Distinct warning texts in first-seen order, so summaries
    /// read in the order the warnings first appeared instead of
    /// hash order.
    warning_order: Mutex<Vec<String>>,
}

impl HookRunner {
    pub fn new(hooks: Vec<HookDef>) -> Self {
        HookRunner {
            hooks,
            ..Default::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.hooks.len()
    }

    /// Start a fresh run's warning accounting: every distinct
    /// warning shows again on its first firing. Returns summary
    /// lines for repeats from before the reset that no summary
    /// reported yet (a team member or post-run event can fire
    /// after the run's own summary was taken), so resetting
    /// never silently drops a count — the caller surfaces the
    /// returned lines with the new run's warnings. The agent
    /// loop calls this only for a top-level run; subagents and
    /// team members share the top-level run's accounting.
    pub fn begin_run(&self) -> Vec<String> {
        // One lock order everywhere (tallies, then order) so a
        // team member firing concurrently cannot interleave a
        // count between the pending summary and the reset.
        let mut tallies = self.lock_tallies();
        let mut order = self.lock_order();
        let pending = repeated_warning_summaries(&mut tallies, &order);
        tallies.clear();
        order.clear();
        pending
    }

    /// Summary lines for warnings that fired more than once and
    /// whose repeats no earlier summary reported: one line per
    /// distinct warning, naming the total count so far. Taking a
    /// summary advances the reported watermark, so a later call
    /// reports only repeats that arrived after this one (for
    /// example a post-run `eval_finished` hook) instead of
    /// printing the same count twice. Warnings that fired once
    /// need no summary — they were already shown in full.
    pub fn take_repeated_warning_summaries(&self) -> Vec<String> {
        let mut tallies = self.lock_tallies();
        let order = self.lock_order();
        repeated_warning_summaries(&mut tallies, &order)
    }

    /// Record one warning from a firing: the first occurrence of
    /// a distinct text joins `warnings` exactly as written;
    /// repeats are counted and suppressed, to be surfaced by
    /// [`HookRunner::take_repeated_warning_summaries`].
    fn record_warning(&self, warning: String, warnings: &mut Vec<String>) {
        let count = {
            let mut tallies = self.lock_tallies();
            let tally = tallies.entry(warning.clone()).or_default();
            tally.count += 1;
            if tally.count == 1 {
                self.lock_order().push(warning.clone());
            }
            tally.count
        };
        if count == 1 {
            warnings.push(warning);
        }
    }

    // A poisoned lock means some other thread panicked while
    // holding it; the tallies are plain counts and stay usable,
    // and a hook warning must never crash the run — recover the
    // guard instead of propagating the poison.
    fn lock_tallies(&self) -> MutexGuard<'_, HashMap<String, WarningTally>> {
        self.warning_tallies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_order(&self) -> MutexGuard<'_, Vec<String>> {
        self.warning_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Fire every hook configured for `event`, in config order.
    /// `payload` is the event JSON; each hook receives
    /// `{event, ...payload}` on stdin.
    ///
    /// Semantics: a hook that fails to spawn, exits non-zero (other
    /// than the pre_tool exit-2 deny), or times out produces a
    /// warning and the run continues. An identical warning already
    /// shown in this run is counted, not re-printed (see
    /// [`HookRunner::take_repeated_warning_summaries`]); the
    /// firing's captured output is recorded either way. For
    /// `pre_tool`, the first exit-2 hook denies the call and later
    /// hooks for that event are skipped.
    pub fn fire(&self, event: &str, payload: &Value) -> HookOutcome {
        let mut outcome = HookOutcome::default();
        if self.hooks.is_empty() {
            return outcome;
        }
        let mut full = payload.clone();
        if let Some(obj) = full.as_object_mut() {
            obj.insert("event".to_string(), json!(event));
        }
        let stdin_json = full.to_string();
        for hook in self.hooks.iter().filter(|h| h.event == event) {
            let out = run_one_hook(hook, &stdin_json);
            if let Some(code) = out.exit_code {
                if code != 0 && !(event == "pre_tool" && code == 2) {
                    self.record_warning(
                        format!("hook for {event} ('{}') exited {code}", hook.command),
                        &mut outcome.warnings,
                    );
                }
            }
            if out.timed_out {
                self.record_warning(
                    format!(
                        "hook for {event} ('{}') timed out after {}s and was killed",
                        hook.command, hook.timeout_secs
                    ),
                    &mut outcome.warnings,
                );
            }
            let denied = event == "pre_tool" && out.exit_code == Some(2);
            if denied {
                outcome.deny = true;
                outcome.deny_reason = Some(
                    out.stdout
                        .lines()
                        .next_back()
                        .map(|l| l.trim().to_string())
                        .filter(|l| !l.is_empty())
                        .unwrap_or_else(|| {
                            format!("denied by pre_tool hook '{}'", hook.command)
                        }),
                );
            }
            outcome.outputs.push(out);
            if denied {
                break;
            }
        }
        outcome
    }
}

/// The summary lines for tallies whose repeats are not yet
/// reported, in first-seen order; advances each reported
/// watermark to the count it just named.
fn repeated_warning_summaries(
    tallies: &mut HashMap<String, WarningTally>,
    order: &[String],
) -> Vec<String> {
    let mut summaries = Vec::new();
    for warning in order {
        if let Some(tally) = tallies.get_mut(warning) {
            if tally.count > 1 && tally.count > tally.reported {
                summaries.push(format!(
                    "hook advisory repeated {} times in total: {warning}",
                    tally.count
                ));
                tally.reported = tally.count;
            }
        }
    }
    summaries
}

/// Run one hook command via `bash -c`, feeding `stdin_json` on
/// stdin, with a hard timeout. Never panics and never returns an
/// Err: a spawn failure comes back as an output with
/// `exit_code: None` and the error in the captured text.
fn run_one_hook(hook: &HookDef, stdin_json: &str) -> HookOutput {
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(&hook.command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Pipe-backed like the bash tool: same non-interactive
    // environment defaults (a hook that shells out to git must
    // not hang on a credential prompt nobody can answer). Values
    // the user already set win for the prompt/editor/pager
    // variables; an assignment inside the hook command itself
    // wins over everything.
    for (key, value) in crate::tools::noninteractive_env_defaults() {
        cmd.env(key, value);
    }
    let spawned = cmd.spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            return HookOutput {
                command: hook.command.clone(),
                exit_code: None,
                stdout: format!("hook failed to start: {e}"),
                timed_out: false,
            };
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_json.as_bytes());
        // Dropping stdin closes it: the hook sees EOF.
    }
    let deadline = Duration::from_secs(hook.timeout_secs.max(1));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if started.elapsed() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };
    // The child has exited (or was killed): collect its output.
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        use std::io::Read;
        let _ = out.read_to_string(&mut stdout);
    }
    if stdout.chars().count() > HOOK_OUTPUT_CAP {
        stdout = stdout.chars().take(HOOK_OUTPUT_CAP).collect();
        stdout.push_str("\n[hook output truncated]");
    }
    match status {
        Some(s) => HookOutput {
            command: hook.command.clone(),
            exit_code: s.code(),
            stdout,
            timed_out: false,
        },
        None => HookOutput {
            command: hook.command.clone(),
            exit_code: None,
            stdout,
            timed_out: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runner(defs: Vec<(&str, &str)>) -> HookRunner {
        HookRunner::new(
            defs.into_iter()
                .map(|(event, command)| HookDef {
                    event: event.to_string(),
                    command: command.to_string(),
                    timeout_secs: 5,
                })
                .collect(),
        )
    }

    #[test]
    fn empty_runner_is_a_no_op() {
        let out = HookRunner::default().fire("pre_tool", &json!({"tool": "bash"}));
        assert!(!out.deny);
        assert!(out.warnings.is_empty());
        assert!(out.outputs.is_empty());
    }

    #[test]
    fn hook_receives_the_event_as_json_on_stdin() {
        let r = runner(vec![("run_started", "cat")]);
        let out = r.fire("run_started", &json!({"task": "demo"}));
        assert_eq!(out.outputs.len(), 1);
        let echoed: Value = serde_json::from_str(&out.outputs[0].stdout).unwrap();
        assert_eq!(echoed["event"], "run_started");
        assert_eq!(echoed["task"], "demo");
        assert_eq!(out.outputs[0].exit_code, Some(0));
        assert!(out.warnings.is_empty());
    }

    #[test]
    fn pre_tool_exit_2_denies_with_the_hooks_reason() {
        let r = runner(vec![("pre_tool", "echo 'no deploys on fridays'; exit 2")]);
        let out = r.fire("pre_tool", &json!({"tool": "bash"}));
        assert!(out.deny);
        assert_eq!(out.deny_reason.as_deref(), Some("no deploys on fridays"));
        assert!(out.warnings.is_empty(), "a deny is not a failure: {:?}", out.warnings);
    }

    #[test]
    fn pre_tool_other_nonzero_exit_only_warns() {
        let r = runner(vec![("pre_tool", "exit 1")]);
        let out = r.fire("pre_tool", &json!({"tool": "bash"}));
        assert!(!out.deny);
        assert_eq!(out.warnings.len(), 1);
    }

    #[test]
    fn exit_2_only_denies_for_pre_tool() {
        let r = runner(vec![("post_tool", "exit 2")]);
        let out = r.fire("post_tool", &json!({"tool": "bash"}));
        assert!(!out.deny);
        assert_eq!(out.warnings.len(), 1, "exit 2 elsewhere is just a failure");
    }

    #[test]
    fn failing_hook_never_crashes_and_only_warns() {
        let r = runner(vec![
            ("run_finished", "exit 3"),
            ("run_finished", "echo still-ran"),
        ]);
        let out = r.fire("run_finished", &json!({}));
        assert_eq!(out.outputs.len(), 2, "later hooks still run after a failure");
        assert_eq!(out.warnings.len(), 1);
        assert!(out.outputs[1].stdout.contains("still-ran"));
    }

    #[test]
    fn unspawnable_hook_warns_instead_of_crashing() {
        // `bash -c` always spawns; a command that does not exist
        // exits 127 inside bash — still just a warning.
        let r = runner(vec![("run_started", "definitely-not-a-real-binary-xyz")]);
        let out = r.fire("run_started", &json!({}));
        assert_eq!(out.outputs.len(), 1);
        assert_eq!(out.outputs[0].exit_code, Some(127));
        assert_eq!(out.warnings.len(), 1);
    }

    #[test]
    fn hook_timeout_kills_and_warns() {
        let mut r = runner(vec![("run_started", "sleep 5")]);
        r.hooks[0].timeout_secs = 1;
        let started = Instant::now();
        let out = r.fire("run_started", &json!({}));
        assert!(started.elapsed() < Duration::from_secs(4), "must not wait for the sleep");
        assert_eq!(out.outputs.len(), 1);
        assert!(out.outputs[0].timed_out);
        assert_eq!(out.warnings.len(), 1);
    }

    #[test]
    fn model_context_enriches_payload_without_overwriting() {
        let mut payload = json!({"tool": "bash"});
        enrich_with_model_context(&mut payload, "bedrock", "anthropic.claude-sonnet-4-5-20250929");
        assert_eq!(payload["provider"], "bedrock");
        assert_eq!(payload["model"], "anthropic.claude-sonnet-4-5-20250929");
        assert_eq!(payload["canonical_model"], "claude-sonnet-4-5");
        assert_eq!(payload["context_window_size"], 200_000);
        // Uncatalogued window: null, never guessed.
        let mut unknown = json!({});
        enrich_with_model_context(&mut unknown, "ollama", "some-local-model");
        assert!(unknown["context_window_size"].is_null());
        // A payload that names its own model keeps it.
        let mut named = json!({"model": "already-set"});
        enrich_with_model_context(&mut named, "openai", "gpt-5");
        assert_eq!(named["model"], "already-set");
    }

    #[test]
    fn a_hook_can_deny_but_never_approve() {
        // Approval provenance: exit 0 and an "approve" on stdout
        // grant nothing — the outcome has no approval to give, and
        // the human-only gate downstream is untouched by hooks.
        let r = runner(vec![("pre_tool", "echo approve; exit 0")]);
        let out = r.fire("pre_tool", &json!({"tool": "bash"}));
        assert!(!out.deny);
        assert!(out.deny_reason.is_none());
        assert!(out.warnings.is_empty());
    }

    #[test]
    fn hooks_for_other_events_do_not_fire() {
        let r = runner(vec![("post_tool", "echo nope")]);
        let out = r.fire("pre_tool", &json!({}));
        assert!(out.outputs.is_empty());
    }

    #[test]
    fn repeated_identical_warning_shown_once_with_a_count() {
        let r = runner(vec![("post_tool", "exit 1")]);
        let first = r.fire("post_tool", &json!({"tool": "bash"}));
        assert_eq!(
            first.warnings,
            vec!["hook for post_tool ('exit 1') exited 1".to_string()],
            "the first warning surfaces exactly as before"
        );
        for _ in 0..2 {
            let repeat = r.fire("post_tool", &json!({"tool": "bash"}));
            assert!(repeat.warnings.is_empty(), "repeats are counted, not re-printed");
            assert_eq!(repeat.outputs.len(), 1, "every firing still records its output");
            assert_eq!(repeat.outputs[0].exit_code, Some(1));
        }
        let summaries = r.take_repeated_warning_summaries();
        assert_eq!(summaries.len(), 1, "{summaries:?}");
        assert!(
            summaries[0].contains("repeated 3 times"),
            "the summary names the total count: {summaries:?}"
        );
        assert!(
            summaries[0].contains("hook for post_tool ('exit 1') exited 1"),
            "the summary names the warning it counts: {summaries:?}"
        );
        assert!(
            r.take_repeated_warning_summaries().is_empty(),
            "a reported count is not printed twice"
        );
        // A repeat after the summary is reported by the next one,
        // with the new total.
        r.fire("post_tool", &json!({"tool": "bash"}));
        let later = r.take_repeated_warning_summaries();
        assert_eq!(later.len(), 1, "{later:?}");
        assert!(later[0].contains("repeated 4 times"), "{later:?}");
    }

    #[test]
    fn distinct_warnings_are_all_shown_and_counted_separately() {
        let r = runner(vec![("post_tool", "exit 1"), ("post_tool", "exit 3")]);
        let first = r.fire("post_tool", &json!({}));
        assert_eq!(first.warnings.len(), 2, "distinct warnings all show: {:?}", first.warnings);
        let second = r.fire("post_tool", &json!({}));
        assert!(second.warnings.is_empty(), "both repeats are suppressed");
        let summaries = r.take_repeated_warning_summaries();
        assert_eq!(summaries.len(), 2, "one summary per distinct warning: {summaries:?}");
        assert!(summaries[0].contains("exited 1"), "first-seen order: {summaries:?}");
        assert!(summaries[1].contains("exited 3"), "first-seen order: {summaries:?}");
        assert!(summaries.iter().all(|s| s.contains("repeated 2 times")), "{summaries:?}");
    }

    #[test]
    fn a_warning_that_fired_once_needs_no_summary() {
        let r = runner(vec![("run_started", "exit 1")]);
        let out = r.fire("run_started", &json!({}));
        assert_eq!(out.warnings.len(), 1);
        assert!(r.take_repeated_warning_summaries().is_empty());
    }

    #[test]
    fn repeated_denials_are_never_deduped() {
        // The deny is a decision, not an advisory: every firing
        // denies with its reason, and nothing enters the counts.
        let r = runner(vec![("pre_tool", "echo 'no deploys'; exit 2")]);
        for _ in 0..3 {
            let out = r.fire("pre_tool", &json!({"tool": "bash"}));
            assert!(out.deny);
            assert_eq!(out.deny_reason.as_deref(), Some("no deploys"));
            assert!(out.warnings.is_empty());
        }
        assert!(r.take_repeated_warning_summaries().is_empty());
    }

    #[test]
    fn begin_run_resets_counts_and_returns_unreported_repeats() {
        let r = runner(vec![("post_tool", "exit 1")]);
        r.fire("post_tool", &json!({}));
        r.fire("post_tool", &json!({}));
        // No summary was taken: the reset hands the pending count
        // back instead of dropping it.
        let pending = r.begin_run();
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert!(pending[0].contains("repeated 2 times"), "{pending:?}");
        // The new run shows the warning again on first firing.
        let out = r.fire("post_tool", &json!({}));
        assert_eq!(out.warnings.len(), 1, "shown once per run, so shown again next run");
        assert!(r.begin_run().is_empty(), "nothing unreported after a single firing");
    }
}
