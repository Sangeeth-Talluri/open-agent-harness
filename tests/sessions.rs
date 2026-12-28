//! Integration tests for `oah sessions` (list + resume by
//! number) and `oah chat --resume <n>` at the CLI surface.
//! Fixture session files are written into an isolated
//! XDG_DATA_HOME; chat runs use the demo fallback provider
//! (clean env, no keys) and exit via /exit on stdin — no real
//! model calls.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use open_agent_harness::humanwait::HumanBlock;
use open_agent_harness::session::{list_sessions_in, SessionEvent, SessionWriter};
use open_agent_harness::types::Message;

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oah-sessions-it-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Isolate the child from real config/credentials (same pattern
/// as tests/loop.rs), with the data dir pinned via XDG_DATA_HOME
/// so the sessions dir lands in the fixture.
fn clean_env(cmd: &mut Command, home: &Path, data: &Path) {
    cmd.env("HOME", home);
    cmd.env_remove("XDG_CONFIG_HOME");
    cmd.env("XDG_DATA_HOME", data);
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
/// from tests/team.rs), so a stuck chat fails instead of
/// hanging the suite.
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

fn msg(message: Message) -> SessionEvent {
    SessionEvent::Message { message }
}

/// Write a fixture session file and pin its mtime (epoch secs),
/// so list ordering is deterministic.
fn write_session(dir: &Path, name: &str, events: &[SessionEvent], mtime_secs: u64) -> PathBuf {
    let path = dir.join(name);
    let mut w = SessionWriter::create(&path).unwrap();
    for e in events {
        w.write_event(e).unwrap();
    }
    drop(w);
    let f = std::fs::File::open(&path).unwrap();
    f.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(mtime_secs))
        .unwrap();
    path
}

/// A fixture home + data dir with a populated sessions dir:
/// three valid sessions (newest = session-c) and one corrupt
/// file. Returns (root, home, data).
fn fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = temp_dir(tag);
    let home = root.join("home");
    let data = root.join("data");
    let sessions = data.join("oah").join("sessions");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&sessions).unwrap();
    let base = 1_796_000_000u64;
    write_session(
        &sessions,
        "session-a.jsonl",
        &[
            msg(Message::user_text("oldest task")),
            msg(Message::assistant_text("done")),
        ],
        base + 100,
    );
    write_session(
        &sessions,
        "session-b.jsonl",
        &[
            msg(Message::user_text("middle task")),
            msg(Message::assistant_text("ok")),
            msg(Message::user_text("follow up")),
        ],
        base + 200,
    );
    write_session(
        &sessions,
        "session-c.jsonl",
        &[msg(Message::user_text("newest task"))],
        base + 300,
    );
    // Corrupt from the first line: listed, count unknown.
    std::fs::write(sessions.join("broken.jsonl"), "this is not a session\n").unwrap();
    let f = std::fs::File::open(sessions.join("broken.jsonl")).unwrap();
    f.set_modified(
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(base + 400),
    )
    .unwrap();
    // Ignored by the list.
    std::fs::write(sessions.join("notes.txt"), "not a session").unwrap();
    (root, home, data)
}

fn oah(home: &Path, data: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, home, data);
    cmd.current_dir(cwd);
    cmd
}

