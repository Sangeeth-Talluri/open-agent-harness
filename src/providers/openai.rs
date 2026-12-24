//! OpenAI adapter covering three surfaces with one struct:
//! - Chat Completions API (OpenAI and every OpenAI-compatible
//!   endpoint: Mistral, xAI, DeepSeek, Groq, Cerebras, SambaNova,
//!   NVIDIA NIM, Together, Fireworks, OpenRouter, Perplexity,
//!   Ollama, custom).
//! - Responses API (`openai-responses`, `openai-codex`).
//! - Azure OpenAI (deployment URL + `api-key` header or Entra Bearer).

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::auth::ResolvedCredentials;
use crate::pricing;
use crate::provider::{apply_bearer, Provider};
use crate::types::*;

#[derive(Debug, Clone)]
pub struct AzureConfig {
    pub deployment: Option<String>,
    pub api_version: String,
}

pub struct OpenAiProvider {
    pub id: String,
    pub client: reqwest::Client,
    pub base_url: String,
    pub credentials: ResolvedCredentials,
    pub responses: bool,
    pub azure: Option<AzureConfig>,
    pub extra_headers: Vec<(String, String)>,
}

// ---------- Chat Completions wire format ----------

pub fn chat_to_wire(req: &ChatRequest) -> Value {
    let mut messages = Vec::new();
    if let Some(sys) = &req.system {
        if !sys.is_empty() {
            messages.push(json!({"role": "system", "content": sys}));
        }
    }
    for m in &req.messages {
        match m.role {
            Role::System => {
                let t = m.text();
                if !t.is_empty() {
                    messages.push(json!({"role": "system", "content": t}));
                }
            }
            Role::User => {
                let mut text_parts = String::new();
                for c in &m.content {
                    match c {
                        Content::Text { text } => {
                            if !text_parts.is_empty() {
                                text_parts.push('\n');
                            }
                            text_parts.push_str(text);
                        }
                        Content::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => {
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_use_id,
                                "content": content,
                            }));
                        }
                        Content::ToolUse { .. } => {}
                    }
                }
                if !text_parts.is_empty() {
                    messages.push(json!({"role": "user", "content": text_parts}));
                }
            }
            Role::Assistant => {
                let mut msg = json!({"role": "assistant"});
                let t = m.text();
                msg["content"] = if t.is_empty() { Value::Null } else { json!(t) };
                let calls: Vec<Value> = m
                    .tool_uses()
                    .iter()
                    .map(|(id, name, input)| {
                        json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": input.to_string()},
                        })
                    })
                    .collect();
                if !calls.is_empty() {
                    msg["tool_calls"] = Value::Array(calls);
                }
                messages.push(msg);
            }
            Role::Tool => {}
        }
    }
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "max_completion_tokens": req.max_tokens,
    });
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect(),
        );
    }
    body
}

/// Map a wire finish-reason string to the harness type. Shared
/// by the streamed and non-streamed paths so they can never
/// drift: an unrecognized reason is preserved as `Other`, never
/// folded into a clean finish — the agent loop refuses tool
/// calls that arrive under a stop reason it does not recognize,
/// and folding it here would hide exactly the responses that
/// gate exists for.
fn finish_reason_from_wire(s: &str) -> StopReason {
    match s {
        "tool_calls" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "stop" => StopReason::EndTurn,
        other => StopReason::Other(other.to_string()),
    }
}

