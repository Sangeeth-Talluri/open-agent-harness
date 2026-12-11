//! Model-managed context: a visible meter plus a prune tool, so
//! the model decides when stale tool output leaves its own
//! context instead of waiting for a fixed compaction threshold.
//!
//! Opt-in (`[context] self_manage = true` or `--self-manage`).
//! When enabled for a run or chat, the loop:
//!
//! - appends a one-line meter to the system prompt at EVERY step
//!   (estimated context tokens against the cap, step, cost so
//!   far, and how much is prunable right now), and
//! - offers a `prune_context` tool: `list` enumerates the
//!   prunable entries, `drop` replaces chosen tool-result
//!   contents in place with a short marker.
//!
//! Only tool-result contents are prunable — they are the bulk of
//! a long run's context and the part that goes stale (an old file
//! dump, a superseded test log). The first message and the most
//! recent `keep_recent_messages` are protected, exactly the window
//! threshold compaction also keeps, and the marker preserves the
//! tool-result structure (id, error flag) so the conversation
//! stays valid for every provider. Nothing else changes: the
//! approval gate, sandbox, write scopes, budgets and threshold
//! compaction all stay as configured — compaction remains the
//! backstop when the model does not prune (or prunes too late).
//!
//! Subagents and team members do not inherit it — it belongs to
//! the top-level session, like the scratchpad.

use serde_json::{json, Value};

use crate::tools::ToolOutput;
use crate::types::{estimate_tokens, Content, Message, ToolDef};

pub const PRUNE_TOOL_NAME: &str = "prune_context";

/// Prefix of the marker a pruned tool result is replaced with.
/// Also how an already-pruned entry is recognised, which is what
/// makes `drop` idempotent.
pub const PRUNED_MARKER_PREFIX: &str = "[pruned by model:";

/// Longest preview `list` shows per entry.
const PREVIEW_MAX_CHARS: usize = 80;
/// Longest note kept in a prune marker.
const NOTE_MAX_CHARS: usize = 200;

/// The `prune_context` tool definition (offered by the agent
/// loop, like the scratchpad tool — it acts on the conversation
/// itself, not the workspace, so it does not live in the tool
/// registry).
pub fn prune_tool_def() -> ToolDef {
    ToolDef {
        name: PRUNE_TOOL_NAME.to_string(),
        description: "Manage your own context. The context meter in your system prompt shows how full the context is and how much is prunable. Actions: list (enumerate prunable entries: message index, kind, size in chars, short preview — only older tool-result contents are prunable; the first message and the most recent messages are protected), drop (replace the tool-result contents at `indices` with a short marker, optionally saying why in `note`). Drop stale output you no longer need — superseded file dumps, old test logs — before it crowds out the work; keep anything you will need again, or note the facts in the scratchpad first. Indices are message indices from the most recent list; invalid or protected indices are reported back, not silently ignored.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "drop"], "description": "What to do."},
                "indices": {"type": "array", "items": {"type": "integer"}, "description": "drop: message indices to prune, from `list`."},
                "note": {"type": "string", "description": "drop: optional short reason kept in the marker, e.g. what the output was and why it is stale."}
            },
            "required": ["action"]
        }),
    }
}

/// One prunable entry: a message holding at least one tool result
/// that has not been pruned yet, outside the protected window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunableEntry {
    /// Index into the conversation's message list.
    pub index: usize,
    /// What the entry is: `tool_result`, `tool_result xN` when the
    /// message carries several, with ` (error)` when any of them
    /// is an error result.
    pub kind: String,
    /// Total chars of the message's not-yet-pruned tool-result
    /// contents — what dropping it would remove (minus the
    /// marker that replaces it).
    pub chars: usize,
    /// Short single-line preview of the first unpruned result.
    pub preview: String,
}

/// Is message `index` inside the protected window — the first
/// message, or one of the most recent `keep_recent` messages?
fn is_protected(index: usize, len: usize, keep_recent: usize) -> bool {
    index == 0 || index >= len.saturating_sub(keep_recent)
}

fn is_pruned(content: &str) -> bool {
    content.starts_with(PRUNED_MARKER_PREFIX)
}

/// The prunable entries in `messages`, oldest first. Pure: the
/// same list backs the `list` action and the meter's prunable
/// count, so what the meter promises is what `list` shows.
pub fn prunable_entries(messages: &[Message], keep_recent: usize) -> Vec<PrunableEntry> {
    let mut entries = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if is_protected(index, messages.len(), keep_recent) {
            continue;
        }
        let mut count = 0usize;
        let mut any_error = false;
        let mut chars = 0usize;
        let mut preview = String::new();
        for content in &message.content {
            if let Content::ToolResult {
                content: text,
                is_error,
                ..
            } = content
            {
                if is_pruned(text) {
                    continue;
                }
                count += 1;
                any_error |= *is_error;
                chars += text.chars().count();
                if preview.is_empty() {
                    preview = preview_of(text);
                }
            }
        }
        if count == 0 {
            continue;
        }
        let mut kind = if count == 1 {
            "tool_result".to_string()
        } else {
            format!("tool_result x{count}")
        };
        if any_error {
            kind.push_str(" (error)");
        }
        entries.push(PrunableEntry {
            index,
            kind,
            chars,
            preview,
        });
    }
    entries
}

