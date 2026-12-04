//! Integration tests for agent teams at the CLI surface:
//! `oah run` with `[team] enabled = true` (spawn during a run,
//! rollup into the trace, `oah run --eval` still grading), the
//! `oah agents` inspection command, and the chat REPL's team
//! commands (`/agents`, `/focus`, `/ask`) driven over stdin.
//!
//! No real model calls: everything runs on the scripted fake
//! provider in a child `oah` process with an isolated HOME.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oah-team-it-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Isolate the child from real config/credentials (same pattern
/// as tests/orchestrator.rs).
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

const TEAM_TOML: &str = "[team]\nenabled = true\n";

/// Run a child with piped stdin and a hard deadline, so a stuck
/// REPL fails the test instead of hanging the suite.
fn run_with_stdin(mut cmd: Command, input: &str, timeout_secs: u64) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait().unwrap() {
            Some(_) => return child.wait_with_output().unwrap(),
            None => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "child did not exit within {timeout_secs}s"
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

#[test]
fn run_with_team_rolls_up_and_agents_cli_inspects() {
    let dir = temp_dir("run");
    std::fs::write(dir.join("oah.toml"), TEAM_TOML).unwrap();
    // Lead call 1 spawns alice; alice's run and the lead's second
    // call then consume the two text steps in either order (both
    // are plain text, so the outcome is deterministic).
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[
          {"tool_calls": [{"name": "team", "input": {"verb": "spawn", "name": "alice", "task": "do the subtask"}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "alice did the subtask", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "lead done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}
        ]"#,
    )
    .unwrap();
    let session = dir.join("sess.jsonl");
    let trace_out = dir.join("trace.json");
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("run")
        .arg("coordinate a small team")
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--session")
        .arg(&session)
        .arg("--trace-out")
        .arg(&trace_out)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "run should succeed:\n{text}");
    assert!(text.contains("spend by agent: alice"), "{text}");
    // The exported trace carries the team span with alice's own
    // trace nested, and the team meta summary.
    let trace = std::fs::read_to_string(&trace_out).unwrap();
    assert!(trace.contains("\"name\":\"team\""), "{trace}");
    assert!(trace.contains("team-agent:alice"), "{trace}");
    assert!(trace.contains("\"team\""), "{trace}");

    // `oah agents` reads the persisted team dir: roster + board +
    // blackboard, no model calls.
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("agents")
        .arg("--session")
        .arg(&session)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "agents should succeed:\n{text}");
    assert!(text.contains("alice"), "{text}");
    assert!(text.contains("waiting_input"), "{text}");
    assert!(text.contains("result:alice"), "{text}");

    // A session with no team is reported as such, not an error.
    let plain = dir.join("plain.jsonl");
    std::fs::write(&plain, "").unwrap();
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("agents")
        .arg("--session")
        .arg(&plain)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("no agent team was recorded"), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn chat_team_commands_focus_and_ask() {
    let dir = temp_dir("chat");
    std::fs::write(dir.join("oah.toml"), TEAM_TOML).unwrap();
    // One shared script queue (alice runs on the session model).
    // Determinism comes from synchronization, not timing: step 2
    // is a blocking `team ask`, and the user's own /ask later is
    // also blocking — an ask only returns once the answering run
    // has finished, so alice is guaranteed idle (waiting_input)
    // when /agents and the focused follow-up run, in every
    // interleaving:
    // - If the lead draws step 2, it asks alice; her run answers
    //   (live, absorbed, or via a resume) with step 3, and the
    //   lead ends its turn with step 4.
    // - If alice draws step 2, asking herself is refused and her
    //   run continues; she and the lead draw steps 3 and 4 (both
    //   text) in some order and both runs end.
    // The user's /ask then resumes her again (or answers from
    // her final text), and the focused follow-up resumes her
    // once more. Steps 4 and 5 carry the same reply text: both
    // asks can each consume a resume step, and whichever one the
    // user's /ask (or the roster's result line) surfaces, the
    // reply text reaches the output. Steps 6-8 pad the tail so
    // the follow-up's resume never hits an exhausted script
    // (worst case total consumption is 7 calls).
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[
          {"tool_calls": [{"name": "team", "input": {"verb": "spawn", "name": "alice", "task": "greet the user"}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"tool_calls": [{"name": "team", "input": {"verb": "ask", "to": "alice", "text": "are you ready?"}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "alice standing by", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "alice reply: fine thanks", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "alice reply: fine thanks", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "alice followup done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "alice followup done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "alice followup done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}
        ]"#,
    )
    .unwrap();
    let session = dir.join("chat.jsonl");
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    cmd.current_dir(&dir)
        .arg("chat")
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--session")
        .arg(&session);
    let input = "start the team\n/ask alice how are you?\n/agents\n/focus alice\none more thing\n/focus lead\n/exit\n";
    let out = run_with_stdin(cmd, input, 60);
    let text = combined(&out);
    assert!(out.status.success(), "chat should exit 0:\n{text}");
    // /ask printed alice's reply ("alice: <her answer>" — the
    // answer is her final text on the absorbed path, or the
    // resume step on the idle path; both start "alice: alice").
    assert!(text.contains("alice: alice"), "{text}");
    // A resume happened for either /ask or the focused follow-up,
    // printing the reply step.
    assert!(text.contains("alice reply: fine thanks"), "{text}");
    // /agents printed the roster with alice on it. (Her exact
    // state at that instant — waiting_input vs a resume run the
    // /ask itself started — is a scheduling detail; the settled
    // waiting_input state is asserted deterministically in the
    // `oah run` + `oah agents` test above, where the run waits
    // for the team to go idle before printing.)
    assert!(text.contains("- alice ["), "{text}");
    // The focus prompt marker showed while focused.
    assert!(text.contains("[alice]> "), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn agents_clean_removes_finished_worktree_and_keeps_branch() {
    // Needs git; skip honestly where it is unavailable.
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let dir = temp_dir("worktree");
    // A real git repo with one committed file.
    git_in(&dir, &["init", "-q"]);
    std::fs::write(dir.join("README.md"), "# repo\n").unwrap();
    git_in(&dir, &["add", "."]);
    git_in(
        &dir,
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "-m",
            "base",
        ],
    );
    // Alice is pinned to fake:alice-m, resolvable via the
    // [models] fallback pair — so her provider instance has its
    // own script queue. Step 2's bash commits only on alice's
    // branch (the lead runs it too, on the repo's default branch,
    // where the branch check makes it a no-op).
    std::fs::write(
        dir.join("oah.toml"),
        "[team]\nenabled = true\n\n[models]\nfallback = \"fake:alice-m\"\n",
    )
    .unwrap();
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[
          {"tool_calls": [{"name": "team", "input": {"verb": "spawn", "name": "alice", "task": "do the work", "model": "fake:alice-m"}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"tool_calls": [{"name": "bash", "input": {"command": "if [ \"$(git rev-parse --abbrev-ref HEAD)\" = \"oah-team/alice\" ]; then echo team-work > wt.txt && git add wt.txt && git -c user.email=a@a -c user.name=a commit -q -m team-work; fi"}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}
        ]"#,
    )
    .unwrap();
    let session = dir.join("sess.jsonl");
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("run")
        .arg("coordinate a small team")
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--session")
        .arg(&session)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "run should succeed:\n{text}");
    // Her commit landed on her branch, never in the main tree.
    assert!(!dir.join("wt.txt").exists(), "main tree must stay clean");
    assert_eq!(
        git_in(&dir, &["show", "oah-team/alice:wt.txt"]),
        "team-work"
    );
    let team_dir = dir.join("sess.team");
    let wt_path = team_dir.join("worktrees").join("alice");
    assert!(wt_path.exists(), "worktree is kept after the run");

    // `oah agents` shows her branch.
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("agents")
        .arg("--session")
        .arg(&session)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(text.contains("branch: oah-team/alice"), "{text}");

    // `--clean` removes the worktree and keeps the branch (it
    // carries a commit).
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("agents")
        .arg("--clean")
        .arg("--session")
        .arg(&session)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "clean should succeed:\n{text}");
    assert!(
        text.contains("alice: worktree removed; branch oah-team/alice kept (1 commit(s)"),
        "{text}"
    );
    assert!(!wt_path.exists(), "worktree dir removed");
    assert_eq!(
        git_in(&dir, &["rev-parse", "--verify", "refs/heads/oah-team/alice"]).len(),
        40,
        "branch kept"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn provisioning_recorded_at_spawn_and_shown_by_agents_cli() {
    // Needs git for worktree isolation; skip honestly where it
    // is unavailable.
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let dir = temp_dir("provision");
    git_in(&dir, &["init", "-q"]);
    std::fs::write(dir.join("README.md"), "# repo\n").unwrap();
    git_in(&dir, &["add", "."]);
    git_in(
        &dir,
        &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "base"],
    );
    std::fs::write(dir.join("oah.toml"), TEAM_TOML).unwrap();
    // Seed the memory store under the child's data dir: one
    // record whose summary shares tokens with alice's task
    // only. The data dir is pinned via XDG_DATA_HOME below
    // (honored on every platform, src/paths.rs) — the platform
    // defaults differ per OS, so seeding at a Linux-spelled
    // path under HOME would be invisible to the child on
    // macOS.
    let mem_dir = dir.join("xdg-data").join("oah");
    std::fs::create_dir_all(&mem_dir).unwrap();
    std::fs::write(
        mem_dir.join("memory.jsonl"),
        "{\"id\":\"mem-seed-1\",\"source_session\":\"s0\",\"source_run\":\"r0\",\"summary\":\"quixotic zebra juggling lessons for beginners\",\"verdict\":null,\"files\":[],\"failure_signature\":null,\"created_at\":1700000000.0}\n",
    )
    .unwrap();
    // Lead spawns alice (task overlaps the seeded memory) and bob
    // (task shares no tokens with it). BOTH spawns ride in the
    // lead's first response, and that is load-bearing: the
    // scripted provider serves steps from one shared queue to
    // whichever agent asks next, a spawned member starts asking
    // immediately, and a spawn step consumed by a member is
    // refused (only the lead can spawn) — so as two separate
    // steps, the second spawn raced the first member's first
    // request, and when the member won, bob was never spawned
    // and this test flaked on "bob in roster". In one response
    // no member exists yet when the spawn calls are served, and
    // both registrations complete inside the lead's first turn.
    // The three text steps are then consumed by alice, bob, and
    // the lead in some order — all plain text, so the outcome is
    // deterministic.
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[
          {"tool_calls": [{"name": "team", "input": {"verb": "spawn", "name": "alice", "task": "teach quixotic zebra juggling"}}, {"name": "team", "input": {"verb": "spawn", "name": "bob", "task": "write parser documentation"}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "member done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "member done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "lead done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}
        ]"#,
    )
    .unwrap();
    let session = dir.join("sess.jsonl");
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    cmd.env("XDG_DATA_HOME", dir.join("xdg-data"));
    let out = cmd
        .current_dir(&dir)
        .arg("run")
        .arg("coordinate the provisioning test")
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--session")
        .arg(&session)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "run should succeed:\n{text}");

    // The persisted roster carries both provisioning records.
    let team_json = std::fs::read_to_string(dir.join("sess.team").join("team.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&team_json).unwrap();
    let agents = v["agents"].as_array().unwrap();
    let get = |name: &str| {
        agents
            .iter()
            .find(|a| a["name"] == name)
            .unwrap_or_else(|| panic!("{name} in roster"))
    };
    let alice = &get("alice")["provisioning"];
    assert_eq!(alice["knowledge"]["memories"][0]["id"], "mem-seed-1", "{alice}");
    assert!(
        alice["knowledge"]["memories"][0]["title"]
            .as_str()
            .unwrap()
            .starts_with("quixotic zebra juggling"),
        "{alice}"
    );
    assert_eq!(alice["access"]["branch"], "oah-team/alice", "{alice}");
    assert_eq!(alice["access"]["isolated"], true, "{alice}");
    assert!(
        alice["tools"]["names"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == "context"),
        "{alice}"
    );
    // Bob's recall found nothing: the section is present with an
    // explicit empty list, never omitted.
    let bob = &get("bob")["provisioning"];
    assert_eq!(bob["knowledge"]["memories"], serde_json::json!([]), "{bob}");

    // `oah agents --provision <name>` renders all three pillars.
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("agents")
        .arg("--provision")
        .arg("alice")
        .arg("--session")
        .arg(&session)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "agents --provision should succeed:\n{text}");
    for needle in ["ACCESS", "KNOWLEDGE", "TOOLS", "mem-seed-1", "oah-team/alice"] {
        assert!(text.contains(needle), "missing {needle}:\n{text}");
    }
    // Bob's rendering states the empty recall in words; an
    // unknown name is reported, not an error.
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("agents")
        .arg("--provision")
        .arg("bob")
        .arg("--session")
        .arg(&session)
        .output()
        .unwrap();
    assert!(combined(&out).contains("recall returned nothing"), "{}", combined(&out));
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("agents")
        .arg("--provision")
        .arg("carol")
        .arg("--session")
        .arg(&session)
        .output()
        .unwrap();
    assert!(combined(&out).contains("no team agent named 'carol'"), "{}", combined(&out));
    std::fs::remove_dir_all(&dir).ok();
}

/// The stub `oae` from tests/eval.rs: prints `$STUB_OUTPUT` and
/// copies the `--traces` file to `$STUB_TRACE_COPY`.
fn write_stub_oae(dir: &Path) -> PathBuf {
    let stub = dir.join("oae");
    let script = "#!/bin/sh\n\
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
fn run_eval_still_grades_a_team_run() {
    let dir = temp_dir("eval");
    std::fs::write(dir.join("oah.toml"), TEAM_TOML).unwrap();
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[
          {"tool_calls": [{"name": "team", "input": {"verb": "spawn", "name": "alice", "task": "do the subtask"}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "alice did the subtask", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "lead done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}
        ]"#,
    )
    .unwrap();
    let stub = write_stub_oae(&dir);
    let trace_copy = dir.join("trace-copy.jsonl");
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .arg("run")
        .arg("coordinate a small team")
        .args(["--provider", "fake", "--script"])
        .arg(&script)
        .arg("--eval")
        .env("OAH_OAE_PATH", &stub)
        .env(
            "STUB_OUTPUT",
            "resolved: 100% (1/1 runs, 1 tasks)\ntotal cost: $0.01 · cost per resolved: $0.01\n tool_called: 1/1 passed, 0 not assessed\n",
        )
        .env("STUB_TRACE_COPY", &trace_copy)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "eval'd run should exit 0:\n{text}");
    assert!(text.contains("eval: 1/1 resolved"), "{text}");
    assert!(text.contains("PASS"), "{text}");
    // The trace the evaluator graded contains the team span — the
    // eval really graded the team run, not just the lead's half.
    let graded = std::fs::read_to_string(&trace_copy).unwrap();
    assert!(graded.contains("team-agent:alice"), "{graded}");
    std::fs::remove_dir_all(&dir).ok();
}