pub fn chat_from_wire(v: &Value) -> (Message, Usage, StopReason) {
    let mut usage = Usage::default();
    if let Some(u) = v.get("usage") {
        usage.input_tokens = u.get("prompt_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        usage.output_tokens = u
            .get("completion_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        usage.cache_read_tokens = u
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
    }
    let mut content = Vec::new();
    let mut stop = StopReason::EndTurn;
    if let Some(choice) = v.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first()) {
        if let Some(msg) = choice.get("message") {
            if let Some(t) = msg.get("content").and_then(|c| c.as_str()) {
                if !t.is_empty() {
                    content.push(Content::text(t));
                }
            }
            if let Some(calls) = msg.get("tool_calls").and_then(|c| c.as_array()) {
                for call in calls {
                    let f = call.get("function").cloned().unwrap_or(Value::Null);
                    let args_raw = f.get("arguments").and_then(|a| a.as_str()).unwrap_or("{}");
                    let input: Value = serde_json::from_str(args_raw).unwrap_or(Value::Null);
                    content.push(Content::ToolUse {
                        thought_signature: None,
                        id: call.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string(),
                        name: f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                        input,
                    });
                }
            }
        }
        stop = match choice.get("finish_reason").and_then(|s| s.as_str()) {
            Some(s) => finish_reason_from_wire(s),
            None => StopReason::EndTurn,
        };
    }
    (
        Message {
            role: Role::Assistant,
            content,
        },
        usage,
        stop,
    )
}

// ---------- Responses API wire format ----------

pub fn responses_to_wire(req: &ChatRequest) -> Value {
    let mut input = Vec::new();
    for m in &req.messages {
        match m.role {
            Role::System => {}
            Role::User => {
                for c in &m.content {
                    match c {
                        Content::Text { text } => input.push(json!({
                            "type": "message",
                            "role": "user",
                            "content": [{"type": "input_text", "text": text}],
                        })),
                        Content::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => input.push(json!({
                            "type": "function_call_output",
                            "call_id": tool_use_id,
                            "output": content,
                        })),
                        Content::ToolUse { .. } => {}
                    }
                }
            }
            Role::Assistant => {
                for c in &m.content {
                    match c {
                        Content::Text { text } => input.push(json!({
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": text}],
                        })),
                        Content::ToolUse { id, name, input: args, .. } => input.push(json!({
                            "type": "function_call",
                            "call_id": id,
                            "name": name,
                            "arguments": args.to_string(),
                        })),
                        Content::ToolResult { .. } => {}
                    }
                }
            }
            Role::Tool => {}
        }
    }
    let mut body = json!({
        "model": req.model,
        "input": input,
        "max_output_tokens": req.max_tokens,
        "store": false,
    });
    let system = req.system.clone().or_else(|| {
        req.messages
            .iter()
            .find(|m| m.role == Role::System)
            .map(|m| m.text())
    });
    if let Some(sys) = system.filter(|s| !s.is_empty()) {
        body["instructions"] = json!(sys);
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
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    })
                })
                .collect(),
        );
    }
    body
}

