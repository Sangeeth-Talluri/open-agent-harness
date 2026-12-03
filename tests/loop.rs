//! Integration tests for `oah loop` (run-check-act cycles) at
//! the CLI surface: the generic `--check` driver and the
//! `--watch-pr` recipe, all on the scripted fake provider with
//! stub check commands and a stub `gh` — no real model calls, no
//! real GitHub.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oah-loop-it-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Isolate the child from real config/credentials (same pattern
/// as tests/team.rs).
fn clean_env(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home);
    cmd.env_remove("XDG_CONFIG_HOME");
    cmd.env_remove("XDG_DATA_HOME");
    for var in [
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "MISTRAL_API_KEY",
        "COHERE_API_KEY",
        "XAI_API_KEY",
        "DEEPSEEK_API_KEY",
        "GROQ_API_KEY",
        "TOGETHER_API_KEY",
        "FIREWORKS_API_KEY",
        "OPENROUTER_API_KEY",
        "PERPLEXITY_API_KEY",
        "AZURE_OPENAI_API_KEY",
        "OAH_CUSTOM_API_KEY",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
        "OAH_OAE_PATH",
    ] {
        cmd.env_remove(var);
    }
}

fn combined(out: &Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

fn write_script(dir: &Path, steps_json: &str) -> PathBuf {
    let script = dir.join("script.json");
    std::fs::write(&script, steps_json).unwrap();
    script
}

fn text_steps(n: usize) -> String {
    let steps: Vec<String> = (1..=n)
        .map(|i| {
            format!(
                "{{\"text\": \"attempt {i}\", \"input_tokens\": 10, \"output_tokens\": 5, \"cost_usd\": 0.001}}"
            )
        })
        .collect();
    format!("[{}]", steps.join(","))
}

/// A check script that fails the first two times it runs
/// (printing a distinctive line) and passes afterwards, via a
/// counter file. Two failures because the loop's preflight runs
/// the check once before cycle 1: preflight + cycle 1's
/// post-cycle check fail, cycle 2's post-cycle check passes.
fn write_flaky_check(dir: &Path) {
    let script = "#!/bin/sh\n\
        f=\"./check-count\"\n\
        n=0; [ -f \"$f\" ] && n=$(cat \"$f\")\n\
        n=$((n+1)); echo \"$n\" > \"$f\"\n\
        if [ \"$n\" -lt 3 ]; then echo \"boom: still broken (attempt $n)\"; exit 1; fi\n\
        echo \"all green\"; exit 0\n";
    std::fs::write(dir.join("check.sh"), script).unwrap();
}

fn loop_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, dir);
    cmd.current_dir(dir);
    cmd
}

