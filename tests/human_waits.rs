//! Integration tests for human waits (see `humanwait.rs` and
//! docs/HUMAN-WAITS.md). The fixture is a fake cloud CLI that
//! fails with the gcloud-style reauthentication error until a
//! marker file exists — the "human signing in" — then prints a
//! fake instance list. No real cloud CLIs, no network, no model
//! calls (the scripted fake provider drives the loop).
//!
//! Covered: (a) chat flow — detect, wait, human done, retry,
//! complete; (b) run mode — `waiting_human` in the outcome, the
//! trace, the outcomes-ledger extraction, and the session, with
//! the pending step retrying verbatim after the human acts;
//! (c) skip; (d) negatives at the loop level; (e) a retry that
//! hits the block again re-presents, then pauses at the cap.
//! The CLI tests drive the real binary: run pauses, a piped
//! resume refuses to fake a confirmation, and a chat resume
//! retries the step after the human acts.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use open_agent_harness::agent::{Agent, AgentConfig, AgentStop, NullEvents};
use open_agent_harness::humanwait::{
    HumanBlock, HumanWaitPrompter, WaitDecision, MAX_WAIT_ATTEMPTS,
};
use open_agent_harness::providers::fake::{FakeProvider, ScriptStep, ScriptToolCall};
use open_agent_harness::sandbox::SandboxPolicy;
use open_agent_harness::session::{pending_human_wait, SessionWriter};
use open_agent_harness::tools::{AllowGate, ToolContext, ToolRegistry};
use open_agent_harness::types::Message;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Fixture: the fake cloud CLI
// ---------------------------------------------------------------------------

struct Fixture {
    root: PathBuf,
    bin: PathBuf,
    marker: PathBuf,
    work: PathBuf,
}

