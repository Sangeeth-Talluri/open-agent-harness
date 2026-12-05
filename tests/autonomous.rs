//! Integration tests for `oah auto` (autonomous mode) at the
//! CLI surface, all on the scripted fake provider — no real
//! model calls. Covered: (a) a multi-track task completing
//! across waves with a parallel frontier; (b) a subtask that
//! fails once, is retried with a changed approach, and the task
//! still completes; (c) a subtask blocked on a human action
//! (the fakecloud sign-in fixture) — the run pauses
//! `waiting_human`, other branches finish first, and a resume
//! after the human acts completes the task; (d) a permanently
//! failing subtask — bounded attempts, then an honest
//! `waiting_human` stop that never claims completion; (e) a
//! verification BLOCK whose gaps become new subtasks and the
//! task completes on the second round; (f) a token-budget cap
//! stop — honest NOT-complete; (g) a human-only track answered
//! at resume; (h) a `--check` evidence path with the fix-up
//! fallback after a failed verification.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use open_agent_harness::autonomous::AutoState;
use serde_json::json;

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oah-auto-it-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Isolate the child from real config/credentials (same pattern
/// as tests/loop.rs), with the data dir pinned inside the temp
/// dir so traces/artifacts/outcomes land there too.
fn clean_env(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home);
    cmd.env_remove("XDG_CONFIG_HOME");
    cmd.env("XDG_DATA_HOME", home.join("xdg-data"));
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

/// Run a child with piped stdin and a hard deadline (pattern
/// from tests/human_waits.rs), so a stuck process fails the
/// test instead of hanging the suite.
fn run_with_stdin(mut cmd: Command, input: &str, timeout_secs: u64) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn oah");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    drop(child.stdin.take());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => return child.wait_with_output().expect("collect output"),
            None => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "oah did not exit within {timeout_secs}s"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

fn write_script(dir: &Path, name: &str, steps: serde_json::Value) -> PathBuf {
    let script = dir.join(name);
    std::fs::write(&script, serde_json::to_string(&steps).unwrap()).unwrap();
    script
}

fn text_step(text: &str) -> serde_json::Value {
    json!({"text": text, "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001})
}

fn bash_step(command: &str) -> serde_json::Value {
    json!({
        "tool_calls": [{"name": "bash", "input": {"command": command}}],
        "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001
    })
}

/// A planner step carrying a swarm plan with the given tracks.
fn plan_step(tracks: serde_json::Value) -> serde_json::Value {
    let plan = json!({"tracks": tracks, "verifiers": 1});
    text_step(&format!(
        "Here is the plan.\n\n```json\n{}\n```\n\n```json\n{{\"assumptions\": []}}\n```",
        serde_json::to_string(&plan).unwrap()
    ))
}

fn track_json(name: &str, blocked_by: &[&str]) -> serde_json::Value {
    json!({
        "name": name,
        "task": format!("do {name}"),
        "owned_files": [],
        "done_criteria": format!("{name} done"),
        "blocked_by": blocked_by,
    })
}

fn auto_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, dir);
    cmd.current_dir(dir);
    cmd
}

fn run_auto(dir: &Path, script: &Path, session: &Path, extra: &[&str], stdin: &str) -> Output {
    let mut cmd = auto_cmd(dir);
    cmd.arg("auto")
        .arg("Build the thing")
        .args(["--provider", "fake", "--script"])
        .arg(script)
        .arg("--session")
        .arg(session)
        .args(extra);
    run_with_stdin(cmd, stdin, 120)
}

fn load_state(session: &Path) -> AutoState {
    AutoState::load(&AutoState::state_path_for(session)).unwrap()
}

// ---------------------------------------------------------------------------
// (a) Multi-track task: parallel frontier, then a dependent wave
// ---------------------------------------------------------------------------

#[test]
fn auto_completes_across_waves_with_parallel_frontier() {
    let dir = temp_dir("waves");
    let script = write_script(
        &dir,
        "script.json",
        json!([
            plan_step(json!([
                track_json("alpha", &[]),
                track_json("beta", &[]),
                track_json("gamma", &["alpha", "beta"]),
            ])),
            text_step("track implemented"),
            text_step("track implemented"),
            text_step("gamma implemented"),
            text_step("All work checks out. VERDICT: PASS"),
        ]),
    );
    let session = dir.join("sess.jsonl");
    let out = run_auto(&dir, &script, &session, &[], "");
    let text = combined(&out);
    assert!(out.status.success(), "auto should complete:\n{text}");
    assert!(text.contains("COMPLETE — verification passed"), "{text}");
    assert!(
        text.contains("caps: rounds ≤ 8"),
        "caps banner printed: {text}"
    );
    // The parallel frontier ran as one wave naming both tracks.
    assert!(
        text.contains("wave 1: alpha, beta"),
        "parallel wave: {text}"
    );
    assert!(text.contains("wave 2: gamma"), "dependent wave: {text}");
    let state = load_state(&session);
    assert_eq!(state.status.as_str(), "completed");
    assert!(state.all_done());
    assert_eq!(state.verifications.len(), 1);
    assert!(state.verifications[0].passed);
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// (b) A subtask fails once (circuit breaker), is retried, completes
// ---------------------------------------------------------------------------

#[test]
fn auto_retries_a_failed_subtask_and_completes() {
    let dir = temp_dir("retry");
    // `flaky` is chained behind `base` so each wave has exactly
    // one worker and the shared script queue stays deterministic.
    // Attempt 1: three consecutive failing bash steps trip the
    // child loop's circuit breaker (max_consecutive_errors = 3).
    let fail = bash_step("false");
    let script = write_script(
        &dir,
        "script.json",
        json!([
            plan_step(json!([
                track_json("base", &[]),
                track_json("flaky", &["base"]),
            ])),
            text_step("base done"),
            fail,
            fail,
            fail,
            text_step("flaky fixed on the second approach"),
            text_step("All work checks out. VERDICT: PASS"),
        ]),
    );
    let session = dir.join("sess.jsonl");
    let out = run_auto(&dir, &script, &session, &[], "");
    let text = combined(&out);
    assert!(
        out.status.success(),
        "auto should complete after the retry:\n{text}"
    );
    assert!(
        text.contains("will retry with a changed approach"),
        "retry announced: {text}"
    );
    assert!(text.contains("COMPLETE — verification passed"), "{text}");
    let state = load_state(&session);
    let flaky = state.track("flaky").unwrap();
    assert_eq!(flaky.attempts, 1, "one failed attempt recorded");
    assert_eq!(
        flaky.status,
        open_agent_harness::autonomous::TrackStatus::Done
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// (c) Human block: pause, other branches finish, resume completes
// ---------------------------------------------------------------------------

struct CloudFixture {
    root: PathBuf,
    bin: PathBuf,
    marker: PathBuf,
}

/// The fakecloud fixture (same shape as tests/human_waits.rs):
/// fails with the gcloud reauthentication error until the
/// marker file — the human signing in — exists.
fn cloud_fixture(tag: &str) -> CloudFixture {
    let root = temp_dir(tag);
    let bin_dir = root.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(root.join("work")).unwrap();
    let marker = root.join("signed-in");
    let bin = bin_dir.join("fakecloud");
    let script = format!(
        "#!/bin/sh\n\
         if [ -f \"{marker}\" ]; then\n\
         \x20 echo \"fake-instance-1   READY    us-central1\"\n\
         \x20 exit 0\n\
         fi\n\
         echo \"ERROR: (gcloud.alloydb.instances.list) There was a problem refreshing your current auth tokens:\" >&2\n\
         echo \"Reauthentication failed. cannot prompt during non-interactive execution.\" >&2\n\
         echo \"Please run:\" >&2\n\
         echo \"\" >&2\n\
         echo \"  \\$ gcloud auth login\" >&2\n\
         echo \"\" >&2\n\
         echo \"to obtain new credentials.\" >&2\n\
         exit 1\n",
        marker = marker.display()
    );
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    CloudFixture { root, bin, marker }
}

#[test]
fn auto_pauses_on_a_human_block_and_resume_completes() {
    let fx = cloud_fixture("humanblock");
    let list_cmd = format!(
        "{} alloydb instances list --region us-central1",
        fx.bin.display()
    );
    // prep runs first (deploy is chained behind it, keeping the
    // script order deterministic); deploy's worker hits the
    // sign-in wall.
    let script = write_script(
        &fx.root,
        "script.json",
        json!([
            plan_step(json!([
                track_json("prep", &[]),
                track_json("deploy", &["prep"]),
            ])),
            text_step("prep done"),
            bash_step(&list_cmd),
        ]),
    );
    let session = fx.root.join("sess.jsonl");
    let out = run_auto(&fx.root, &script, &session, &[], "");
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "a human block exits 2:\n{text}");
    assert!(text.contains("WAITING ON A HUMAN"), "{text}");
    assert!(
        text.contains("gcloud auth login"),
        "the ask names the action: {text}"
    );
    assert!(
        text.contains("oah auto --resume"),
        "the resume command is printed: {text}"
    );
    // The other branch finished first.
    let state = load_state(&session);
    assert_eq!(state.status.as_str(), "waiting_human");
    assert_eq!(
        state.track("prep").unwrap().status,
        open_agent_harness::autonomous::TrackStatus::Done
    );
    assert_eq!(
        state.track("deploy").unwrap().status,
        open_agent_harness::autonomous::TrackStatus::HumanBlocked
    );
    // The session carries the pending wait in the standard shape.
    let pending = open_agent_harness::session::pending_human_wait(&session)
        .expect("pending wait recorded in the session");
    assert_eq!(pending.instructions, "gcloud auth login");

    // The human does their part, out of band.
    std::fs::write(&fx.marker, "signed in").unwrap();

    // Resume: Enter at the panel (done) retries the blocked
    // command through the registry; the track then re-runs and
    // verification passes.
    let script2 = write_script(
        &fx.root,
        "script2.json",
        json!([
            text_step("deployed — the instance list is live"),
            text_step("All work checks out. VERDICT: PASS"),
        ]),
    );
    let mut cmd = auto_cmd(&fx.root);
    cmd.arg("auto")
        .arg("--resume")
        .arg(&session)
        .args(["--provider", "fake", "--script"])
        .arg(&script2);
    let out = run_with_stdin(cmd, "\n", 120);
    let text = combined(&out);
    assert!(
        out.status.success(),
        "resume should complete the task:\n{text}"
    );
    assert!(text.contains("human wait resolved"), "{text}");
    assert!(text.contains("COMPLETE — verification passed"), "{text}");
    let session_text = std::fs::read_to_string(&session).unwrap();
    assert!(
        session_text.contains("fake-instance-1"),
        "the retried command's real output is in the session: {session_text}"
    );
    assert!(open_agent_harness::session::pending_human_wait(&session).is_none());
    let state = load_state(&session);
    assert_eq!(state.status.as_str(), "completed");
    std::fs::remove_dir_all(&fx.root).ok();
}

// ---------------------------------------------------------------------------
// (d) Permanently failing subtask: bounded attempts, honest stop
// ---------------------------------------------------------------------------

#[test]
fn auto_stops_honestly_when_a_subtask_never_succeeds() {
    let dir = temp_dir("hopeless");
    let fail = bash_step("false");
    let script = write_script(
        &dir,
        "script.json",
        json!([
            plan_step(json!([track_json("hopeless", &[])])),
            fail,
            fail,
            fail, // attempt 1: circuit breaker
            fail,
            fail,
            fail, // attempt 2: circuit breaker
        ]),
    );
    let session = dir.join("sess.jsonl");
    let out = run_auto(&dir, &script, &session, &["--max-attempts", "2"], "");
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(
        text.contains("WAITING ON A HUMAN"),
        "escalates to the human: {text}"
    );
    assert!(
        !text.contains("COMPLETE — verification passed"),
        "never claims completion: {text}"
    );
    let state = load_state(&session);
    assert_eq!(state.status.as_str(), "waiting_human");
    let t = state.track("hopeless").unwrap();
    assert_eq!(t.attempts, 2, "attempts bounded by the cap");
    assert_eq!(
        t.status,
        open_agent_harness::autonomous::TrackStatus::Exhausted
    );
    match &state.ask {
        Some(open_agent_harness::autonomous::AutoAsk::DecisionNeeded {
            track, attempts, ..
        }) => {
            assert_eq!(track, "hopeless");
            assert_eq!(*attempts, 2);
        }
        other => panic!("expected a DecisionNeeded ask, got {other:?}"),
    }
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// (e) Verification BLOCK → gaps become subtasks → round 2 completes
// ---------------------------------------------------------------------------

#[test]
fn auto_replans_from_verification_gaps_and_completes() {
    let dir = temp_dir("gaps");
    let delta = json!({"tracks": [track_json("widget", &[])], "verifiers": 1});
    let script = write_script(
        &dir,
        "script.json",
        json!([
            plan_step(json!([track_json("build", &[])])),
            text_step("built — but no widget"),
            text_step("The build lacks the widget. VERDICT: BLOCK\nGAPS:\n- the widget is missing"),
            text_step(&format!(
                "Delta plan.\n\n```json\n{}\n```",
                serde_json::to_string(&delta).unwrap()
            )),
            text_step("widget added"),
            text_step("Everything is in place now. VERDICT: PASS"),
        ]),
    );
    let session = dir.join("sess.jsonl");
    let out = run_auto(&dir, &script, &session, &[], "");
    let text = combined(&out);
    assert!(
        out.status.success(),
        "auto should complete on round 2:\n{text}"
    );
    assert!(text.contains("verification FAILED"), "{text}");
    assert!(text.contains("replanned"), "{text}");
    assert!(text.contains("COMPLETE — verification passed"), "{text}");
    let state = load_state(&session);
    assert_eq!(state.round, 2);
    assert_eq!(state.verifications.len(), 2);
    assert!(!state.verifications[0].passed);
    assert!(state.verifications[1].passed);
    assert_eq!(
        state.track("widget").unwrap().status,
        open_agent_harness::autonomous::TrackStatus::Done
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// (f) Budget cap: honest NOT-complete stop
// ---------------------------------------------------------------------------

#[test]
fn auto_stops_on_the_token_budget_cap() {
    let dir = temp_dir("budget");
    let big = json!({"text": "expensive partial work", "input_tokens": 500, "output_tokens": 5, "cost_usd": 0.001});
    let script = write_script(
        &dir,
        "script.json",
        json!([
            plan_step(json!([track_json("alpha", &[]), track_json("beta", &[])])),
            big,
            big,
        ]),
    );
    let session = dir.join("sess.jsonl");
    let out = run_auto(&dir, &script, &session, &["--budget-tokens", "100"], "");
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "a cap stop exits 2:\n{text}");
    assert!(text.contains("STOPPED BY CAP (token budget)"), "{text}");
    assert!(text.contains("task NOT complete"), "{text}");
    assert!(!text.contains("COMPLETE — verification passed"), "{text}");
    let state = load_state(&session);
    assert_eq!(state.status.as_str(), "cap_stop");
    assert_eq!(state.cap.as_deref(), Some("token budget"));
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// (g) A human-only track: no worker spawned; resume answers it
// ---------------------------------------------------------------------------

#[test]
fn auto_human_only_track_waits_and_resume_answers() {
    let dir = temp_dir("humanonly");
    let mut paperwork = track_json("paperwork", &[]);
    paperwork["human_only"] = json!(true);
    let script = write_script(
        &dir,
        "script.json",
        json!([
            plan_step(json!([track_json("code", &[]), paperwork])),
            text_step("code done"),
        ]),
    );
    let session = dir.join("sess.jsonl");
    let out = run_auto(&dir, &script, &session, &[], "");
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains("WAITING ON A HUMAN"), "{text}");
    assert!(
        text.contains("human-only"),
        "the ask names the human-only track: {text}"
    );
    let state = load_state(&session);
    assert_eq!(
        state.track("code").unwrap().status,
        open_agent_harness::autonomous::TrackStatus::Done,
        "the independent branch finished first"
    );

    // Resume: the human answers "done" (they did the procedure),
    // then verification runs and passes.
    let script2 = write_script(
        &dir,
        "script2.json",
        json!([text_step("Everything checks out. VERDICT: PASS")]),
    );
    let mut cmd = auto_cmd(&dir);
    cmd.arg("auto")
        .arg("--resume")
        .arg(&session)
        .args(["--provider", "fake", "--script"])
        .arg(&script2);
    let out = run_with_stdin(cmd, "done\n", 120);
    let text = combined(&out);
    assert!(out.status.success(), "resume should complete:\n{text}");
    assert!(text.contains("COMPLETE — verification passed"), "{text}");
    let state = load_state(&session);
    let pw = state.track("paperwork").unwrap();
    assert_eq!(pw.status, open_agent_harness::autonomous::TrackStatus::Done);
    assert_eq!(
        pw.note.as_deref(),
        Some("completed by the human out-of-band")
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// (h) --check evidence: first verification fails, fix-up completes it
// ---------------------------------------------------------------------------

#[test]
fn auto_check_failure_becomes_a_fixup_and_then_passes() {
    let dir = temp_dir("checkfix");
    // The check fails its first run and passes afterwards
    // (counter file), like the loop tests' flaky check.
    let check = "#!/bin/sh\n\
        f=\"./check-count\"\n\
        n=0; [ -f \"$f\" ] && n=$(cat \"$f\")\n\
        n=$((n+1)); echo \"$n\" > \"$f\"\n\
        if [ \"$n\" -lt 2 ]; then echo \"boom: still broken\"; exit 1; fi\n\
        echo \"all green\"; exit 0\n";
    std::fs::write(dir.join("check.sh"), check).unwrap();
    let script = write_script(
        &dir,
        "script.json",
        json!([
            plan_step(json!([track_json("build", &[])])),
            text_step("built"),
            // The replanner returns prose with no plan: the
            // driver must fall back to a synthesized fix-up track.
            text_step("I have thoughts but no plan format."),
            text_step("fix-up applied"),
        ]),
    );
    let session = dir.join("sess.jsonl");
    let out = run_auto(&dir, &script, &session, &["--check", "sh ./check.sh"], "");
    let text = combined(&out);
    assert!(
        out.status.success(),
        "auto should complete once the check passes:\n{text}"
    );
    assert!(text.contains("fix-up track added: fixup-2"), "{text}");
    assert!(text.contains("COMPLETE — verification passed"), "{text}");
    let state = load_state(&session);
    assert_eq!(state.round, 2);
    assert_eq!(state.verifications.len(), 2);
    assert!(!state.verifications[0].passed);
    assert!(state.verifications[1].passed);
    assert!(state.verifications[0].source.contains("check:"));
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// Caps fail closed; a completed run refuses to resume
// ---------------------------------------------------------------------------

#[test]
fn auto_zero_cap_is_a_hard_error() {
    let dir = temp_dir("zerocap");
    let script = write_script(&dir, "script.json", json!([text_step("x")]));
    let session = dir.join("sess.jsonl");
    let out = run_auto(&dir, &script, &session, &["--max-rounds", "0"], "");
    let text = combined(&out);
    assert!(!out.status.success(), "a zero cap must fail:\n{text}");
    assert!(text.contains("max_rounds must be at least 1"), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn auto_run_until_done_alias_completes() {
    let dir = temp_dir("alias");
    let script = write_script(
        &dir,
        "script.json",
        json!([
            plan_step(json!([track_json("only", &[])])),
            text_step("done"),
            text_step("VERDICT: PASS"),
        ]),
    );
    let session = dir.join("sess.jsonl");
    let mut cmd = auto_cmd(&dir);
    cmd.args(["run", "--until-done", "Build the thing"])
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--session")
        .arg(&session);
    let out = run_with_stdin(cmd, "", 120);
    let text = combined(&out);
    assert!(
        out.status.success(),
        "--until-done should complete:\n{text}"
    );
    assert!(text.contains("COMPLETE — verification passed"), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}