/// A short single-line preview: whitespace collapsed, bounded to
/// [`PREVIEW_MAX_CHARS`] with the cut stated by an ellipsis.
fn preview_of(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > PREVIEW_MAX_CHARS {
        let head: String = collapsed.chars().take(PREVIEW_MAX_CHARS).collect();
        format!("{head}…")
    } else {
        collapsed
    }
}

/// The marker a pruned tool result is replaced with. The note is
/// collapsed to one line and bounded, so a marker can never
/// itself become context bulk.
fn marker(note: Option<&str>) -> String {
    let note = note
        .map(|n| n.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "stale output removed".to_string());
    let note: String = note.chars().take(NOTE_MAX_CHARS).collect();
    format!("{PRUNED_MARKER_PREFIX} {note}]")
}

/// Execute a `prune_context` tool call against the live
/// conversation. `drop` mutates `messages` in place; `list` only
/// reads. Malformed calls are errors; well-formed calls always
/// report exactly what happened per index — pruned, protected,
/// invalid, or already pruned — never a silent skip.
pub fn execute(messages: &mut [Message], keep_recent: usize, input: &Value) -> ToolOutput {
    let action = input.get("action").and_then(|a| a.as_str()).unwrap_or("");
    match action {
        "list" => {
            let entries = prunable_entries(messages, keep_recent);
            if entries.is_empty() {
                return ToolOutput::ok(
                    "nothing prunable right now: only tool-result contents outside the protected window (first message + most recent messages) can be pruned, and there are none",
                );
            }
            let total: usize = entries.iter().map(|e| e.chars).sum();
            let mut out = format!(
                "{} prunable entr{} ({} chars total). Drop with action \"drop\" and the indices to remove:\n",
                entries.len(),
                if entries.len() == 1 { "y" } else { "ies" },
                grouped(total),
            );
            for e in &entries {
                out.push_str(&format!(
                    "[{}] {} · {} chars · {}\n",
                    e.index,
                    e.kind,
                    grouped(e.chars),
                    e.preview
                ));
            }
            ToolOutput::ok(out.trim_end().to_string())
        }
        "drop" => drop(messages, keep_recent, input),
        other => ToolOutput::err(format!(
            "unknown prune_context action '{other}' — use \"list\" or \"drop\""
        )),
    }
}

fn drop(messages: &mut [Message], keep_recent: usize, input: &Value) -> ToolOutput {
    let Some(raw) = input.get("indices").and_then(|v| v.as_array()) else {
        return ToolOutput::err(
            "prune_context drop needs `indices`: an array of message indices from `list`",
        );
    };
    if raw.is_empty() {
        return ToolOutput::err("prune_context drop needs at least one index in `indices`");
    }
    let marker = marker(input.get("note").and_then(|n| n.as_str()));
    let len = messages.len();
    let mut pruned = 0usize;
    let mut chars_freed: i64 = 0;
    let mut skipped: Vec<String> = Vec::new();
    let mut seen: Vec<usize> = Vec::new();
    for value in raw {
        let Some(index) = value.as_u64().map(|v| v as usize) else {
            skipped.push(format!("{value} (not a message index)"));
            continue;
        };
        if seen.contains(&index) {
            skipped.push(format!("{index} (duplicate)"));
            continue;
        }
        seen.push(index);
        if index >= len {
            skipped.push(format!(
                "{index} (out of range — the conversation has {len} messages)"
            ));
            continue;
        }
        if is_protected(index, len, keep_recent) {
            skipped.push(format!(
                "{index} (protected — first message and most recent {keep_recent} messages are kept)"
            ));
            continue;
        }
        let mut replaced = 0usize;
        let mut already = 0usize;
        for content in &mut messages[index].content {
            if let Content::ToolResult { content: text, .. } = content {
                if is_pruned(text) {
                    already += 1;
                } else {
                    chars_freed += text.chars().count() as i64 - marker.chars().count() as i64;
                    *text = marker.clone();
                    replaced += 1;
                }
            }
        }
        if replaced > 0 {
            pruned += 1;
        } else if already > 0 {
            skipped.push(format!("{index} (already pruned)"));
        } else {
            skipped.push(format!(
                "{index} (no tool result there — only tool-result contents are prunable)"
            ));
        }
    }
    let mut out = format!(
        "pruned {pruned} entr{} · {} chars freed · estimated context now ~{} tokens",
        if pruned == 1 { "y" } else { "ies" },
        grouped_signed(chars_freed),
        grouped(estimate_tokens(messages) as usize),
    );
    if !skipped.is_empty() {
        out.push_str(&format!("\nskipped: {}", skipped.join(", ")));
    }
    ToolOutput::ok(out)
}

