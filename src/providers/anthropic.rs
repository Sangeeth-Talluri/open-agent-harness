//! Anthropic Messages API adapter (native). Also the wire format
//! used for OAuth (Claude subscription) tokens: those go in as a
//! Bearer token, and the request must follow the Claude Code OAuth
//! contract (identity system block, beta flags, client identity
//! headers) or the Messages API rejects it — see `OAUTH_SYSTEM_IDENTITY`
//! and docs/AUTH.md. API-key requests keep the plain API shape.

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::auth::ResolvedCredentials;
use crate::pricing;
use crate::provider::Provider;
use crate::types::*;

/// The identity block Anthropic requires for subscription OAuth
/// requests: the system prompt must be an array of text blocks whose
/// first block is exactly this string. A plain-string system prompt —
/// or this text merely concatenated into one — is rejected on
/// Sonnet/Opus (429), as is a missing system prompt (400). This is the
/// Claude Code request contract, reverse-engineered and documented by
/// multiple independent implementations (see docs/AUTH.md).
pub const OAUTH_SYSTEM_IDENTITY: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";

/// Beta flags for OAuth requests: the OAuth flag plus the Claude Code
/// client flag. Sending only `oauth-2025-04-20` is not enough — the
/// missing `claude-code-20250219` gets non-Haiku models rejected.
const OAUTH_BETA_FLAGS: &str = "claude-code-20250219,oauth-2025-04-20";

/// Claude Code-style client identity for OAuth requests. The version
/// names a recent Claude Code release: Anthropic refuses newer models
/// to older clients, so raise it when a model starts 400ing on it.
const OAUTH_USER_AGENT: &str = "claude-cli/2.1.316 (external, cli)";

pub struct AnthropicProvider {
    pub id: String,
    pub client: reqwest::Client,
    pub base_url: String,
    pub credentials: ResolvedCredentials,
    /// Prompt caching: place `cache_control` breakpoints on the
    /// stable prefix (system prompt, tool schemas) and a rolling
    /// breakpoint on the conversation, so the API bills the resent
    /// prefix at the cache-read rate instead of full input price.
    /// On by default; caching never changes the response, only its
    /// price. See docs/research/landscape-and-gaps-2026-12-04.md.
    pub prompt_cache: bool,
}

/// Add prompt-cache breakpoints to a request body: the last system
/// block, the last tool definition, and the last block of the last
/// message (the rolling conversation breakpoint — each turn reads
/// the prefix the previous turn wrote). Anthropic allows up to four
/// breakpoints per request; this uses at most three. Nothing before
/// a breakpoint may change between turns or the cache is void, so
/// the harness keeps its system prompt and tool list stable within
/// a run and appends new content at the end only.
fn apply_cache_breakpoints(body: &mut Value) {
    let mark = |block: &mut Value| {
        if block.is_object() {
            block["cache_control"] = json!({"type": "ephemeral"});
        }
    };
    if let Some(blocks) = body.get_mut("system").and_then(|s| s.as_array_mut()) {
        if let Some(last) = blocks.last_mut() {
            mark(last);
        }
    }
    if let Some(tools) = body.get_mut("tools").and_then(|t| t.as_array_mut()) {
        if let Some(last) = tools.last_mut() {
            mark(last);
        }
    }
    if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
        if let Some(last_msg) = messages.last_mut() {
            if let Some(blocks) = last_msg.get_mut("content").and_then(|c| c.as_array_mut()) {
                if let Some(last) = blocks.last_mut() {
                    mark(last);
                }
            }
        }
    }
}

pub fn to_wire_messages(messages: &[Message]) -> Vec<Value> {
    let mut out = Vec::new();
    for m in messages {
        if m.role == Role::System {
            continue; // system goes in the top-level field
        }
        let role = match m.role {
            Role::Assistant => "assistant",
            _ => "user",
        };
        let mut blocks = Vec::new();
        for c in &m.content {
            match c {
                Content::Text { text } => blocks.push(json!({"type": "text", "text": text})),
                Content::ToolUse { id, name, input, .. } => {
                    blocks.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}))
                }
                Content::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => blocks.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": content,
                    "is_error": is_error,
                })),
            }
        }
        out.push(json!({"role": role, "content": blocks}));
    }
    out
}

