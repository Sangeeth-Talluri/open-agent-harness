//! The session scratchpad: a working-context file the model
//! keeps for itself.
//!
//! Opt-in (`[context] scratchpad = true` or `--scratchpad`). When
//! enabled for a run or chat, the harness derives one file from
//! the session file's path (`<session>.context.md`, beside the
//! session JSONL) and:
//!
//! - includes its current contents in the system prompt at EVERY
//!   step (the prompt is reassembled per step, so an edit lands
//!   in the very next request), and
//! - offers a `scratchpad` tool to read it or replace it whole.
//!
//! The file is a plain Markdown file, so the model can equally
//! edit it with `write`/`edit` — or, in bash-only mode where the
//! scratchpad tool is not offered, with shell redirection. That
//! is the point: what stays in the model's working context is
//! the model's own editorial decision, not a harness threshold.
//! Automatic compaction still exists for the conversation itself;
//! the scratchpad is the part the model curates by hand.
//!
//! Persistence is the file itself: it sits beside the session, so
//! resuming the session (`oah run --resume`, `oah sessions
//! resume`, the next chat turn) finds the notes exactly as they
//! were left. Subagents do not get the scratchpad — it belongs to
//! the top-level session; a parent that wants a child to know
//! something puts it in the child's task text.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::tools::ToolOutput;
use crate::types::ToolDef;

pub const SCRATCHPAD_TOOL_NAME: &str = "scratchpad";

/// Cap on how much of the scratchpad rides in the system prompt.
/// The section says when it truncated, so an over-long pad is the
/// model's cue to prune it — the harness never silently drops
/// the tail.
pub const SECTION_MAX_CHARS: usize = 4_000;

/// The scratchpad path for a session file: same directory, same
/// stem, `.context.md` in place of `.jsonl`.
pub fn path_for_session(session_path: &Path) -> PathBuf {
    session_path.with_extension("context.md")
}

/// The `scratchpad` tool definition (offered by the agent loop,
/// like the team tools — it is bound to the session, not the
/// workspace, so it does not live in the tool registry).
pub fn scratchpad_tool_def() -> ToolDef {
    ToolDef {
        name: SCRATCHPAD_TOOL_NAME.to_string(),
        description: "Your session scratchpad: a notes file whose contents are included in your context at every step. Actions: read (see the current notes), write (replace them whole with `content`). Keep the goal, what is done, what is next and facts you will need again — and prune what stops being true, because everything in it is re-sent every step. It persists with the session, so a resumed session finds it as you left it.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["read", "write"], "description": "What to do."},
                "content": {"type": "string", "description": "write: the full new contents of the scratchpad."}
            },
            "required": ["action"]
        }),
    }
}

/// The system-prompt section carrying the scratchpad: a short
/// header (what the file is, how to change it) plus its current
/// contents, bounded to [`SECTION_MAX_CHARS`] of contents with
/// the truncation stated. `None` when the file is missing or
/// blank — an empty pad adds no noise to the prompt.
pub fn render_section(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let content = raw.trim();
    if content.is_empty() {
        return None;
    }
    let total = content.chars().count();
    let (shown, truncated) = if total > SECTION_MAX_CHARS {
        (
            content.chars().take(SECTION_MAX_CHARS).collect::<String>(),
            true,
        )
    } else {
        (content.to_string(), false)
    };
    let mut section = format!(
        "Your scratchpad is the file {path}. It holds working notes you keep for yourself; its current contents are below. It is sent with every step, so keep it short and true — update it with the `scratchpad` tool when it is offered, or by editing the file directly, whenever it stops matching reality.{note}\n\n{shown}",
        path = path.display(),
        note = if truncated {
            format!(
                " (Showing the first {SECTION_MAX_CHARS} of {total} characters — the file is longer than what rides in the prompt; prune it.)"
            )
        } else {
            String::new()
        },
    );
    if truncated {
        section.push_str("\n[…scratchpad truncated in the prompt; the file itself is whole]");
    }
    Some(section)
}