#[test]
fn sessions_list_orders_numbers_and_marks_corrupt() {
    let (root, home, data) = fixture("list");
    let out = oah(&home, &data, &home).arg("sessions").output().unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        !stdout.contains('\x1b'),
        "piped sessions list must be plain:\n{stdout}"
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "3 valid + 1 corrupt, notes.txt ignored:\n{stdout}");
    // Newest first: the corrupt file has the newest mtime, then
    // c, b, a. Numbers are 1-based in that order.
    assert!(lines[0].starts_with("1 "), "line: {}", lines[0]);
    assert!(lines[0].contains("? msgs"), "corrupt count unknown: {}", lines[0]);
    assert!(
        lines[0].contains("(unreadable session file)"),
        "corrupt marker: {}",
        lines[0]
    );
    assert!(lines[0].contains("broken.jsonl"), "line: {}", lines[0]);
    assert!(lines[1].starts_with("2 "), "line: {}", lines[1]);
    assert!(lines[1].contains("1 msgs"), "line: {}", lines[1]);
    assert!(lines[1].contains("newest task"), "line: {}", lines[1]);
    assert!(lines[1].contains("session-c.jsonl"), "line: {}", lines[1]);
    assert!(lines[2].starts_with("3 "), "line: {}", lines[2]);
    assert!(lines[2].contains("3 msgs"), "line: {}", lines[2]);
    assert!(lines[2].contains("middle task"), "line: {}", lines[2]);
    assert!(lines[3].starts_with("4 "), "line: {}", lines[3]);
    assert!(lines[3].contains("2 msgs"), "line: {}", lines[3]);
    assert!(lines[3].contains("oldest task"), "line: {}", lines[3]);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn sessions_list_empty_dir_is_a_clear_message() {
    let root = temp_dir("empty");
    let home = root.join("home");
    let data = root.join("data");
    std::fs::create_dir_all(&home).unwrap();
    // No sessions dir at all under the data dir.
    let out = oah(&home, &data, &home).arg("sessions").output().unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("no sessions yet"), "{text}");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn sessions_resume_by_number_starts_chat_resumed() {
    let (root, home, data) = fixture("resume");
    let mut cmd = oah(&home, &data, &home);
    cmd.args(["sessions", "resume", "2"]);
    let out = run_with_stdin(cmd, "/exit\n", 60);
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    // #2 is session-c (the corrupt broken.jsonl is #1).
    assert!(
        text.contains("resumed 1 messages from"),
        "resumed-count line:\n{text}"
    );
    assert!(text.contains("session-c.jsonl"), "{text}");
    assert!(
        text.contains("this is session #2"),
        "chat start names the session number:\n{text}"
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn resume_number_out_of_range_is_a_clear_error() {
    let (root, home, data) = fixture("range");
    for args in [
        vec!["sessions", "resume", "9"],
        vec!["sessions", "resume", "0"],
        vec!["chat", "--resume", "9"],
    ] {
        let out = oah(&home, &data, &home).args(&args).output().unwrap();
        let text = combined(&out);
        assert!(!out.status.success(), "{args:?} must fail:\n{text}");
        assert!(
            text.contains("numbers 1..=4"),
            "{args:?} names the valid range:\n{text}"
        );
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn chat_resume_accepts_a_number() {
    let (root, home, data) = fixture("chatnum");
    let mut cmd = oah(&home, &data, &home);
    cmd.args(["chat", "--resume", "3"]);
    let out = run_with_stdin(cmd, "/exit\n", 60);
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    // #3 is session-b with 3 messages.
    assert!(text.contains("resumed 3 messages from"), "{text}");
    assert!(text.contains("session-b.jsonl"), "{text}");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn chat_resume_existing_path_wins_over_a_number() {
    let (root, home, data) = fixture("pathwins");
    // A real session file literally named "2" in the cwd: five
    // messages, distinct from session #2's single message.
    let cwd = root.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let events: Vec<SessionEvent> = (1..=5)
        .map(|i| msg(Message::user_text(format!("path message {i}"))))
        .collect();
    write_session(&cwd, "2", &events, 1_796_500_000);
    let mut cmd = oah(&home, &data, &cwd);
    cmd.args(["chat", "--resume", "2"]);
    let out = run_with_stdin(cmd, "/exit\n", 60);
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("resumed 5 messages from"),
        "the existing file named \"2\" wins over session #2:\n{text}"
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn chat_resume_by_path_still_works() {
    let (root, home, data) = fixture("bypath");
    let path = data.join("oah").join("sessions").join("session-a.jsonl");
    let mut cmd = oah(&home, &data, &home);
    cmd.arg("chat").arg("--resume").arg(&path);
    let out = run_with_stdin(cmd, "/exit\n", 60);
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("resumed 2 messages from"), "{text}");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn chat_resume_interrupted_turn_warns_once_and_records_it() {
    // A session that ended mid-turn: a recorded tool call with
    // no recorded result. Resume must warn that it may have
    // already run, record an interrupted_turn event plus the
    // unknown-outcome context note, and not warn again on the
    // next resume.
    let (root, home, data) = fixture("interrupted");
    let sessions = data.join("oah").join("sessions");
    let path = write_session(
        &sessions,
        "session-crash.jsonl",
        &[
            msg(Message::user_text("push it")),
            msg(Message {
                role: open_agent_harness::types::Role::Assistant,
                content: vec![open_agent_harness::types::Content::ToolUse {
                    id: "c1".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": "git push origin main"}),
                    thought_signature: None,
                }],
            }),
        ],
        1_796_600_000,
    );
    let mut cmd = oah(&home, &data, &home);
    cmd.arg("chat").arg("--resume").arg(&path);
    let out = run_with_stdin(cmd, "/exit\n", 60);
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("ended mid-turn"), "{text}");
    assert!(text.contains("may have already run"), "{text}");
    assert!(text.contains("bash: git push origin main"), "{text}");
    let recorded = std::fs::read_to_string(&path).unwrap();
    assert!(
        recorded.contains("\"type\":\"interrupted_turn\""),
        "{recorded}"
    );
    assert!(recorded.contains("outcome unknown"), "{recorded}");
    // Second resume: the recorded note settled it — no repeat
    // warning about the same call.
    let mut cmd = oah(&home, &data, &home);
    cmd.arg("chat").arg("--resume").arg(&path);
    let out = run_with_stdin(cmd, "/exit\n", 60);
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    assert!(!text.contains("ended mid-turn"), "{text}");
    std::fs::remove_dir_all(&root).ok();
}

fn wait_event(tool: &str, command: &str) -> SessionEvent {
    SessionEvent::HumanWait {
        block: HumanBlock {
            tool: tool.to_string(),
            command: command.to_string(),
            input: serde_json::json!({ "command": command }),
            instructions: "sign in, then resume".to_string(),
            reason: "test".to_string(),
            detail: "reauthentication required".to_string(),
        },
    }
}

#[test]
fn sessions_list_surfaces_pending_decisions_until_answered() {
    // A session paused on a human must say so in the list —
    // count and kind only, never the blocked command — and a
    // resolved wait must stop showing. A re-presented wait
    // (a second HumanWait for the same decision) is still
    // one pending decision, and one resolution closes it.
    let (root, home, data) = fixture("pending");
    let sessions = data.join("oah").join("sessions");
    let base = 1_796_000_000u64;
    write_session(
        &sessions,
        "session-waiting.jsonl",
        &[
            msg(Message::user_text("deploy it")),
            wait_event("bash", "secret-tool deploy --token hunter2"),
        ],
        base + 500,
    );
    write_session(
        &sessions,
        "session-answered.jsonl",
        &[
            msg(Message::user_text("deploy it too")),
            wait_event("bash", "secret-tool deploy"),
            SessionEvent::HumanWaitResolved {
                resolution: "done".to_string(),
            },
        ],
        base + 600,
    );
    write_session(
        &sessions,
        "session-represented.jsonl",
        &[
            msg(Message::user_text("same wall twice")),
            wait_event("bash", "blocked once"),
            wait_event("bash", "blocked again on retry"),
        ],
        base + 700,
    );

    // Library surface: count + kind, settled sessions quiet.
    let entries = list_sessions_in(&sessions);
    let by_name = |name: &str| {
        entries
            .iter()
            .find(|e| e.path.file_name().unwrap() == name)
            .unwrap_or_else(|| panic!("{name} listed"))
    };
    let waiting = by_name("session-waiting.jsonl");
    assert_eq!(waiting.pending.count, 1);
    assert_eq!(waiting.pending.kinds, vec!["human_wait:bash"]);
    assert_eq!(waiting.pending.summary(), "1 pending (human_wait:bash)");
    let answered = by_name("session-answered.jsonl");
    assert_eq!(answered.pending.count, 0);
    assert_eq!(answered.pending.summary(), "");
    let represented = by_name("session-represented.jsonl");
    assert_eq!(
        represented.pending.count, 1,
        "a re-presented wait is one decision, not two"
    );
    assert_eq!(by_name("session-a.jsonl").pending.count, 0);

    // CLI surface (piped/plain): pending marker on the waiting
    // lines, a waiting summary, and no blocked-command content
    // anywhere in the listing.
    let out = oah(&home, &data, &home).arg("sessions").output().unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("[1 pending (human_wait:bash)]"),
        "pending marker:\n{text}"
    );
    assert!(
        text.contains("2 sessions are waiting on a human decision"),
        "waiting summary:\n{text}"
    );
    assert!(
        !text.contains("hunter2") && !text.contains("secret-tool"),
        "listing must never carry wait content:\n{text}"
    );
    let answered_line = text
        .lines()
        .find(|l| l.contains("session-answered.jsonl"))
        .expect("answered session listed");
    assert!(
        !answered_line.contains("pending"),
        "resolved wait no longer shows: {answered_line}"
    );
    std::fs::remove_dir_all(&root).ok();
}
