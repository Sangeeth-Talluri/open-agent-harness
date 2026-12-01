//! Integration tests for auto-evals (`src/eval.rs`): the EvalRunner
//! against a stub `oae`, and the honest skipped path when no evaluator
//! exists. No real model calls, no real `oae` install — the stub is a
//! small shell script that prints canned `oae replay` output in the
//! exact format the real `oae` prints (captured 2026-12-01; see the
//! `parse_replay_output` unit tests in `src/eval.rs`).
//!
//! Env-var mutation is serialised through `ENV_LOCK`: Rust runs the
//! tests in this file on parallel threads of one process, and
//! `OAH_OAE_PATH` / `PATH` are process-global.

use open_agent_harness::eval::{
    eval_span, locate_evaluator_in, resolve_oae_path, EvalRunner, EvaluatorLocation,
    EVAL_SKIPPED_MESSAGE,
};
use open_agent_harness::trace::{Span, TraceBuilder};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Real `oae replay` stdout for a 1/1 pass (captured from the
/// open-agent-eval repo, 2026-12-01).
const STUB_PASS_OUTPUT: &str = "resolved: 100% (1/1 runs, 1 tasks)\n\
    total cost: $0.01 · cost per resolved: $0.01\n\
    \u{20} tool_called: 1/1 passed, 0 not assessed\n";

/// Real `oae replay` stdout for a 0/1 fail (cost per resolved is an
/// em dash when nothing resolved).
const STUB_FAIL_OUTPUT: &str = "resolved: 0% (0/1 runs, 1 tasks)\n\
    total cost: $0.01 · cost per resolved: —\n\
    \u{20} tool_called: 0/1 passed, 0 not assessed\n";

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oah-eval-it-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_trace() -> open_agent_harness::trace::Trace {
    let mut b = TraceBuilder::new("refund-1042", "fake-1");
    b.push(Span::new("tool", "issue_refund"));
    b.finish("completed", json!("Refund issued for order 1042"), false)
}

/// Write a stub `oae`: prints `$STUB_OUTPUT`, records its argv in
/// `$STUB_ARGS_LOG`, and copies the `--traces` file to
/// `$STUB_TRACE_COPY` (the runner deletes its temp dir after the
/// run, so the test cannot read the trace file afterwards).
fn write_stub(dir: &std::path::Path) -> PathBuf {
    let stub = dir.join("oae");
    let script = "#!/bin/sh\n\
        echo \"$@\" >> \"$STUB_ARGS_LOG\"\n\
        prev=\"\"\n\
        for a in \"$@\"; do\n\
        \u{20} if [ \"$prev\" = \"--traces\" ]; then cp \"$a\" \"$STUB_TRACE_COPY\"; fi\n\
        \u{20} prev=\"$a\"\n\
        done\n\
        printf '%s' \"$STUB_OUTPUT\"\n";
    std::fs::write(&stub, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    stub
}

#[test]
fn eval_runner_grades_trace_via_stub_oae_from_env() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tmpdir("stub");
    let args_log = dir.join("args.log");
    std::fs::write(&args_log, "").unwrap();
    let trace_copy = dir.join("trace-copy.jsonl");
    let stub = write_stub(&dir);
    // The stub prints its canned output from the env var, so the
    // test drives the exact bytes the real oae prints.
    std::env::set_var("STUB_OUTPUT", STUB_PASS_OUTPUT);
    std::env::set_var("STUB_ARGS_LOG", &args_log);
    std::env::set_var("STUB_TRACE_COPY", &trace_copy);
    std::env::set_var("OAH_OAE_PATH", &stub);
    // PATH without a real oae, so resolution must come from the env var.
    let old_path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", "/usr/bin:/bin");
    let result = std::panic::catch_unwind(|| {
        let location = open_agent_harness::eval::locate_evaluator(None);
        assert_eq!(
            location,
            EvaluatorLocation::Binary(stub.clone()),
            "OAH_OAE_PATH must resolve to the stub binary"
        );
        let runner = EvalRunner::new(location);
        let verdict = runner.run(&sample_trace());
        assert!(verdict.passed, "stub prints a 1/1 pass: {}", verdict.raw_output);
        assert_eq!(verdict.resolved, 1);
        assert_eq!(verdict.total, 1);
        assert_eq!(verdict.dollars_per_resolved, Some(0.01));
        assert!(verdict.evaluator.contains("oae replay"));
        // The eval span carries the verdict into the trace.
        let span = eval_span(&verdict);
        assert_eq!(span.kind, "other");
        assert_eq!(span.name, "eval");
        assert_eq!(span.outputs["resolved"], json!(1));
        // The stub saw a real trace file: it copied the --traces
        // file, whose contents are this run's trace JSON.
        let argv = std::fs::read_to_string(&args_log).unwrap();
        assert!(argv.contains("replay"), "stub argv: {argv}");
        assert!(argv.contains("--traces"), "stub argv: {argv}");
        assert!(argv.contains("--dataset"), "stub argv: {argv}");
        let trace_text = std::fs::read_to_string(&trace_copy).unwrap();
        assert!(trace_text.contains("refund-1042"), "trace file: {trace_text}");
        let parsed: serde_json::Value = serde_json::from_str(trace_text.trim()).unwrap();
        assert_eq!(parsed["task_id"], json!("refund-1042"));
    });
    std::env::set_var("PATH", old_path);
    std::env::remove_var("OAH_OAE_PATH");
    std::env::remove_var("STUB_OUTPUT");
    std::env::remove_var("STUB_ARGS_LOG");
    std::env::remove_var("STUB_TRACE_COPY");
    std::fs::remove_dir_all(&dir).ok();
    drop(_guard);
    result.unwrap();
}

#[test]
fn eval_runner_reports_failure_from_stub_oae() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tmpdir("stubfail");
    let args_log = dir.join("args.log");
    std::fs::write(&args_log, "").unwrap();
    let stub = write_stub(&dir);
    std::env::set_var("STUB_OUTPUT", STUB_FAIL_OUTPUT);
    std::env::set_var("STUB_ARGS_LOG", &args_log);
    std::env::set_var("STUB_TRACE_COPY", dir.join("trace-copy.jsonl"));
    let result = std::panic::catch_unwind(|| {
        let location = resolve_oae_path(&stub).expect("stub resolves");
        let runner = EvalRunner::new(location);
        let verdict = runner.run(&sample_trace());
        assert!(!verdict.passed, "stub prints a 0/1 fail");
        assert_eq!(verdict.resolved, 0);
        assert_eq!(verdict.total, 1);
        assert_eq!(
            verdict.dollars_per_resolved, None,
            "em-dash cost per resolved means unknown, never $0"
        );
    });
    std::env::remove_var("STUB_OUTPUT");
    std::env::remove_var("STUB_ARGS_LOG");
    std::env::remove_var("STUB_TRACE_COPY");
    std::fs::remove_dir_all(&dir).ok();
    drop(_guard);
    result.unwrap();
}