/// Execute a `scratchpad` tool call against the session's file.
pub fn execute(path: &Path, input: &Value) -> ToolOutput {
    let action = input.get("action").and_then(|a| a.as_str()).unwrap_or("");
    match action {
        "read" => match std::fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => ToolOutput::ok(text),
            Ok(_) => ToolOutput::ok("(the scratchpad is empty)"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ToolOutput::ok("(the scratchpad is empty)")
            }
            Err(e) => ToolOutput::err(format!("scratchpad read failed: {e}")),
        },
        "write" => {
            let Some(content) = input.get("content").and_then(|c| c.as_str()) else {
                return ToolOutput::err("scratchpad write needs a string `content`");
            };
            if let Some(parent) = path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return ToolOutput::err(format!("scratchpad write failed: {e}"));
                }
            }
            match std::fs::write(path, content) {
                Ok(()) => ToolOutput::ok(format!(
                    "scratchpad updated ({} characters); the new contents ride in your context from the next step",
                    content.chars().count()
                )),
                Err(e) => ToolOutput::err(format!("scratchpad write failed: {e}")),
            }
        }
        other => ToolOutput::err(format!(
            "unknown scratchpad action '{other}' — use \"read\" or \"write\""
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_session() -> PathBuf {
        std::env::temp_dir().join(format!("oah-pad-{}.jsonl", uuid::Uuid::new_v4()))
    }

    #[test]
    fn path_sits_beside_the_session_file() {
        let p = path_for_session(Path::new("/tmp/sessions/run-42.jsonl"));
        assert_eq!(p, PathBuf::from("/tmp/sessions/run-42.context.md"));
    }

    #[test]
    fn write_read_roundtrip_and_section_rendering() {
        let session = temp_session();
        let pad = path_for_session(&session);
        // Nothing there yet: no section, read says empty.
        assert!(render_section(&pad).is_none());
        let out = execute(&pad, &json!({"action": "read"}));
        assert!(
            !out.is_error && out.content.contains("empty"),
            "{}",
            out.content
        );

        let out = execute(
            &pad,
            &json!({"action": "write", "content": "Goal: fix the parser.\nDone: lexer.\nNext: AST."}),
        );
        assert!(!out.is_error, "{}", out.content);
        let out = execute(&pad, &json!({"action": "read"}));
        assert!(
            out.content.contains("Goal: fix the parser."),
            "{}",
            out.content
        );

        let section = render_section(&pad).expect("a written pad renders a section");
        assert!(section.contains("Goal: fix the parser."), "{section}");
        assert!(section.contains(&pad.display().to_string()), "{section}");

        // A rewrite replaces the whole file — the old goal is gone.
        let out = execute(
            &pad,
            &json!({"action": "write", "content": "Goal: ship it."}),
        );
        assert!(!out.is_error, "{}", out.content);
        let out = execute(&pad, &json!({"action": "read"}));
        assert!(!out.content.contains("parser"), "{}", out.content);
        std::fs::remove_file(&pad).ok();
    }

    #[test]
    fn section_bounds_long_pads_and_says_so() {
        let session = temp_session();
        let pad = path_for_session(&session);
        let long = "x".repeat(SECTION_MAX_CHARS + 500);
        execute(&pad, &json!({"action": "write", "content": long}));
        let section = render_section(&pad).unwrap();
        assert!(section.contains("truncated"), "{section}");
        assert!(
            section.chars().count() < SECTION_MAX_CHARS + 1_000,
            "section must stay bounded, got {} chars",
            section.chars().count()
        );
        std::fs::remove_file(&pad).ok();
    }

    #[test]
    fn bad_calls_are_errors_not_panics() {
        let pad = path_for_session(&temp_session());
        assert!(execute(&pad, &json!({"action": "write"})).is_error);
        assert!(execute(&pad, &json!({"action": "burn"})).is_error);
        assert!(execute(&pad, &json!({})).is_error);
    }
}