fn fixture(tag: &str) -> Fixture {
    let root = std::env::temp_dir().join(format!(
        "oah-humanwait-{tag}-{}",
        uuid::Uuid::new_v4()
    ));
    let bin_dir = root.join("bin");
    let work = root.join("work");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let marker = root.join("signed-in");
    let bin = bin_dir.join("fakecloud");
    let script = format!(
        "#!/bin/sh\n\
         if [ -f \"{marker}\" ]; then\n\
         \x20 echo \"NAME              STATUS   REGION\"\n\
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
    Fixture {
        root,
        bin,
        marker,
        work,
    }
}

impl Fixture {
    fn list_command(&self) -> String {
        format!(
            "{} alloydb instances list --region us-central1",
            self.bin.display()
        )
    }
    fn sign_in(&self) {
        std::fs::write(&self.marker, "signed in").unwrap();
    }
}

// ---------------------------------------------------------------------------
// Scripted prompter + agent builder
// ---------------------------------------------------------------------------

/// Answers waits from a queue; can play the human's part by
/// creating the marker file when the Nth "done" is answered.
struct ScriptedPrompter {
    decisions: Mutex<VecDeque<WaitDecision>>,
    marker: Option<PathBuf>,
    create_marker_on: Option<u32>,
    calls: Mutex<u32>,
}

impl ScriptedPrompter {
    fn new(
        decisions: Vec<WaitDecision>,
        marker: Option<PathBuf>,
        create_marker_on: Option<u32>,
    ) -> Self {
        ScriptedPrompter {
            decisions: Mutex::new(decisions.into()),
            marker,
            create_marker_on,
            calls: Mutex::new(0),
        }
    }
    fn calls(&self) -> u32 {
        *self.calls.lock().unwrap()
    }
}

impl HumanWaitPrompter for ScriptedPrompter {
    fn wait_for_human(&self, _block: &HumanBlock, _attempt: u32) -> WaitDecision {
        let n = {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        let decision = self
            .decisions
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(WaitDecision::Abort);
        if decision == WaitDecision::Done && self.create_marker_on == Some(n) {
            if let Some(marker) = &self.marker {
                std::fs::write(marker, "signed in").unwrap();
            }
        }
        decision
    }
}

fn bash_step(command: &str) -> ScriptStep {
    ScriptStep {
        text: None,
        tool_calls: vec![ScriptToolCall {
            name: "bash".to_string(),
            input: json!({"command": command}),
        }],
        input_tokens: 10,
        output_tokens: 5,
        cost_usd: None,
    }
}

fn text_step(text: &str) -> ScriptStep {
    ScriptStep {
        text: Some(text.to_string()),
        tool_calls: Vec::new(),
        input_tokens: 10,
        output_tokens: 5,
        cost_usd: None,
    }
}

fn tool_ctx(fx: &Fixture) -> ToolContext {
    ToolContext {
        cwd: fx.work.clone(),
        bash_timeout_secs: 30,
        checkpoints: None,
        sandbox: SandboxPolicy::off(),
    }
}

fn agent_with(
    fx: &Fixture,
    steps: Vec<ScriptStep>,
    prompter: Option<Arc<ScriptedPrompter>>,
) -> (Agent, Arc<FakeProvider>) {
    let fake = Arc::new(FakeProvider::new(steps));
    let provider: Arc<dyn open_agent_harness::provider::Provider> = fake.clone();
    let registry = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
    let mut config = AgentConfig::default();
    config.max_steps = 10;
    let mut agent = Agent::new(provider, "fake-1", registry, config);
    agent.tool_ctx = tool_ctx(fx);
    agent.human_wait = prompter.map(|p| p as Arc<dyn HumanWaitPrompter>);
    (agent, fake)
}

async fn run_agent(
    agent: &Agent,
    session_path: &Path,
) -> open_agent_harness::agent::RunOutcome {
    let mut writer = SessionWriter::create(session_path).unwrap();
    let mut events = NullEvents;
    let outcome = agent
        .run(
            "humanwait-test",
            vec![Message::user_text("list the alloydb instances")],
            Some(&mut writer),
            &mut events,
        )
        .await
        .unwrap();
    drop(writer);
    outcome
}

fn second_request_text(fake: &FakeProvider) -> String {
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls.len(), 2, "the model must get a second turn");
    serde_json::to_string(&calls[1].messages).unwrap()
}

// ---------------------------------------------------------------------------
// (a) Chat flow: detect → wait → done → retry → complete
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_wait_done_retries_and_completes() {
    let fx = fixture("done");
    let prompter = Arc::new(ScriptedPrompter::new(
        vec![WaitDecision::Done],
        Some(fx.marker.clone()),
        Some(1),
    ));
    let (agent, fake) = agent_with(
        &fx,
        vec![
            bash_step(&fx.list_command()),
            text_step("The instances are listed above."),
        ],
        Some(prompter.clone()),
    );
    let session_path = fx.root.join("session.jsonl");
    let outcome = run_agent(&agent, &session_path).await;

    assert_eq!(outcome.stop, AgentStop::Completed);
    assert!(outcome.human_wait.is_none());
    assert_eq!(prompter.calls(), 1);
    // The model's next turn carries the retried command's real
    // output with the retried note — never the raw auth error.
    let second = second_request_text(&fake);
    assert!(second.contains("fake-instance-1"), "{second}");
    assert!(second.contains("retried automatically"), "{second}");
    assert!(
        !second.contains("Reauthentication failed"),
        "the raw auth wall must not reach the model as the result: {second}"
    );
    // Session: the wait was recorded and resolved; nothing pending.
    let text = std::fs::read_to_string(&session_path).unwrap();
    assert!(text.contains("\"human_wait\""), "{text}");
    assert!(text.contains("human_wait_resolved"), "{text}");
    assert!(pending_human_wait(&session_path).is_none());
    std::fs::remove_dir_all(&fx.root).ok();
}

// ---------------------------------------------------------------------------
// (b) Run mode: waiting_human everywhere, resume retries verbatim
// ---------------------------------------------------------------------------

#[tokio::test]
async fn run_mode_pauses_waiting_human_and_resume_retries() {
    let fx = fixture("runmode");
    let (agent, _fake) = agent_with(&fx, vec![bash_step(&fx.list_command())], None);
    let session_path = fx.root.join("session.jsonl");
    let outcome = run_agent(&agent, &session_path).await;

    // The stop is the distinct status, carrying the instructions.
    match &outcome.stop {
        AgentStop::WaitingHuman(instructions) => {
            assert_eq!(instructions, "gcloud auth login")
        }
        other => panic!("expected WaitingHuman, got {other:?}"),
    }
    let block = outcome.human_wait.clone().expect("the block rides the outcome");
    assert_eq!(block.instructions, "gcloud auth login");
    assert!(block.command.contains("alloydb instances list"));

    // Trace: status + meta agree.
    assert_eq!(outcome.trace.status, "waiting_human");
    assert_eq!(
        outcome.trace.meta["human_wait"]["instructions"],
        json!("gcloud auth login")
    );
    assert_eq!(
        outcome.trace.meta["human_wait"]["command"],
        json!(block.command)
    );

    // Outcomes ledger extraction: same status + the block, and
    // the run is not completed and carries no failure signal.
    let records = open_agent_harness::outcomes::records_from_trace(&outcome.trace, None);
    assert_eq!(records.len(), 1);
    let rec = &records[0];
    assert_eq!(rec.stop_reason, "waiting_human");
    assert_eq!(rec.blocked_command.as_deref(), Some(block.command.as_str()));
    assert_eq!(rec.human_action.as_deref(), Some("gcloud auth login"));
    assert!(!rec.completed && !rec.has_negative_signal());

    // The model-facing history says PAUSED, not the raw error.
    let history = serde_json::to_string(&outcome.messages).unwrap();
    assert!(history.contains("PAUSED — waiting for a human"), "{history}");
    assert!(history.contains("waiting_human"), "{history}");

    // Session: stop reason recorded; the pending wait is the
    // same block, with the exact input for the retry.
    let text = std::fs::read_to_string(&session_path).unwrap();
    assert!(text.contains("\"waiting_human\""), "{text}");
    let pending = pending_human_wait(&session_path).expect("a pending wait");
    assert_eq!(pending, block);

    // The human acts; a resume retries the pending step
    // verbatim (through the registry, like cmd_run does) and
    // the step now succeeds with the fake output.
    fx.sign_in();
    let registry = ToolRegistry::new(Arc::new(AllowGate));
    let out = registry.execute(&tool_ctx(&fx), "bash", &pending.input).await;
    assert!(!out.is_error, "retry failed: {}", out.content);
    assert!(out.content.contains("fake-instance-1"), "{}", out.content);
    std::fs::remove_dir_all(&fx.root).ok();
}

// ---------------------------------------------------------------------------
// (c) Skip: the run continues without the step
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_wait_skip_continues_without_the_step() {
    let fx = fixture("skip");
    let prompter = Arc::new(ScriptedPrompter::new(
        vec![WaitDecision::Skip],
        None,
        None,
    ));
    let (agent, fake) = agent_with(
        &fx,
        vec![
            bash_step(&fx.list_command()),
            text_step("Continuing without the instance list."),
        ],
        Some(prompter.clone()),
    );
    let session_path = fx.root.join("session.jsonl");
    let outcome = run_agent(&agent, &session_path).await;

    assert_eq!(outcome.stop, AgentStop::Completed);
    assert_eq!(prompter.calls(), 1);
    let second = second_request_text(&fake);
    assert!(second.contains("SKIPPED by the human"), "{second}");
    assert!(pending_human_wait(&session_path).is_none());
    std::fs::remove_dir_all(&fx.root).ok();
}

// ---------------------------------------------------------------------------
// Abort: the human ends the run at the panel
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_wait_abort_ends_the_run() {
    let fx = fixture("abort");
    let prompter = Arc::new(ScriptedPrompter::new(
        vec![WaitDecision::Abort],
        None,
        None,
    ));
    let (agent, _fake) = agent_with(
        &fx,
        vec![bash_step(&fx.list_command())],
        Some(prompter.clone()),
    );
    let session_path = fx.root.join("session.jsonl");
    let outcome = run_agent(&agent, &session_path).await;

    assert_eq!(outcome.stop, AgentStop::Stopped);
    assert!(outcome.human_wait.is_none());
    let text = std::fs::read_to_string(&session_path).unwrap();
    assert!(text.contains("\"aborted\""), "{text}");
    assert!(pending_human_wait(&session_path).is_none());
    std::fs::remove_dir_all(&fx.root).ok();
}

// ---------------------------------------------------------------------------
// (e) Re-block: re-present, succeed on a later try; cap pauses
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_wait_reblock_represents_then_succeeds() {
    let fx = fixture("reblock");
    // First "done" is premature (no sign-in yet); the human
    // actually signs in before the second.
    let prompter = Arc::new(ScriptedPrompter::new(
        vec![WaitDecision::Done, WaitDecision::Done],
        Some(fx.marker.clone()),
        Some(2),
    ));
    let (agent, fake) = agent_with(
        &fx,
        vec![
            bash_step(&fx.list_command()),
            text_step("Now I have the list."),
        ],
        Some(prompter.clone()),
    );
    let session_path = fx.root.join("session.jsonl");
    let outcome = run_agent(&agent, &session_path).await;

    assert_eq!(outcome.stop, AgentStop::Completed);
    assert_eq!(prompter.calls(), 2, "the panel must be presented twice");
    let second = second_request_text(&fake);
    assert!(second.contains("fake-instance-1"), "{second}");
    assert!(pending_human_wait(&session_path).is_none());
    std::fs::remove_dir_all(&fx.root).ok();
}

#[tokio::test]
async fn chat_wait_reblock_past_the_cap_pauses() {
    let fx = fixture("cap");
    // The human keeps saying done without signing in.
    let prompter = Arc::new(ScriptedPrompter::new(
        vec![
            WaitDecision::Done,
            WaitDecision::Done,
            WaitDecision::Done,
            WaitDecision::Done,
        ],
        None,
        None,
    ));
    let (agent, _fake) = agent_with(
        &fx,
        vec![bash_step(&fx.list_command())],
        Some(prompter.clone()),
    );
    let session_path = fx.root.join("session.jsonl");
    let outcome = run_agent(&agent, &session_path).await;

    assert!(
        matches!(outcome.stop, AgentStop::WaitingHuman(_)),
        "past the cap the run pauses, got {:?}",
        outcome.stop
    );
    assert_eq!(
        prompter.calls(),
        MAX_WAIT_ATTEMPTS,
        "the panel is presented at most MAX_WAIT_ATTEMPTS times per step"
    );
    // The fresh block stays pending for the resume.
    let pending = pending_human_wait(&session_path).expect("still pending");
    assert_eq!(pending.instructions, "gcloud auth login");
    std::fs::remove_dir_all(&fx.root).ok();
}

// ---------------------------------------------------------------------------
// (d) Negative at the loop level: an ordinary failure is not a wait
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plain_failure_is_not_a_wait() {
    let fx = fixture("negative");
    let prompter = Arc::new(ScriptedPrompter::new(vec![], None, None));
    let (agent, fake) = agent_with(
        &fx,
        vec![
            bash_step("cat /definitely/not/here.txt"),
            text_step("No such file; moving on."),
        ],
        Some(prompter.clone()),
    );
    let session_path = fx.root.join("session.jsonl");
    let outcome = run_agent(&agent, &session_path).await;

    assert_eq!(outcome.stop, AgentStop::Completed);
    assert_eq!(prompter.calls(), 0, "the prompter must never be consulted");
    assert!(outcome.human_wait.is_none());
    let second = second_request_text(&fake);
    assert!(second.contains("No such file"), "{second}");
    let text = std::fs::read_to_string(&session_path).unwrap();
    assert!(!text.contains("human_wait"), "{text}");
    std::fs::remove_dir_all(&fx.root).ok();
}

// ---------------------------------------------------------------------------
// CLI: the real binary, end to end
// ---------------------------------------------------------------------------

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

/// Isolate the child from real config/credentials (same pattern
/// as tests/sessions.rs), with the data dir pinned via
/// XDG_DATA_HOME.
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
/// from tests/sessions.rs), so a stuck process fails instead
/// of hanging the suite.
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

struct CliFixture {
    fx: Fixture,
    home: PathBuf,
    data: PathBuf,
    script: PathBuf,
    script_text: PathBuf,
}

fn cli_fixture(tag: &str) -> CliFixture {
    let fx = fixture(tag);
    let home = fx.root.join("home");
    let data = fx.root.join("data");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let script = fx.root.join("script.json");
    std::fs::write(
        &script,
        serde_json::to_string(&vec![
            json!({
                "tool_calls": [{
                    "name": "bash",
                    "input": {"command": fx.list_command()},
                }],
            }),
            json!({"text": "Here is the instance list."}),
        ])
        .unwrap(),
    )
    .unwrap();
    let script_text = fx.root.join("script-text.json");
    std::fs::write(
        &script_text,
        serde_json::to_string(&vec![json!({"text": "Continuing with the list."})]).unwrap(),
    )
    .unwrap();
    CliFixture {
        fx,
        home,
        data,
        script,
        script_text,
    }
}

impl CliFixture {
    fn run_paused(&self) -> PathBuf {
        let mut cmd = Command::new(oah_bin());
        cmd.args([
            "run",
            "--provider",
            "fake",
            "--script",
            self.script.to_str().unwrap(),
            "--cwd",
            self.fx.work.to_str().unwrap(),
            "list the alloydb instances",
        ]);
        clean_env(&mut cmd, &self.home, &self.data);
        let out = run_with_stdin(cmd, "", 60);
        assert_eq!(out.status.code(), Some(2), "{}", combined(&out));
        let text = combined(&out);
        assert!(text.contains("waiting_human"), "{text}");
        assert!(text.contains("gcloud auth login"), "{text}");
        // The one session file this run wrote.
        let sessions_dir = self.data.join("oah").join("sessions");
        let files: Vec<PathBuf> = std::fs::read_dir(&sessions_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().map(|e| e == "jsonl").unwrap_or(false))
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        files[0].clone()
    }
}

#[test]
fn cli_run_pauses_waiting_human_in_every_record() {
    let cfx = cli_fixture("cli-run");
    let session = cfx.run_paused();

    // Session: pending wait with the extracted human action.
    let pending = pending_human_wait(&session).expect("pending wait in the session");
    assert_eq!(pending.instructions, "gcloud auth login");

    // Outcomes ledger: waiting_human + the block.
    let outcomes = std::fs::read_to_string(cfx.data.join("oah").join("outcomes.jsonl")).unwrap();
    assert!(outcomes.contains("\"waiting_human\""), "{outcomes}");
    assert!(outcomes.contains("gcloud auth login"), "{outcomes}");
    assert!(outcomes.contains("alloydb instances list"), "{outcomes}");

    // Artifact bundle meta.json: status + both fields.
    let artifacts = cfx.data.join("oah").join("artifacts");
    let mut metas: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&artifacts).unwrap().flatten() {
        let meta = entry.path().join("meta.json");
        if meta.exists() {
            metas.push(meta);
        }
    }
    assert_eq!(metas.len(), 1, "{metas:?}");
    let meta: Value =
        serde_json::from_str(&std::fs::read_to_string(&metas[0]).unwrap()).unwrap();
    assert_eq!(meta["status"], json!("waiting_human"));
    assert_eq!(meta["human_action"], json!("gcloud auth login"));
    assert!(
        meta["blocked_command"]
            .as_str()
            .unwrap()
            .contains("alloydb instances list"),
        "{meta}"
    );
    // And the Markdown report has the section.
    let report = std::fs::read_to_string(metas[0].with_file_name("report.md")).unwrap();
    assert!(report.contains("Waiting on a human"), "{report}");
    std::fs::remove_dir_all(&cfx.fx.root).ok();
}

