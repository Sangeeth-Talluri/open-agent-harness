//! Waiting for a human: first-class handling for steps that are
//! blocked on an out-of-band human action.
//!
//! The driving case (live, Dec 2026): an agent ran
//! `gcloud alloydb instances list …`, which failed with
//! "Reauthentication failed. cannot prompt during non-interactive
//! execution. Please run: $ gcloud auth login". Nothing was wrong
//! with the command — it needed a human to sign in, in their own
//! terminal, before it could work. Treating that as an ordinary
//! tool error invites retry loops and invented workarounds, so
//! the harness classifies it instead:
//!
//! - **Chat (a human is present):** the loop pauses the step,
//!   shows what is blocked and the exact action to take, and —
//!   on the human's "done" — retries the original command once
//!   and continues. "skip" continues without the step; "abort"
//!   ends the run cleanly. See `docs/HUMAN-WAITS.md`.
//! - **Run / loop / orchestrate (no human present):** the run
//!   ends with the distinct status `waiting_human` — recorded in
//!   the session file, the trace, the outcomes ledger, and the
//!   artifact bundle — never as a failure. Resuming the session
//!   surfaces the pending action and retries the step.
//!
//! Safety rule, without exception: the harness NEVER runs the
//! interactive login itself and never sees, asks for, or stores
//! credentials. The human runs the sign-in in their own terminal;
//! the harness only waits and retries the original work command.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The run status (session stop reason, trace status, outcomes
/// `stop_reason`, artifact `meta.json` status) for a run paused
/// on a human action. One string everywhere, so every surface
/// agrees the run is paused, not failed.
pub const WAITING_HUMAN_STATUS: &str = "waiting_human";

/// How many times one blocked step is re-presented to the human
/// in chat mode (initial presentation + re-presentations after a
/// retry that hits the same block). Past the cap the run pauses
/// as `waiting_human` instead of asking forever.
pub const MAX_WAIT_ATTEMPTS: u32 = 3;

/// One blocked step: everything needed to show the human what to
/// do, to record the wait, and to retry the step exactly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HumanBlock {
    /// The tool that was blocked (always `"bash"` today — the
    /// classifier only fires on shell output).
    pub tool: String,
    /// The blocked command, as a display string (the `command`
    /// text, or the argv joined with spaces).
    pub command: String,
    /// The original tool input, verbatim, so a retry runs the
    /// exact same call — in this session or after a resume.
    pub input: Value,
    /// The action the human should take, extracted from the
    /// tool output when it names one (e.g. `gcloud auth login`),
    /// else a generic instruction naming the blocked program.
    pub instructions: String,
    /// Which classifier rule matched (e.g. `phrase: cannot
    /// prompt during non-interactive`, `login command: az
    /// login`). Recorded for debugging and tests.
    pub reason: String,
    /// A short excerpt of the tool output (the error text the
    /// human may need to see), capped.
    pub detail: String,
}

impl HumanBlock {
    pub fn to_json(&self) -> Value {
        json!({
            "tool": self.tool,
            "command": self.command,
            "instructions": self.instructions,
            "reason": self.reason,
            "detail": self.detail,
        })
    }
}

/// What the human answered at a wait panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitDecision {
    /// "I did it" — retry the original command.
    Done,
    /// Continue without this step.
    Skip,
    /// End the run/session cleanly.
    Abort,
}