#[test]
fn eval_runner_skips_honestly_when_no_evaluator_exists() {
    let _guard = ENV_LOCK.lock().unwrap();
    // Nothing on PATH, no env var, no default repo: the locator must
    // report NotFound, and run() must return the skipped verdict —
    // never a faked grade.
    let location = locate_evaluator_in(None, "", None, None);
    assert_eq!(location, EvaluatorLocation::NotFound);
    let runner = EvalRunner::new(location);
    let verdict = runner.run(&sample_trace());
    assert!(!verdict.passed);
    assert_eq!(verdict.resolved, 0);
    assert_eq!(verdict.total, 0);
    assert_eq!(verdict.dollars_per_resolved, None);
    assert_eq!(verdict.raw_output, EVAL_SKIPPED_MESSAGE);
}

/// End-to-end check against the REAL open-agent-eval checkout (not
/// the stub): `python3 -m openagenteval replay` grades the sample
/// trace. Ignored in the default suite — it only runs where the
/// checkout exists at its default path. Run explicitly with:
/// `cargo test --test eval -- --ignored`
#[test]
#[ignore]
fn eval_runner_grades_trace_via_real_repo_checkout() {
    let _guard = ENV_LOCK.lock().unwrap();
    let repo = PathBuf::from("/home/hatch/workspace/open-agent-eval");
    assert!(
        repo.join("src/openagenteval/__main__.py").is_file(),
        "open-agent-eval checkout not present at {}",
        repo.display()
    );
    let location = resolve_oae_path(&repo).expect("checkout resolves");
    assert_eq!(location, EvaluatorLocation::PythonModule { repo: repo.clone() });
    let runner = EvalRunner::new(location);
    let verdict = runner.run(&sample_trace());
    assert!(
        verdict.passed,
        "real oae should resolve the clean sample trace (1 tool call, no loop, $0 cost): {}",
        verdict.raw_output
    );
    assert_eq!(verdict.resolved, 1);
    assert_eq!(verdict.total, 1);
    assert!(verdict.raw_output.contains("resolved: 100%"));
}