#[test]
fn cli_resume_retries_the_step_after_the_human_acts() {
    let cfx = cli_fixture("cli-resume");
    let session = cfx.run_paused();
    // The human does their part, out of band.
    cfx.fx.sign_in();

    let mut cmd = Command::new(oah_bin());
    cmd.args([
        "chat",
        "--provider",
        "fake",
        "--script",
        cfx.script_text.to_str().unwrap(),
        "--cwd",
        cfx.fx.work.to_str().unwrap(),
        "--resume",
        session.to_str().unwrap(),
    ]);
    clean_env(&mut cmd, &cfx.home, &cfx.data);
    // First line: Enter at the wait panel (done). Then a normal
    // turn, then /exit.
    let out = run_with_stdin(cmd, "\ncontinue\n/exit\n", 60);
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let text = combined(&out);
    assert!(text.contains("human wait resolved"), "{text}");

    // The session now records the resolution and the retried
    // command's real output; nothing is pending any more.
    let session_text = std::fs::read_to_string(&session).unwrap();
    assert!(session_text.contains("human_wait_resolved"), "{session_text}");
    assert!(session_text.contains("fake-instance-1"), "{session_text}");
    assert!(pending_human_wait(&session).is_none());
    std::fs::remove_dir_all(&cfx.fx.root).ok();
}

