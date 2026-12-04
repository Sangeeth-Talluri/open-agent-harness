//! Session persistence: JSONL files, one event per line, in the
//! spirit of pi's session format. A session can be resumed: the
//! messages are replayed into a new run.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::types::Message;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    SessionStart {
        session_id: String,
        provider: String,
        model: String,
        started_at: f64,
    },
    Message {
        message: Message,
    },
    Compaction {
        dropped_messages: usize,
        summary: String,
    },
    /// Checkpoint written before a compaction, so a compacted
    /// session can still answer "where were we?".
    Checkpoint {
        checkpoint: crate::orchestrator::Checkpoint,
    },
    /// The run switched models mid-flight (model routing: provider
    /// failures or a critic rejection moved the run to the fallback
    /// model). Recorded so a session shows which model produced
    /// what, and the switch is never silent.
    ModelSwitched {
        from_provider: String,
        from_model: String,
        to_provider: String,
        to_model: String,
        reason: String,
    },
    /// The model router (or a manual `/model` pin in chat) chose
    /// the model this run starts on. Recorded so a session shows
    /// WHY a model ran — class, pick, reason, and every candidate
    /// considered — not just that it ran.
    ModelSelected {
        decision: crate::router::ModelDecision,
    },
    Stop {
        reason: String,
    },
    /// A rewind happened: the conversation was truncated back to
    /// `keep_messages` messages and the checkpoint's files were
    /// restored. Recorded so a later resume replays the same
    /// truncated history instead of resurrecting rewound turns.
    Rewind {
        checkpoint_id: String,
        keep_messages: usize,
    },
}

pub struct SessionWriter {
    file: std::fs::File,
    pub path: PathBuf,
}

impl SessionWriter {
    pub fn create(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening session file {}", path.display()))?;
        Ok(SessionWriter {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn write_event(&mut self, event: &SessionEvent) -> Result<()> {
        let line = serde_json::to_string(event)?;
        writeln!(self.file, "{line}")?;
        self.file.flush()?;
        Ok(())
    }
}

/// Default session directory: ~/.local/share/oah/sessions (or the
/// platform data dir).
pub fn sessions_dir() -> Result<PathBuf> {
    let dir = crate::paths::data_dir()
        .ok_or_else(|| anyhow::anyhow!("no data directory"))?
        .join("oah")
        .join("sessions");
    Ok(dir)
}

pub fn default_session_path() -> Result<PathBuf> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(sessions_dir()?.join(format!("session-{ts}.jsonl")))
}

/// Load all messages from a session file (for resume).
pub fn load_messages(path: &Path) -> Result<Vec<Message>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading session {}", path.display()))?;
    let mut messages = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SessionEvent>(line) {
            Ok(SessionEvent::Message { message }) => messages.push(message),
            Ok(SessionEvent::Rewind { keep_messages, .. }) => {
                messages.truncate(keep_messages);
            }
            _ => {}
        }
    }
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Role;

    #[test]
    fn session_roundtrip() {
        let dir = std::env::temp_dir().join(format!("oah-sess-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let mut w = SessionWriter::create(&path).unwrap();
        w.write_event(&SessionEvent::SessionStart {
            session_id: "s1".into(),
            provider: "fake".into(),
            model: "fake-1".into(),
            started_at: 1.0,
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::user_text("hello"),
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::assistant_text("hi"),
        })
        .unwrap();
        drop(w);
        let msgs = load_messages(&path).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[1].text(), "hi");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rewind_event_truncates_on_replay() {
        // A recorded rewind must survive resume: replaying the
        // session yields the truncated history, not the rewound
        // turns resurrected.
        let dir = std::env::temp_dir().join(format!("oah-sess-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let mut w = SessionWriter::create(&path).unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::user_text("one"),
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::assistant_text("two"),
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::user_text("three"),
        })
        .unwrap();
        w.write_event(&SessionEvent::Rewind {
            checkpoint_id: "cp-1".into(),
            keep_messages: 1,
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::user_text("four"),
        })
        .unwrap();
        drop(w);
        let msgs = load_messages(&path).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].text(), "one");
        assert_eq!(msgs[1].text(), "four");
        std::fs::remove_dir_all(&dir).ok();
    }
}