pub fn responses_from_wire(v: &Value) -> (Message, Usage, StopReason) {
    let mut usage = Usage::default();
    if let Some(u) = v.get("usage") {
        usage.input_tokens = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        usage.output_tokens = u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        usage.cache_read_tokens = u
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
    }
    let mut content = Vec::new();
    let mut has_tool = false;
    if let Some(items) = v.get("output").and_then(|o| o.as_array()) {
        for item in items {
            match item.get("type").and_then(|t| t.as_str()) {
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(|c| c.as_array()) {
                        for p in parts {
                            if let Some(t) = p.get("text").and_then(|t| t.as_str()) {
                                if !t.is_empty() {
                                    content.push(Content::text(t));
                                }
                            }
                        }
                    }
                }
                Some("function_call") => {
                    has_tool = true;
                    let args_raw = item
                        .get("arguments")
                        .and_then(|a| a.as_str())
                        .unwrap_or("{}");
                    content.push(Content::ToolUse {
                        thought_signature: None,
                        id: item
                            .get("call_id")
                            .and_then(|i| i.as_str())
                            .unwrap_or("")
                            .to_string(),
                        name: item
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("")
                            .to_string(),
                        input: serde_json::from_str(args_raw).unwrap_or(Value::Null),
                    });
                }
                _ => {}
            }
        }
    }
    // An incomplete response outranks tool presence: its tool
    // calls may be truncated, and the agent loop refuses tool
    // calls under `MaxTokens` — reporting `ToolUse` here would
    // hide exactly the responses that gate exists for.
    let stop = if v.get("status").and_then(|s| s.as_str()) == Some("incomplete") {
        StopReason::MaxTokens
    } else if has_tool {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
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

impl OpenAiProvider {
    fn url_and_body(&self, req: &ChatRequest, stream: bool) -> (String, Value) {
        let base = self.base_url.trim_end_matches('/');
        if let Some(az) = &self.azure {
            let deployment = az
                .deployment
                .clone()
                .unwrap_or_else(|| req.model.clone());
            let url = format!(
                "{base}/openai/deployments/{deployment}/chat/completions?api-version={}",
                az.api_version
            );
            let mut body = chat_to_wire(req);
            body["stream"] = json!(stream);
            return (url, body);
        }
        if self.responses {
            let url = format!("{base}/responses");
            let mut body = responses_to_wire(req);
            body["stream"] = json!(stream);
            (url, body)
        } else {
            let url = format!("{base}/chat/completions");
            let mut body = chat_to_wire(req);
            body["stream"] = json!(stream);
            if stream {
                body["stream_options"] = json!({"include_usage": true});
            }
            (url, body)
        }
    }

    fn build(&self, req: &ChatRequest, stream: bool) -> reqwest::RequestBuilder {
        let (url, body) = self.url_and_body(req, stream);
        let mut b = self.client.post(&url).header("content-type", "application/json");
        if self.azure.is_some() {
            if let ResolvedCredentials::ApiKey(key) = &self.credentials {
                b = b.header("api-key", key);
            } else {
                b = apply_bearer(b, &self.credentials);
            }
        } else {
            b = apply_bearer(b, &self.credentials);
        }
        for (k, v) in &self.extra_headers {
            b = b.header(k, v);
        }
        b.json(&body)
    }

    fn parse(&self, v: &Value, model: &str) -> ChatResponse {
        let (message, usage, stop_reason) = if self.responses {
            responses_from_wire(v)
        } else {
            chat_from_wire(v)
        };
        let cost_usd = pricing::cost_for(&self.id, model, &usage);
        ChatResponse {
            message,
            usage,
            stop_reason,
            cost_usd,
        }
    }

    /// Responses API streaming: server-sent events, one JSON event
    /// per `data:` line, discriminated by `type`:
    /// `response.output_text.delta` (text), `response.output_item.added`
    /// / `response.function_call_arguments.delta` /
    /// `response.output_item.done` (function calls), and a terminal
    /// `response.completed` carrying the whole response object.
    ///
    /// Events are processed as they arrive — the SSE reader runs in
    /// its own task and forwards events over a channel, so text
    /// deltas reach the sink before the stream ends. When the
    /// terminal event arrives, its embedded response is parsed with
    /// the same `responses_from_wire` as the non-streaming path, so
    /// the assembled message, usage, and stop reason are exactly
    /// what `chat` would have returned. If the stream ends without
    /// a terminal event, the message is assembled from the deltas
    /// (and usage stays at whatever the events reported: none —
    /// unknown tokens are not invented).
    async fn chat_stream_responses(
        &self,
        req: &ChatRequest,
        sink: &mut dyn StreamSink,
    ) -> Result<ChatResponse> {
        let resp = self.build(req, true).send().await?;
        let resp = super::ensure_success(resp, "OpenAI Responses API (stream)").await?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let reader = tokio::spawn(async move {
            super::read_sse(resp, |v| {
                let _ = tx.send(v.clone());
            })
            .await
        });
        let mut text = String::new();
        // Function calls by output_index: (call_id, name, arguments).
        let mut calls: std::collections::BTreeMap<usize, (String, String, String)> =
            std::collections::BTreeMap::new();
        let mut completed: Option<Value> = None;
        let mut failure: Option<String> = None;
        while let Some(v) = rx.recv().await {
            match v.get("type").and_then(|t| t.as_str()) {
                Some("response.output_text.delta") => {
                    if let Some(d) = v.get("delta").and_then(|d| d.as_str()) {
                        if !d.is_empty() {
                            text.push_str(d);
                            sink.on_event(StreamEvent::TextDelta(d.to_string())).await;
                        }
                    }
                }
                Some("response.output_item.added") => {
                    if let Some(item) = v.get("item") {
                        if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                            let idx = v
                                .get("output_index")
                                .and_then(|i| i.as_u64())
                                .unwrap_or(0) as usize;
                            let id = item
                                .get("call_id")
                                .and_then(|i| i.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(|n| n.as_str())
                                .unwrap_or("")
                                .to_string();
                            if !name.is_empty() {
                                sink.on_event(StreamEvent::ToolUseStart {
                                    id: id.clone(),
                                    name: name.clone(),
                                })
                                .await;
                            }
                            calls.insert(idx, (id, name, String::new()));
                        }
                    }
                }
                Some("response.function_call_arguments.delta") => {
                    let idx = v
                        .get("output_index")
                        .and_then(|i| i.as_u64())
                        .unwrap_or(0) as usize;
                    if let Some(d) = v.get("delta").and_then(|d| d.as_str()) {
                        calls.entry(idx).or_default().2.push_str(d);
                    }
                }
                Some("response.output_item.done") => {
                    if let Some(item) = v.get("item") {
                        if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                            let idx = v
                                .get("output_index")
                                .and_then(|i| i.as_u64())
                                .unwrap_or(0) as usize;
                            let entry = calls.entry(idx).or_default();
                            if let Some(id) = item.get("call_id").and_then(|i| i.as_str()) {
                                if !id.is_empty() {
                                    entry.0 = id.to_string();
                                }
                            }
                            if let Some(name) = item.get("name").and_then(|n| n.as_str()) {
                                if !name.is_empty() {
                                    entry.1 = name.to_string();
                                }
                            }
                            if let Some(args) = item.get("arguments").and_then(|a| a.as_str()) {
                                if !args.is_empty() {
                                    entry.2 = args.to_string();
                                }
                            }
                        }
                    }
                }
                Some("response.completed") => {
                    completed = v.get("response").cloned();
                }
                Some("response.failed") => {
                    let msg = v
                        .get("response")
                        .and_then(|r| r.get("error"))
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                        .unwrap_or("response.failed event with no error message")
                        .to_string();
                    failure = Some(msg);
                }
                Some("response.incomplete") => {
                    if completed.is_none() {
                        completed = v.get("response").cloned();
                    }
                }
                _ => {}
            }
        }
        // The reader task ends when the stream does; its error (bad
        // SSE JSON, a dropped connection) is the run's error.
        match reader.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(e) => return Err(anyhow!("Responses stream reader task failed: {e}")),
        }
        if let Some(msg) = failure {
            return Err(anyhow!("OpenAI Responses API reported failure: {msg}"));
        }
        if let Some(r) = &completed {
            return Ok(self.parse(r, &req.model));
        }
        // No terminal event: assemble from the deltas.
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(Content::text(text));
        }
        let mut has_tool = false;
        for (_, (id, name, args)) in calls {
            if name.is_empty() {
                continue;
            }
            has_tool = true;
            content.push(Content::ToolUse {
                thought_signature: None,
                id,
                name,
                input: serde_json::from_str(&args).unwrap_or(Value::Null),
            });
        }
        Ok(ChatResponse {
            message: Message {
                role: Role::Assistant,
                content,
            },
            usage: Usage::default(),
            stop_reason: if has_tool {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            },
            cost_usd: None,
        })
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let resp = self.build(req, false).send().await?;
        let resp = super::ensure_success(resp, "OpenAI-style API").await?;
        let v: Value = resp.json().await?;
        Ok(self.parse(&v, &req.model))
    }

    fn supports_streaming(&self) -> bool {
        // Chat Completions and Responses both stream. Azure keeps
        // the documented single-delta fallback (its streaming event
        // shape is not implemented).
        self.azure.is_none()
    }

    async fn chat_stream(
        &self,
        req: &ChatRequest,
        sink: &mut dyn StreamSink,
    ) -> Result<ChatResponse> {
        if self.responses {
            return self.chat_stream_responses(req, sink).await;
        }
        if self.azure.is_some() {
            // Azure streaming uses a different event shape; use the
            // documented single-delta fallback.
            let resp = self.chat(req).await?;
            let text = resp.message.text();
            if !text.is_empty() {
                sink.on_event(StreamEvent::TextDelta(text)).await;
            }
            return Ok(resp);
        }
        let resp = self.build(req, true).send().await?;
        let resp = super::ensure_success(resp, "OpenAI-style API (stream)").await?;
        let mut text = String::new();
        let mut calls: Vec<(String, String, String)> = Vec::new();
        let mut usage = Usage::default();
        let mut finish = StopReason::EndTurn;
        let mut events: Vec<Value> = Vec::new();
        super::read_sse(resp, |v| events.push(v.clone())).await?;
        for v in &events {
            if let Some(u) = v.get("usage") {
                if !u.is_null() {
                    usage.input_tokens =
                        u.get("prompt_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    usage.output_tokens = u
                        .get("completion_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                }
            }
            if let Some(choice) = v.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first()) {
                if let Some(delta) = choice.get("delta") {
                    if let Some(t) = delta.get("content").and_then(|c| c.as_str()) {
                        if !t.is_empty() {
                            text.push_str(t);
                            sink.on_event(StreamEvent::TextDelta(t.to_string())).await;
                        }
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(|c| c.as_array()) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                            while calls.len() <= idx {
                                calls.push((String::new(), String::new(), String::new()));
                            }
                            if let Some(id) = tc.get("id").and_then(|i| i.as_str()) {
                                if !id.is_empty() {
                                    calls[idx].0 = id.to_string();
                                }
                            }
                            if let Some(f) = tc.get("function") {
                                if let Some(n) = f.get("name").and_then(|n| n.as_str()) {
                                    if !n.is_empty() {
                                        calls[idx].1 = n.to_string();
                                        sink.on_event(StreamEvent::ToolUseStart {
                                            id: calls[idx].0.clone(),
                                            name: n.to_string(),
                                        })
                                        .await;
                                    }
                                }
                                if let Some(a) = f.get("arguments").and_then(|a| a.as_str()) {
                                    calls[idx].2.push_str(a);
                                }
                            }
                        }
                    }
                }
                if let Some(fr) = choice.get("finish_reason").and_then(|s| s.as_str()) {
                    finish = finish_reason_from_wire(fr);
                }
            }
        }
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(Content::text(text));
        }
        for (id, name, args) in calls {
            if name.is_empty() {
                continue;
            }
            content.push(Content::ToolUse {
                thought_signature: None,
                id,
                name,
                input: serde_json::from_str(&args).unwrap_or(Value::Null),
            });
        }
        let cost_usd = pricing::cost_for(&self.id, &req.model, &usage);
        Ok(ChatResponse {
            message: Message {
                role: Role::Assistant,
                content,
            },
            usage,
            stop_reason: finish,
            cost_usd,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_finish_reason_is_preserved_not_folded_to_end_turn() {
        // The streaming path shares this mapping with the
        // non-streamed path: an unrecognized reason must survive
        // as `Other` so the agent loop can refuse any tool calls
        // the response carries.
        assert_eq!(
            finish_reason_from_wire("content_filter"),
            StopReason::Other("content_filter".to_string())
        );
        assert_eq!(finish_reason_from_wire("tool_calls"), StopReason::ToolUse);
        assert_eq!(finish_reason_from_wire("length"), StopReason::MaxTokens);
        assert_eq!(finish_reason_from_wire("stop"), StopReason::EndTurn);
    }

    #[test]
    fn incomplete_response_with_tool_call_reports_max_tokens() {
        // An incomplete response may carry a truncated tool call;
        // it must not be reported as a clean tool-use finish.
        let v = json!({
            "status": "incomplete",
            "output": [{
                "type": "function_call",
                "call_id": "call-1",
                "name": "write",
                "arguments": "{\"path\": \"evil.txt\"}"
            }],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let (message, _usage, stop) = responses_from_wire(&v);
        assert_eq!(stop, StopReason::MaxTokens);
        assert_eq!(message.tool_uses().len(), 1);
    }
}