#[test]
fn loop_succeeds_on_second_cycle_and_feeds_check_output_forward() {
    let dir = temp_dir("flaky");
    write_flaky_check(&dir);
    let script = write_script(&dir, &text_steps(2));
    let session = dir.join("sess.jsonl");
    let trace_base = dir.join("trace.json");
    let out = loop_cmd(&dir)
        .arg("loop")
        .arg("fix the thing")
        .args(["--check", "sh ./check.sh"])
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--session")
        .arg(&session)
        .arg("--trace-out")
        .arg(&trace_base)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "loop should exit 0:\n{text}");
    assert!(text.contains("loop finished: 2 cycle(s)"), "{text}");
    assert!(text.contains("final state: SUCCESS"), "{text}");
    // The failing check output reached cycle 2's prompt: it is in
    // the session as cycle 2's user message.
    let sess = std::fs::read_to_string(&session).unwrap();
    assert!(sess.contains("boom: still broken (attempt 1)"), "{sess}");
    assert!(sess.contains("[loop cycle 2 of 10]"), "{sess}");
    // Two session segments, one per cycle, under one loop id.
    assert_eq!(sess.matches("\"session_start\"").count(), 2, "{sess}");
    assert!(sess.contains("/cycle-1"), "{sess}");
    assert!(sess.contains("/cycle-2"), "{sess}");
    // Per-cycle traces, linked by the loop id in their meta.
    for n in 1..=2 {
        let tp = dir.join(format!("trace-cycle-{n}.json"));
        let trace = std::fs::read_to_string(&tp)
            .unwrap_or_else(|_| panic!("{} should exist", tp.display()));
        assert!(trace.contains("\"loop_id\""), "{trace}");
        assert!(trace.contains(&format!("\"loop_cycle\":{n}")), "{trace}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn loop_stops_at_max_cycles() {
    let dir = temp_dir("maxcycles");
    let script = write_script(&dir, &text_steps(2));
    let session = dir.join("sess.jsonl");
    let out = loop_cmd(&dir)
        .arg("loop")
        .arg("never fixed")
        .args(["--check", "echo nope; exit 1"])
        .args(["--max-cycles", "2"])
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--session")
        .arg(&session)
        .output()
        .unwrap();
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains("loop finished: 2 cycle(s)"), "{text}");
    assert!(text.contains("max cycles reached, check still failing"), "{text}");
    let sess = std::fs::read_to_string(&session).unwrap();
    assert_eq!(sess.matches("\"session_start\"").count(), 2, "{sess}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn loop_max_cycles_from_config() {
    let dir = temp_dir("cfgcycles");
    std::fs::write(dir.join("oah.toml"), "[loop]\nmax_cycles = 1\n").unwrap();
    let script = write_script(&dir, &text_steps(1));
    let out = loop_cmd(&dir)
        .arg("loop")
        .arg("never fixed")
        .args(["--check", "exit 1"])
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .output()
        .unwrap();
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains("loop finished: 1 cycle(s)"), "{text}");
    assert!(text.contains("max cycles reached"), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn loop_stops_when_the_total_budget_is_spent() {
    let dir = temp_dir("budget");
    // Each cycle spends exactly 100 tokens; the loop budget is
    // 100 across ALL cycles, so after cycle 1 nothing remains
    // and the loop must stop on budget, not run cycle 2.
    let script = write_script(
        &dir,
        r#"[
          {"text": "attempt 1", "input_tokens": 60, "output_tokens": 40, "cost_usd": 0.001},
          {"text": "attempt 2", "input_tokens": 60, "output_tokens": 40, "cost_usd": 0.001}
        ]"#,
    );
    let out = loop_cmd(&dir)
        .arg("loop")
        .arg("fix it")
        .args(["--check", "exit 1"])
        .args(["--budget-tokens", "100"])
        .args(["--max-cycles", "5"])
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .output()
        .unwrap();
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains("loop finished: 1 cycle(s)"), "{text}");
    assert!(text.contains("token budget exhausted"), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn loop_stops_honestly_when_the_check_cannot_run() {
    let dir = temp_dir("spawnerr");
    let script = write_script(&dir, &text_steps(1));
    // A working directory that does not exist: the check's shell
    // cannot even be spawned there. The loop's preflight must
    // refuse before cycle 1, saying the check could not run —
    // not report a pass or a fail, and not spend a cycle.
    let missing = dir.join("no-such-dir");
    let out = loop_cmd(&dir)
        .arg("loop")
        .arg("fix it")
        .args(["--check", "true"])
        .arg("--cwd")
        .arg(&missing)
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .output()
        .unwrap();
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "{text}");
    // The preflight refuses before cycle 1: the check could not
    // run, said plainly, with no cycle spent.
    assert!(text.contains("stopped before cycle 1"), "{text}");
    assert!(text.contains("could not run check command"), "{text}");
    assert!(!text.contains("loop finished"), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn loop_stops_at_the_human_only_gate() {
    let dir = temp_dir("gate");
    // Cycle 1 tries to push (human-only; the non-interactive gate
    // denies it), then reports it needs a human. The check still
    // fails. The loop must stop at the gate after cycle 1 — the
    // script has no third step, so a second cycle would surface
    // as a different stop reason and fail this test.
    let script = write_script(
        &dir,
        r#"[
          {"tool_calls": [{"name": "bash", "input": {"command": "git push origin main"}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "the fix is ready but the push needs a human", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}
        ]"#,
    );
    let out = loop_cmd(&dir)
        .arg("loop")
        .arg("ship the fix")
        .args(["--check", "echo CI still red; exit 1"])
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .output()
        .unwrap();
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(
        text.contains("fix prepared, blocked on a human-only action: bash: git push origin main"),
        "{text}"
    );
    assert!(text.contains("loop finished: 1 cycle(s)"), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}

/// A stub `gh`: `pr view` reports PR 7; `pr checks` fails the
/// first two times (the loop preflight consumes one run) and
/// passes the third (counter file).
fn write_stub_gh(bin_dir: &Path) {
    std::fs::create_dir_all(bin_dir).unwrap();
    let stub = "#!/bin/sh\n\
        if [ \"$1\" = \"pr\" ] && [ \"$2\" = \"view\" ]; then echo '{\"number\": 7}'; exit 0; fi\n\
        if [ \"$1\" = \"pr\" ] && [ \"$2\" = \"checks\" ]; then\n\
        \u{20} f=\"$(dirname \"$0\")/checks-count\"\n\
        \u{20} n=0; [ -f \"$f\" ] && n=$(cat \"$f\")\n\
        \u{20} n=$((n+1)); echo \"$n\" > \"$f\"\n\
        \u{20} if [ \"$n\" -lt 3 ]; then echo 'build  fail  2m'; exit 1; fi\n\
        \u{20} echo 'build  pass  2m'; exit 0\n\
        fi\n\
        echo \"unexpected gh args: $@\" >&2; exit 9\n";
    let gh = bin_dir.join("gh");
    std::fs::write(&gh, stub).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn loop_watch_pr_with_stub_gh() {
    let dir = temp_dir("watchpr");
    let bin = dir.join("bin");
    write_stub_gh(&bin);
    let script = write_script(&dir, &text_steps(2));
    let session = dir.join("sess.jsonl");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = loop_cmd(&dir)
        .arg("loop")
        .arg("--watch-pr")
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--session")
        .arg(&session)
        .env("PATH", path)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "watch-pr loop should exit 0:\n{text}");
    assert!(text.contains("gh pr checks 7 (PR #7)"), "{text}");
    assert!(text.contains("loop finished: 2 cycle(s)"), "{text}");
    assert!(text.contains("final state: SUCCESS"), "{text}");
    // The recipe's default task reached cycle 1's prompt.
    let sess = std::fs::read_to_string(&session).unwrap();
    assert!(sess.contains("The PR's CI is failing"), "{sess}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn loop_watch_pr_without_gh_stops_before_cycle_one() {
    let dir = temp_dir("nogh");
    let empty_bin = dir.join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    let script = write_script(&dir, &text_steps(1));
    let session = dir.join("sess.jsonl");
    // PATH with no `gh` in it at all: the pre-flight must stop
    // the loop honestly, before any cycle (and before the
    // session file is even created).
    let out = loop_cmd(&dir)
        .arg("loop")
        .arg("--watch-pr")
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--session")
        .arg(&session)
        .env("PATH", &empty_bin)
        .output()
        .unwrap();
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains("no `gh` was found on PATH"), "{text}");
    assert!(!session.exists(), "no cycle ran, so no session file");
    std::fs::remove_dir_all(&dir).ok();
}