#[test]
fn cli_run_resume_without_a_terminal_leaves_the_wait_pending() {
    let cfx = cli_fixture("cli-nobody");
    let session = cfx.run_paused();

    // `oah run --resume` with piped stdin: no human to ask, so
    // it must print the pending action and stop — not hang, and
    // not pretend the human confirmed.
    let mut cmd = Command::new(oah_bin());
    cmd.args([
        "run",
        "--provider",
        "fake",
        "--script",
        cfx.script_text.to_str().unwrap(),
        "--cwd",
        cfx.fx.work.to_str().unwrap(),
        "--resume",
        session.to_str().unwrap(),
        "continue",
    ]);
    clean_env(&mut cmd, &cfx.home, &cfx.data);
    let out = run_with_stdin(cmd, "continue\n", 60);
    assert_eq!(out.status.code(), Some(2), "{}", combined(&out));
    let text = combined(&out);
    assert!(text.contains("waiting_human"), "{text}");
    assert!(text.contains("gcloud auth login"), "{text}");
    // Untouched: still pending, never resolved.
    assert!(pending_human_wait(&session).is_some());
    let session_text = std::fs::read_to_string(&session).unwrap();
    assert!(!session_text.contains("human_wait_resolved"), "{session_text}");
    std::fs::remove_dir_all(&cfx.fx.root).ok();
}