/// The numbers behind one meter line. Built by the loop each
/// step; rendered by [`render_meter`].
#[derive(Debug, Clone, PartialEq)]
pub struct Meter {
    /// Estimated tokens the next request carries (conversation +
    /// system prompt, chars/4 estimate).
    pub estimated_tokens: u64,
    /// The run's context cap (`context_cap_tokens`).
    pub cap_tokens: u64,
    /// The step about to run, 1-based.
    pub step: usize,
    /// Cost so far; `None` when any step's price was unknown —
    /// rendered as "cost unknown", never as $0.
    pub cost_usd: Option<f64>,
    pub prunable_entries: usize,
    pub prunable_chars: usize,
}

/// Render the meter as one line for the system prompt. Pure, so
/// the exact wording is unit-tested.
pub fn render_meter(meter: &Meter) -> String {
    let percent = if meter.cap_tokens > 0 {
        format!(
            "{}%",
            (meter.estimated_tokens as f64 * 100.0 / meter.cap_tokens as f64).round() as u64
        )
    } else {
        "—%".to_string()
    };
    let cost = match meter.cost_usd {
        Some(c) => format!("cost so far ${c:.4}"),
        None => "cost unknown".to_string(),
    };
    format!(
        "[context meter] step {} · context ~{} tokens of {} cap ({}) · {} · prunable: {} tool-result entr{}, {} chars — use prune_context to drop stale output you no longer need",
        meter.step,
        grouped(meter.estimated_tokens as usize),
        grouped(meter.cap_tokens as usize),
        percent,
        cost,
        meter.prunable_entries,
        if meter.prunable_entries == 1 { "y" } else { "ies" },
        grouped(meter.prunable_chars),
    )
}

