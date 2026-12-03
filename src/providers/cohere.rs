//! Cohere v2 chat API adapter.

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::pricing;
use crate::provider::{apply_bearer, Provider};
use crate::types::*;

pub struct CohereProvider {
    pub id: String,
    pub client: reqwest::Client,
    pub base_url: String,
    pub credentials: crate::auth::ResolvedCredentials,
}

pub fn to_wire(req: &ChatRequest) -> Value {
    let mut messages = Vec::new();
    if let Some(sys) = req.system.clone().or_else(|| {
        req.messages
            .iter()
            .find(|m| m.role == Role::System)
            .map(|m| m.text())
    }) {
        if !sys.is_empty() {
            messages.push(json!({"role": "system", "content": sys}));
        }
    }
    for m in &req.messages {
        match m.role {
            Role::System => {}
            Role::User => {
                for c in &m.content {
                    match c {
                        Content::Text { text } => {
                            messages.push(json!({"role": "user", "content": text}))
                        }
                        Content::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => messages.push(json!({
                            "role": "tool",
                            "tool_call_id": tool_use_id,
                            "content": [{"type": "text", "text": content}],
                        })),
                        Content::ToolUse { .. } => {}
                    }
                }
            }
            Role::Assistant => {
                let mut msg = json!({"role": "assistant"});
                let t = m.text();
                if !t.is_empty() {
                    msg["content"] = json!(t);
                }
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
        "max_tokens": req.max_tokens,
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

pub fn from_wire(v: &Value) -> (Message, Usage, StopReason) {
    let mut usage = Usage::default();
    if let Some(u) = v.get("usage") {
        let tokens = u.get("tokens").unwrap_or(u);
        usage.input_tokens = tokens
            .get("input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        usage.output_tokens = tokens
            .get("output_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
    }
    let mut content = Vec::new();
    if let Some(msg) = v.get("message") {
        if let Some(parts) = msg.get("content").and_then(|c| c.as_array()) {
            for p in parts {
                if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                    if let Some(t) = p.get("text").and_then(|t| t.as_str()) {
                        if !t.is_empty() {
                            content.push(Content::text(t));
                        }
                    }
                }
            }
        }
        if let Some(calls) = msg.get("tool_calls").and_then(|c| c.as_array()) {
            for call in calls {
                let f = call.get("function").cloned().unwrap_or(Value::Null);
                let args_raw = f.get("arguments").and_then(|a| a.as_str()).unwrap_or("{}");
                content.push(Content::ToolUse {
                    thought_signature: None,
                    id: call.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string(),
                    name: f.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                    input: serde_json::from_str(args_raw).unwrap_or(Value::Null),
                });
            }
        }
    }
    let stop = match v.get("finish_reason").and_then(|s| s.as_str()) {
        Some("TOOL_CALL") => StopReason::ToolUse,
        Some("MAX_TOKENS") => StopReason::MaxTokens,
        Some("COMPLETE") => {
            if content.iter().any(|c| matches!(c, Content::ToolUse { .. })) {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            }
        }
        Some(other) => StopReason::Other(other.to_string()),
        None => {
            if content.iter().any(|c| matches!(c, Content::ToolUse { .. })) {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            }
        }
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

#[async_trait]
impl Provider for CohereProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = format!("{}/v2/chat", self.base_url.trim_end_matches('/'));
        let resp = apply_bearer(
            self.client.post(&url).header("content-type", "application/json"),
            &self.credentials,
        )
        .json(&to_wire(req))
        .send()
        .await?;
        let resp = super::ensure_success(resp, "Cohere API").await?;
        let v: Value = resp.json().await?;
        let (message, usage, stop_reason) = from_wire(&v);
        let cost_usd = pricing::cost_for(&self.id, &req.model, &usage);
        Ok(ChatResponse {
            message,
            usage,
            stop_reason,
            cost_usd,
        })
    }
}