/// Map a wire stop-reason string to the harness type. Shared by
/// the streamed and non-streamed paths so they can never drift:
/// an unrecognized reason is preserved as `Other`, never folded
/// into a clean finish — the agent loop refuses tool calls that
/// arrive under a stop reason it does not recognize, and folding
/// it here would hide exactly the responses that gate exists for.
fn stop_reason_from_wire(s: &str) -> StopReason {
    match s {
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "end_turn" | "stop_sequence" => StopReason::EndTurn,
        other => StopReason::Other(other.to_string()),
    }
}

pub fn from_wire_message(v: &Value) -> (Message, Usage, StopReason) {
    let mut content = Vec::new();
    let mut usage = Usage::default();
    if let Some(blocks) = v.get("content").and_then(|c| c.as_array()) {
        for b in blocks {
            match b.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                        content.push(Content::text(t));
                    }
                }
                Some("tool_use") => {
                    content.push(Content::ToolUse {
                        thought_signature: None,
                        id: b.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string(),
                        name: b.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                        input: b.get("input").cloned().unwrap_or(Value::Null),
                    });
                }
                _ => {}
            }
        }
    }
    if let Some(u) = v.get("usage") {
        usage.input_tokens = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        usage.output_tokens = u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        usage.cache_read_tokens = u
            .get("cache_read_input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        usage.cache_write_tokens = u
            .get("cache_creation_input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
    }
    let stop = match v.get("stop_reason").and_then(|s| s.as_str()) {
        Some(s) => stop_reason_from_wire(s),
        None => StopReason::EndTurn,
    };
    (
        Message {
            role: Role::Assistant,
            content,
        },
        usage,
        stop,
    )
}

impl AnthropicProvider {
    /// True when calling with a subscription OAuth token (Bearer), as
    /// opposed to an API key. Only the OAuth path gets the Claude Code
    /// request contract; the API-key shape is unchanged.
    fn is_oauth(&self) -> bool {
        matches!(self.credentials, ResolvedCredentials::BearerToken(_))
    }

    fn request_body(&self, req: &ChatRequest, stream: bool) -> Value {
        let mut body = json!({
            "model": req.model,
            "max_tokens": req.max_tokens,
            "messages": to_wire_messages(&req.messages),
            "stream": stream,
        });
        let system = req
            .system
            .clone()
            .or_else(|| {
                req.messages
                    .iter()
                    .find(|m| m.role == Role::System)
                    .map(|m| m.text())
            })
            .filter(|s| !s.is_empty());
        if self.is_oauth() {
            // OAuth contract: system is an ARRAY of text blocks, the
            // first exactly the Claude Code identity, the harness's own
            // prompt as the second block when it has one. The identity
            // block is sent even with no harness prompt — an OAuth
            // request with no system at all is rejected too.
            let mut blocks = vec![json!({"type": "text", "text": OAUTH_SYSTEM_IDENTITY})];
            if let Some(sys) = system {
                blocks.push(json!({"type": "text", "text": sys}));
            }
            body["system"] = Value::Array(blocks);
        } else if let Some(sys) = system {
            if self.prompt_cache {
                // Array form so the system block can carry a cache
                // breakpoint; the API accepts both shapes.
                body["system"] = json!([{"type": "text", "text": sys}]);
            } else {
                body["system"] = json!(sys);
            }
        }
        if let Some(t) = req.temperature {
            body["temperature"] = json!(t);
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "description": t.description,
                            "input_schema": t.input_schema,
                        })
                    })
                    .collect(),
            );
        }
        if self.prompt_cache {
            apply_cache_breakpoints(&mut body);
        }
        body
    }

    fn build_request(&self, req: &ChatRequest, stream: bool) -> reqwest::RequestBuilder {
        let mut url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        if self.is_oauth() {
            // The Anthropic SDK appends ?beta=true when it sends an
            // OAuth (authToken) request; mirror the canonical shape.
            url.push_str("?beta=true");
        }
        let mut b = self
            .client
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json");
        match &self.credentials {
            ResolvedCredentials::ApiKey(key) => {
                b = b.header("x-api-key", key);
            }
            ResolvedCredentials::BearerToken(token) => {
                b = b
                    .bearer_auth(token)
                    .header("anthropic-beta", OAUTH_BETA_FLAGS)
                    .header("user-agent", OAUTH_USER_AGENT)
                    .header("x-app", "cli");
            }
            _ => {}
        }
        b.json(&self.request_body(req, stream))
    }

    fn finish(&self, v: &Value, model: &str) -> ChatResponse {
        let (message, usage, stop_reason) = from_wire_message(v);
        let cost = pricing::cost_for(&self.id, model, &usage);
        ChatResponse {
            message,
            usage,
            stop_reason,
            cost_usd: cost,
        }
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let resp = self.build_request(req, false).send().await?;
        let resp = super::ensure_success(resp, "Anthropic API").await?;
        let v: Value = resp.json().await?;
        Ok(self.finish(&v, &req.model))
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    async fn chat_stream(
        &self,
        req: &ChatRequest,
        sink: &mut dyn StreamSink,
    ) -> Result<ChatResponse> {
        let resp = self.build_request(req, true).send().await?;
        let resp = super::ensure_success(resp, "Anthropic API (stream)").await?;
        // Accumulate the streamed message: text deltas and tool-use
        // blocks whose JSON input arrives in pieces.
        let mut text = String::new();
        let mut blocks: Vec<(String, String, String)> = Vec::new(); // id, name, partial json
        let mut usage = Usage::default();
        let mut stop = StopReason::EndTurn;
        let mut events: Vec<Value> = Vec::new();
        super::read_sse(resp, |v| events.push(v.clone())).await?;
        for v in &events {
            match v.get("type").and_then(|t| t.as_str()) {
                Some("message_start") => {
                    if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                        usage.input_tokens =
                            u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                        usage.cache_read_tokens = u
                            .get("cache_read_input_tokens")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        usage.cache_write_tokens = u
                            .get("cache_creation_input_tokens")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                    }
                }
                Some("content_block_start") => {
                    if let Some(cb) = v.get("content_block") {
                        if cb.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                            let id = cb.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                            let name =
                                cb.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                            sink.on_event(StreamEvent::ToolUseStart {
                                id: id.clone(),
                                name: name.clone(),
                            })
                            .await;
                            blocks.push((id, name, String::new()));
                        }
                    }
                }
                Some("content_block_delta") => {
                    if let Some(d) = v.get("delta") {
                        match d.get("type").and_then(|t| t.as_str()) {
                            Some("text_delta") => {
                                if let Some(t) = d.get("text").and_then(|t| t.as_str()) {
                                    text.push_str(t);
                                    sink.on_event(StreamEvent::TextDelta(t.to_string())).await;
                                }
                            }
                            Some("input_json_delta") => {
                                if let Some(p) = d.get("partial_json").and_then(|p| p.as_str()) {
                                    if let Some(last) = blocks.last_mut() {
                                        last.2.push_str(p);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Some("message_delta") => {
                    if let Some(u) = v.get("usage") {
                        usage.output_tokens =
                            u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    }
                    if let Some(s) = v.get("delta").and_then(|d| d.get("stop_reason")).and_then(|s| s.as_str()) {
                        stop = stop_reason_from_wire(s);
                    }
                }
                _ => {}
            }
        }
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(Content::text(text));
        }
        for (id, name, partial) in blocks {
            let input: Value = if partial.is_empty() {
                Value::Object(Default::default())
            } else {
                serde_json::from_str(&partial).unwrap_or(Value::Null)
            };
            content.push(Content::ToolUse { id, name, input, thought_signature: None });
        }
        let cost = pricing::cost_for(&self.id, &req.model, &usage);
        Ok(ChatResponse {
            message: Message {
                role: Role::Assistant,
                content,
            },
            usage,
            stop_reason: stop,
            cost_usd: cost,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(prompt_cache: bool, oauth: bool) -> AnthropicProvider {
        AnthropicProvider {
            id: "anthropic".to_string(),
            client: crate::http::client(),
            base_url: "https://api.anthropic.com".to_string(),
            credentials: if oauth {
                ResolvedCredentials::BearerToken("tok".to_string())
            } else {
                ResolvedCredentials::ApiKey("key".to_string())
            },
            prompt_cache,
        }
    }

    fn request() -> ChatRequest {
        let mut req = ChatRequest::new(
            "claude-sonnet-4-5",
            vec![
                Message::user_text("first"),
                Message::assistant_text("second"),
                Message::user_text("third"),
            ],
        );
        req.system = Some("you are a harness".to_string());
        req.tools = vec![ToolDef {
            name: "read".to_string(),
            description: "read a file".to_string(),
            input_schema: json!({"type": "object"}),
        }];
        req
    }

    fn marked(v: &Value) -> bool {
        v.get("cache_control").and_then(|c| c.get("type")).and_then(|t| t.as_str())
            == Some("ephemeral")
    }

    #[test]
    fn cache_breakpoints_on_system_tools_and_last_message() {
        let body = provider(true, false).request_body(&request(), false);
        let system = body["system"].as_array().expect("system is an array");
        assert!(marked(system.last().unwrap()), "system block marked");
        let tools = body["tools"].as_array().unwrap();
        assert!(marked(tools.last().unwrap()), "last tool marked");
        let messages = body["messages"].as_array().unwrap();
        let last_blocks = messages.last().unwrap()["content"].as_array().unwrap();
        assert!(marked(last_blocks.last().unwrap()), "rolling breakpoint on last message");
        // Earlier messages stay unmarked: the prefix is written once,
        // then read — not re-marked at every position.
        let first_blocks = messages[0]["content"].as_array().unwrap();
        assert!(!marked(first_blocks.last().unwrap()));
    }

    #[test]
    fn cache_disabled_keeps_the_plain_shape() {
        let body = provider(false, false).request_body(&request(), false);
        assert_eq!(body["system"], json!("you are a harness"));
        assert!(body["tools"][0].get("cache_control").is_none());
        let messages = body["messages"].as_array().unwrap();
        let last_blocks = messages.last().unwrap()["content"].as_array().unwrap();
        assert!(!marked(last_blocks.last().unwrap()));
    }

    #[test]
    fn cache_marking_preserves_the_oauth_identity_block() {
        let body = provider(true, true).request_body(&request(), false);
        let system = body["system"].as_array().unwrap();
        assert_eq!(system[0]["text"], json!(OAUTH_SYSTEM_IDENTITY));
        assert!(marked(system.last().unwrap()));
    }

    #[test]
    fn unknown_stop_reason_is_preserved_not_folded_to_end_turn() {
        // The streaming path shares this mapping with the
        // non-streamed path: an unrecognized reason must survive
        // as `Other` so the agent loop can refuse any tool calls
        // the response carries.
        assert_eq!(
            stop_reason_from_wire("schema_enforcement_failed"),
            StopReason::Other("schema_enforcement_failed".to_string())
        );
        assert_eq!(stop_reason_from_wire("tool_use"), StopReason::ToolUse);
        assert_eq!(stop_reason_from_wire("max_tokens"), StopReason::MaxTokens);
        assert_eq!(stop_reason_from_wire("end_turn"), StopReason::EndTurn);
        assert_eq!(stop_reason_from_wire("stop_sequence"), StopReason::EndTurn);
    }
}