/// Thousands separators for the meter/list numbers (1234567 →
/// "1,234,567"), so sizes read at a glance.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn grouped_signed(n: i64) -> String {
    if n < 0 {
        format!("-{}", grouped(n.unsigned_abs() as usize))
    } else {
        grouped(n as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool_result(id: &str, content: &str, is_error: bool) -> Message {
        Message::tool_results(vec![Content::ToolResult {
            tool_use_id: id.to_string(),
            content: content.to_string(),
            is_error,
        }])
    }

    /// task, assistant, big result, assistant, result, assistant,
    /// recent result — with keep_recent=2 the last two messages
    /// (assistant + recent result) and message 0 are protected.
    fn conversation() -> Vec<Message> {
        vec![
            Message::user_text("the task"),
            Message::assistant_text("looking"),
            tool_result("t1", &"old file dump ".repeat(100), false),
            Message::assistant_text("more"),
            tool_result("t2", "test log: 3 failures", true),
            Message::assistant_text("recent work"),
            tool_result("t3", "fresh output", false),
        ]
    }

    #[test]
    fn list_enumerates_only_unprotected_tool_results() {
        let messages = conversation();
        let entries = prunable_entries(&messages, 2);
        let indices: Vec<usize> = entries.iter().map(|e| e.index).collect();
        assert_eq!(
            indices,
            vec![2, 4],
            "protected and non-result messages excluded"
        );
        assert_eq!(entries[0].kind, "tool_result");
        assert_eq!(
            entries[0].chars,
            "old file dump ".repeat(100).chars().count()
        );
        assert!(
            entries[0].preview.starts_with("old file dump"),
            "{}",
            entries[0].preview
        );
        assert_eq!(entries[1].kind, "tool_result (error)");

        let mut messages = conversation();
        let out = execute(&mut messages, 2, &json!({"action": "list"}));
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("[2] tool_result"), "{}", out.content);
        assert!(
            out.content.contains("[4] tool_result (error)"),
            "{}",
            out.content
        );
        assert!(
            !out.content.contains("[6]"),
            "recent result is protected: {}",
            out.content
        );
    }

    #[test]
    fn first_message_is_protected_even_when_it_holds_a_result() {
        // A resumed conversation could in principle start anywhere;
        // message 0 is never prunable regardless of its contents.
        let messages = vec![
            tool_result("t0", "first", false),
            Message::assistant_text("a"),
            tool_result("t1", "second", false),
            Message::assistant_text("b"),
            Message::assistant_text("c"),
        ];
        let indices: Vec<usize> = prunable_entries(&messages, 1)
            .iter()
            .map(|e| e.index)
            .collect();
        assert_eq!(indices, vec![2]);
    }

    #[test]
    fn drop_replaces_contents_and_preserves_structure() {
        let mut messages = conversation();
        let before = estimate_tokens(&messages);
        let out = execute(
            &mut messages,
            2,
            &json!({"action": "drop", "indices": [2], "note": "superseded dump"}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("pruned 1 entry"), "{}", out.content);
        assert!(out.content.contains("chars freed"), "{}", out.content);
        assert!(
            out.content.contains("estimated context now ~"),
            "{}",
            out.content
        );
        match &messages[2].content[0] {
            Content::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                assert_eq!(tool_use_id, "t1", "the result id survives pruning");
                assert_eq!(content, "[pruned by model: superseded dump]");
                assert!(!is_error);
            }
            other => panic!("structure changed: {other:?}"),
        }
        assert!(
            estimate_tokens(&messages) < before,
            "the context estimate must shrink"
        );
        // The error flag of an error result survives too.
        execute(&mut messages, 2, &json!({"action": "drop", "indices": [4]}));
        match &messages[4].content[0] {
            Content::ToolResult {
                content, is_error, ..
            } => {
                assert_eq!(content, "[pruned by model: stale output removed]");
                assert!(*is_error, "is_error survives pruning");
            }
            other => panic!("structure changed: {other:?}"),
        }
    }

    #[test]
    fn drop_reports_protected_invalid_and_is_idempotent() {
        let mut messages = conversation();
        let out = execute(
            &mut messages,
            2,
            &json!({"action": "drop", "indices": [0, 6, 99, 1, 2, 2, "x"]}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("pruned 1 entry"), "{}", out.content);
        for reason in [
            "0 (protected",
            "6 (protected",
            "99 (out of range",
            "1 (no tool result",
            "2 (duplicate)",
            "not a message index",
        ] {
            assert!(
                out.content.contains(reason),
                "missing '{reason}': {}",
                out.content
            );
        }
        // Idempotent: dropping the same index again prunes nothing
        // and says why; the marker is untouched.
        let out = execute(&mut messages, 2, &json!({"action": "drop", "indices": [2]}));
        assert!(out.content.contains("pruned 0 entries"), "{}", out.content);
        assert!(
            out.content.contains("2 (already pruned)"),
            "{}",
            out.content
        );
        // And it no longer shows up as prunable.
        let indices: Vec<usize> = prunable_entries(&messages, 2)
            .iter()
            .map(|e| e.index)
            .collect();
        assert_eq!(indices, vec![4]);
    }

    #[test]
    fn bad_calls_are_errors_not_panics() {
        let mut messages = conversation();
        assert!(execute(&mut messages, 2, &json!({"action": "burn"})).is_error);
        assert!(execute(&mut messages, 2, &json!({})).is_error);
        assert!(execute(&mut messages, 2, &json!({"action": "drop"})).is_error);
        assert!(execute(&mut messages, 2, &json!({"action": "drop", "indices": []})).is_error);
        assert!(execute(&mut messages, 2, &json!({"action": "drop", "indices": 2})).is_error);
    }

    #[test]
    fn list_with_nothing_prunable_says_so() {
        let mut messages = vec![Message::user_text("task"), Message::assistant_text("hi")];
        let out = execute(&mut messages, 6, &json!({"action": "list"}));
        assert!(
            !out.is_error && out.content.contains("nothing prunable"),
            "{}",
            out.content
        );
    }

    #[test]
    fn meter_renders_one_line_with_all_fields() {
        let line = render_meter(&Meter {
            estimated_tokens: 12_340,
            cap_tokens: 200_000,
            step: 3,
            cost_usd: Some(0.01234),
            prunable_entries: 4,
            prunable_chars: 56_789,
        });
        assert!(!line.contains('\n'), "one line: {line}");
        assert!(line.contains("step 3"), "{line}");
        assert!(
            line.contains("~12,340 tokens of 200,000 cap (6%)"),
            "{line}"
        );
        assert!(line.contains("cost so far $0.0123"), "{line}");
        assert!(
            line.contains("prunable: 4 tool-result entries, 56,789 chars"),
            "{line}"
        );

        let unknown = render_meter(&Meter {
            estimated_tokens: 100,
            cap_tokens: 200_000,
            step: 1,
            cost_usd: None,
            prunable_entries: 1,
            prunable_chars: 10,
        });
        assert!(unknown.contains("cost unknown"), "{unknown}");
        assert!(!unknown.contains("$0"), "unknown is never $0: {unknown}");
        assert!(unknown.contains("1 tool-result entry,"), "{unknown}");
    }
}