/// The interface the agent loop consults when a step blocks on a
/// human. Chat injects a terminal prompter; non-interactive
/// fronts inject nothing (`None` on the agent), which is exactly
/// what makes a headless run pause as `waiting_human` instead of
/// hanging. Tests inject a scripted prompter.
pub trait HumanWaitPrompter: Send + Sync {
    /// Present the block and wait for the human's decision.
    /// `attempt` is 1 for the first presentation of a step and
    /// grows when a retry hits the same block again.
    fn wait_for_human(&self, block: &HumanBlock, attempt: u32) -> WaitDecision;
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------
//
// The classifier is deliberately conservative: it fires only on
// text that says, in so many words, that an interactive human
// sign-in must happen first. Three rule families:
//
// 1. STRONG PHRASES — sentences that only occur when a CLI is
//    refusing to prompt / demanding reauthentication. Any one
//    is sufficient.
// 2. LOGIN COMMAND + INSTRUCTION CUE — a known interactive
//    login command (`gcloud auth login`, `aws sso login`, …)
//    named in an instructional context ("please run …", "run:",
//    "in your terminal", …). A login command mentioned without
//    an instruction cue does NOT fire: documentation text and
//    test names mention these commands for other reasons.
// 3. EXPIRY COMBOS — a token/session/credential that "expired"
//    together with a human-directed remedy ("log in", "sign
//    in", "browser", "sso session"). A bare "token expired"
//    (an API error a program can handle itself) does NOT fire.
//
// Ordinary failures match none of these: a missing file, a
// permission-denied path, a compile error, a failing test, a
// nonzero exit with unrelated text. The negative unit tests
// below pin that down. Extend by adding to the tables — keep
// every addition this specific.

/// Rule family 1: phrases sufficient on their own (matched
/// case-insensitively against the whole tool output).
const STRONG_PHRASES: &[&str] = &[
    "cannot prompt during non-interactive",
    "reauthentication failed",
    "reauthentication is required",
    "reauthentication required",
    "requires interactive login",
    "interactive login is required",
    "requires interactive authentication",
    "interactive authentication is required",
    "user interaction is required",
    "interaction_required",
    "this command requires you to be logged in",
];

/// Rule family 2: known interactive-login commands. A match
/// counts only with an instruction cue (see [`INSTRUCTION_CUES`]).
const LOGIN_COMMANDS: &[&str] = &[
    "gcloud auth login",
    "gcloud auth application-default login",
    "aws sso login",
    "az login",
    "gh auth login",
    "docker login",
    "npm login",
    "npm adduser",
    "oc login",
    "heroku login",
    "firebase login",
    "vault login",
    "fly auth login",
    "flyctl auth login",
    "doctl auth init",
    "supabase login",
    "vercel login",
    "netlify login",
];

/// Instruction cues for rule family 2: words that mean the
/// output is TELLING the reader to run the login command.
const INSTRUCTION_CUES: &[&str] = &[
    "please run",
    "run:",
    "run this",
    "run the following",
    "in your terminal",
    "you must run",
    "please execute",
];

/// The display form of a tool call, for panels and records.
pub fn command_display(tool_name: &str, input: &Value) -> String {
    if tool_name == "bash" {
        if let Some(cmd) = input.get("command").and_then(|v| v.as_str()) {
            return cmd.to_string();
        }
        if let Some(argv) = input.get("argv").and_then(|v| v.as_array()) {
            let parts: Vec<String> = argv
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            if !parts.is_empty() {
                return parts.join(" ");
            }
        }
    }
    tool_name.to_string()
}

/// Classify a tool result as a human wait, when it is one.
///
/// Only `bash` results are considered, and only failures: a
/// successful command that prints a login command in its output
/// is not a block. `output` is the tool's full result text
/// (including its `exit_code:` first line).
pub fn classify_human_block(tool_name: &str, input: &Value, output: &str) -> Option<HumanBlock> {
    if tool_name != "bash" {
        return None;
    }
    // A success is never a block, whatever it printed.
    if let Some(first) = output.lines().next() {
        if let Some(code) = first.strip_prefix("exit_code:") {
            if code.trim() == "0" {
                return None;
            }
        }
    }
    let lower = output.to_lowercase();

    let mut matched_login: Option<&str> = None;
    let reason = if let Some(phrase) = STRONG_PHRASES.iter().find(|p| lower.contains(**p)) {
        format!("phrase: {phrase}")
    } else if lower.contains("sso") && lower.contains("expired") {
        "expiry: an SSO session has expired".to_string()
    } else if (lower.contains("token") || lower.contains("session") || lower.contains("credential"))
        && lower.contains("expired")
        && (lower.contains("log in")
            || lower.contains("sign in")
            || lower.contains("browser")
            || lower.contains("sso session"))
    {
        "expiry: credentials expired, human sign-in named as the remedy".to_string()
    } else if let Some(cmd) = LOGIN_COMMANDS.iter().find(|c| {
        lower.contains(**c) && INSTRUCTION_CUES.iter().any(|cue| lower.contains(cue))
    }) {
        matched_login = Some(cmd);
        format!("login command: {cmd}")
    } else {
        return None;
    };

    let command = command_display(tool_name, input);
    let instructions = extract_instructions(output, matched_login, &command);
    Some(HumanBlock {
        tool: tool_name.to_string(),
        command,
        input: input.clone(),
        instructions,
        reason,
        detail: excerpt(output),
    })
}

/// Extract the human's action from the tool output: a line that
/// IS a login command (the usual shape — CLIs print it on its
/// own line, often `$ `-prefixed) wins; then a login command
/// named mid-sentence (`Please run 'aws sso login --profile
/// prod' to refresh`); then the canonical matched login
/// command; then a generic instruction naming the blocked
/// program.
fn extract_instructions(output: &str, matched_login: Option<&str>, command: &str) -> String {
    for line in output.lines() {
        let trimmed = line.trim().trim_start_matches('$').trim();
        if trimmed.is_empty() || trimmed.chars().count() > 120 {
            continue;
        }
        let low = trimmed.to_lowercase();
        if LOGIN_COMMANDS.iter().any(|c| low.starts_with(c)) {
            return trimmed.to_string();
        }
    }
    // Mid-sentence: take the text from the command's first
    // occurrence to the end of its line, then cut the sentence
    // tail ("… ' to refresh", "… before continuing") and any
    // quoting/punctuation the CLI wrapped it in. Longest command
    // first, so `gcloud auth application-default login` wins
    // over its own prefix `gcloud auth login`.
    let lower = output.to_lowercase();
    let mut commands: Vec<&&str> = LOGIN_COMMANDS.iter().collect();
    commands.sort_by_key(|c| std::cmp::Reverse(c.len()));
    for cmd in commands {
        if let Some(idx) = lower.find(cmd) {
            let rest = &output[idx..];
            let line = rest.lines().next().unwrap_or(rest);
            let mut candidate = line.to_string();
            for cut in [" to ", " before "] {
                if let Some(pos) = candidate.find(cut) {
                    candidate.truncate(pos);
                }
            }
            let candidate = candidate
                .trim()
                .trim_end_matches(['\'', '"', '.', ',', ';', ':', '`'])
                .trim()
                .to_string();
            if !candidate.is_empty() && candidate.chars().count() <= 120 {
                return candidate;
            }
        }
    }
    if let Some(cmd) = matched_login {
        return cmd.to_string();
    }
    let program = command.split_whitespace().next().unwrap_or("the command");
    format!("run the interactive sign-in for `{program}` in your own terminal")
}

/// The first few lines of the output after the `exit_code:`
/// line, capped — the error text, for panels and records.
fn excerpt(output: &str) -> String {
    let mut lines = output.lines();
    if lines.clone().next().map(|l| l.starts_with("exit_code:")).unwrap_or(false) {
        lines.next();
    }
    let kept: Vec<&str> = lines.filter(|l| !l.trim().is_empty()).take(4).collect();
    let text = kept.join("\n");
    if text.chars().count() > 400 {
        format!("{}…", text.chars().take(400).collect::<String>())
    } else {
        text
    }
}

// ---------------------------------------------------------------------------
// Model-facing texts
// ---------------------------------------------------------------------------
//
// What the model is told matters as much as the mechanics: a
// blocked step reported as a failure invites retries and
// workarounds. These texts say PAUSED / SKIPPED, name the human
// action, and forbid both retrying the step and asking for
// credentials.

/// Run mode: the step is paused and the run is ending as
/// `waiting_human`. The model sees this in the history when the
/// session is resumed.
pub fn paused_result(block: &HumanBlock) -> String {
    format!(
        "[PAUSED — waiting for a human]\n\
         This step is blocked on an action only a human can take, outside the harness: {instructions}\n\
         The run has been paused with status {status} — it has NOT failed. The blocked command was:\n  {command}\n\
         Do not retry it and do not work around it. When the human has done their part and the session is resumed, this exact command is retried automatically.",
        instructions = block.instructions,
        status = WAITING_HUMAN_STATUS,
        command = block.command,
    )
}

/// Chat mode, past the re-presentation cap: same pause, with the
/// attempt count stated so the record shows the human tried.
pub fn still_blocked_result(block: &HumanBlock, attempts: u32) -> String {
    format!(
        "[PAUSED — waiting for a human]\n\
         This step is still blocked after {attempts} human attempt(s): the same wall came back ({reason}).\n\
         The human action is: {instructions}\n\
         The run has been paused with status {status} — it has NOT failed. The blocked command was:\n  {command}\n\
         Do not retry it and do not work around it. When the session is resumed after the sign-in is fixed, this exact command is retried automatically.",
        reason = block.reason,
        instructions = block.instructions,
        status = WAITING_HUMAN_STATUS,
        command = block.command,
    )
}

/// Chat mode: the human chose to skip the step. Not an error —
/// a decision — so it is not counted as a step failure.
pub fn skipped_result(block: &HumanBlock) -> String {
    format!(
        "[SKIPPED by the human]\n\
         This command was blocked on a human action ({instructions}) and the human chose to skip it:\n  {command}\n\
         Do not retry it and do not work around the missing step. Continue without it, and note the gap in your final answer if it matters.",
        instructions = block.instructions,
        command = block.command,
    )
}

/// Chat mode: the human aborted at this step; the run ends.
pub fn aborted_result(block: &HumanBlock) -> String {
    format!(
        "[STOPPED by the human]\n\
         This command was blocked on a human action ({instructions}) and the human chose to end the run here:\n  {command}",
        instructions = block.instructions,
        command = block.command,
    )
}

/// Prefix on a retried command's real output, so the model
/// knows why the step took two tries and that the first failure
/// is already handled.
pub fn retried_note(block: &HumanBlock) -> String {
    format!(
        "[the human completed the out-of-band step ({instructions}) and the blocked command was retried automatically]",
        instructions = block.instructions
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const GCLOUD: &str = "exit_code: 1\n[stderr]\nERROR: (gcloud.alloydb.instances.list) There was a problem refreshing your current auth tokens:\nReauthentication failed. cannot prompt during non-interactive execution.\nPlease run:\n\n  $ gcloud auth login\n\nto obtain new credentials.";

    fn bash_input(command: &str) -> Value {
        json!({"command": command})
    }

    #[test]
    fn gcloud_reauthentication_is_a_wait_with_the_login_extracted() {
        let block = classify_human_block(
            "bash",
            &bash_input("gcloud alloydb instances list --region us-central1"),
            GCLOUD,
        )
        .expect("gcloud reauth must classify");
        assert_eq!(block.instructions, "gcloud auth login");
        assert!(block.reason.contains("cannot prompt"), "{}", block.reason);
        assert!(block.command.contains("alloydb instances list"));
        assert!(block.detail.contains("Reauthentication failed"));
    }

    #[test]
    fn aws_sso_expired_session_is_a_wait() {
        let out = "exit_code: 255\n[stderr]\nError loading SSO Token: Token for https://example.awsapps.com/start does not exist or has expired. Please run 'aws sso login --profile prod' to refresh.";
        let block = classify_human_block("bash", &bash_input("aws s3 ls --profile prod"), out)
            .expect("aws sso expiry must classify");
        assert_eq!(block.instructions, "aws sso login --profile prod");
    }

    #[test]
    fn az_login_instruction_is_a_wait() {
        let out = "exit_code: 1\n[stderr]\nPlease run 'az login' to setup account.";
        let block = classify_human_block("bash", &bash_input("az vm list"), out)
            .expect("az login instruction must classify");
        assert_eq!(block.instructions, "az login");
    }

    #[test]
    fn gh_auth_login_instruction_is_a_wait() {
        let out = "exit_code: 4\n[stderr]\nYou are not logged into any GitHub hosts. To log in, run: gh auth login";
        let block = classify_human_block("bash", &bash_input("gh pr list"), out)
            .expect("gh auth instruction must classify");
        assert_eq!(block.instructions, "gh auth login");
    }

    #[test]
    fn expired_session_with_a_login_remedy_is_a_wait() {
        let out = "exit_code: 1\n[stderr]\nYour session has expired. Please log in again to continue.";
        let block = classify_human_block("bash", &bash_input("somecli list"), out)
            .expect("expired session + log in remedy must classify");
        assert!(
            block.instructions.contains("somecli"),
            "generic instructions name the program: {}",
            block.instructions
        );
    }

    #[test]
    fn ordinary_failures_are_not_waits() {
        let cases: &[(&str, &str)] = &[
            // Missing file.
            ("cat missing.txt", "exit_code: 1\ncat: missing.txt: No such file or directory"),
            // Permission denied on a path.
            ("cat /root/secret", "exit_code: 1\ncat: /root/secret: Permission denied"),
            // Compile error.
            (
                "cargo build",
                "exit_code: 101\nerror[E0308]: mismatched types\n --> src/main.rs:4:5\nerror: could not compile `demo`",
            ),
            // Command not found.
            ("frobnicate --all", "exit_code: 127\nbash: frobnicate: command not found"),
            // A failing test whose text mentions login as a noun.
            (
                "npm test",
                "exit_code: 1\nFAIL src/login.test.ts\n  token expired error is shown on the login page\nTests: 1 failed, 9 passed",
            ),
            // Git HTTPS auth failure: a credential problem, but
            // not an interactive-login instruction.
            (
                "git push origin main",
                "exit_code: 128\nfatal: Authentication failed for 'https://github.com/x/y.git/'",
            ),
            // A bare token-expired API error: no human remedy named.
            (
                "curl https://api.example.com",
                "exit_code: 1\n{\"error\": \"access token expired\"}",
            ),
            // A login command mentioned with no instruction cue
            // (documentation-style output of a failed command).
            (
                "grep -r 'gcloud auth login' docs/",
                "exit_code: 1\n(no matches)",
            ),
            // "please run" without a login command.
            ("make test", "exit_code: 2\nmake: *** please run 'make deps' first"),
        ];
        for (cmd, out) in cases {
            assert!(
                classify_human_block("bash", &bash_input(cmd), out).is_none(),
                "must NOT classify: {cmd} / {out}"
            );
        }
    }

    #[test]
    fn success_is_never_a_wait_and_non_bash_is_never_a_wait() {
        let ok = "exit_code: 0\nPlease run: gcloud auth login";
        assert!(classify_human_block("bash", &bash_input("gcloud auth login"), ok).is_none());
        assert!(classify_human_block("read", &json!({"path": "x"}), GCLOUD).is_none());
    }

    #[test]
    fn argv_form_command_display_and_input_roundtrip() {
        let input = json!({"argv": ["gcloud", "auth", "login"]});
        let block = classify_human_block("bash", &input, GCLOUD).unwrap();
        assert_eq!(block.command, "gcloud auth login");
        assert_eq!(block.input, input, "the retry must run the exact input");
        // The block survives a serde roundtrip (session events).
        let text = serde_json::to_string(&block).unwrap();
        let back: HumanBlock = serde_json::from_str(&text).unwrap();
        assert_eq!(back, block);
    }
}
