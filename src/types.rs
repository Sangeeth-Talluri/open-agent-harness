//! Core wire types shared by every provider adapter.
//!
//! The harness keeps one canonical conversation model (close to the
//! Anthropic Messages shape, because it represents tool use most
//! cleanly) and each provider adapter translates to and from its own
//! wire format.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        /// Provider round-trip data that must be echoed back verbatim
        /// with the call on later turns. Gemini 3.x attaches a
        /// `thoughtSignature` to functionCall parts and rejects
        /// histories that omit it (400 INVALID_ARGUMENT). Other
        /// providers leave this `None` and ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

impl Content {
    pub fn text(s: impl Into<String>) -> Self {
        Content::Text { text: s.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Content>,
}

impl Message {
    pub fn user_text(s: impl Into<String>) -> Self {
        Message {
            role: Role::User,
            content: vec![Content::text(s)],
        }
    }
    pub fn assistant_text(s: impl Into<String>) -> Self {
        Message {
            role: Role::Assistant,
            content: vec![Content::text(s)],
        }
    }
    pub fn tool_results(results: Vec<Content>) -> Self {
        Message {
            role: Role::User,
            content: results,
        }
    }
    /// All plain text in this message, concatenated.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for c in &self.content {
            if let Content::Text { text } = c {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }
    pub fn tool_uses(&self) -> Vec<(String, String, Value)> {
        let mut out = Vec::new();
        for c in &self.content {
            if let Content::ToolUse { id, name, input, .. } = c {
                out.push((id.clone(), name.clone(), input.clone()));
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool input.
    pub input_schema: Value,
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    /// Requested thinking level ("low"/"medium"/"high"/"xhigh")
    /// for models that take one. Providers that do not support
    /// the field ignore it; the Gemini adapter additionally
    /// clamps/omits per model (see
    /// `spec::thinking_level_for_model`).
    pub thinking_level: Option<String>,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        ChatRequest {
            model: model.into(),
            system: None,
            messages,
            tools: Vec::new(),
            max_tokens: 4096,
            temperature: None,
            thinking_level: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Other(String),
}

#[derive(Debug, Clone)]
pub struct ChatResponse {
    pub message: Message,
    pub usage: Usage,
    pub stop_reason: StopReason,
    /// Cost in USD when the model's price is known. `None` means the
    /// price is unknown — the harness never invents a cost.
    pub cost_usd: Option<f64>,
}

/// Events emitted while a provider streams a response.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ToolUseStart { id: String, name: String },
}

/// Sink for streaming events. The default provider implementation of
/// streaming falls back to a single non-streamed call and emits the
/// full text as one delta; that fallback is explicit, never silent.
#[async_trait::async_trait]
pub trait StreamSink: Send {
    async fn on_event(&mut self, event: StreamEvent);
}

/// A sink that discards events.
pub struct NullSink;

#[async_trait::async_trait]
impl StreamSink for NullSink {
    async fn on_event(&mut self, _event: StreamEvent) {}
}

/// Rough token estimate used only for compaction bookkeeping when a
/// provider does not report usage: ~4 chars per token.
pub fn estimate_tokens(messages: &[Message]) -> u64 {
    let mut chars = 0usize;
    for m in messages {
        for c in &m.content {
            chars += match c {
                Content::Text { text } => text.len(),
                Content::ToolUse { input, .. } => input.to_string().len() + 16,
                Content::ToolResult { content, .. } => content.len(),
            };
        }
    }
    (chars / 4) as u64 + messages.len() as u64 * 4
}

/// Rough token estimate for a bare text (the router classifies a
/// task before it is a message). Same chars/4 rule of thumb.
pub fn estimate_text_tokens(text: &str) -> u64 {
    (text.len() / 4) as u64 + 4
}
