//! Google Gemini adapter (generateContent API). Works with an API
//! key (`x-goog-api-key`) or an OAuth/ADC access token (Bearer) —
//! the same adapter can therefore target AI Studio, or a Vertex AI
//! endpoint when the base URL is overridden.

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::auth::ResolvedCredentials;
use crate::pricing;
use crate::provider::Provider;
use crate::types::*;

pub struct GeminiProvider {
    pub id: String,
    pub client: reqwest::Client,
    pub base_url: String,
    pub credentials: ResolvedCredentials,
}

pub fn to_wire(req: &ChatRequest) -> Value {
    let names = super::tool_name_map(&req.messages);
    let mut contents = Vec::new();
    for m in &req.messages {
        match m.role {
            Role::System => {}
            Role::User => {
                let mut parts = Vec::new();
                for c in &m.content {
                    match c {
                        Content::Text { text } => parts.push(json!({"text": text})),
                        Content::ToolResult { tool_use_id, content, .. } => {
                            let name = names.get(tool_use_id).cloned().unwrap_or_default();
                            parts.push(json!({
                                "functionResponse": {
                                    "name": name,
                                    "response": {"result": content},
                                }
                            }));
                        }
                        Content::ToolUse { .. } => {}
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
            Role::Assistant => {
                let mut parts = Vec::new();
                for c in &m.content {
                    match c {
                        Content::Text { text } => parts.push(json!({"text": text})),
                        Content::ToolUse { name, input, thought_signature, .. } => {
                            let mut part = json!({"functionCall": {"name": name, "args": input}});
                            // Gemini 3.x requires the thoughtSignature the
                            // model issued with this call to be echoed back
                            // on the functionCall part, verbatim.
                            if let Some(sig) = thought_signature {
                                part["thoughtSignature"] = json!(sig);
                            }
                            parts.push(part)
                        }
                        Content::ToolResult { .. } => {}
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            Role::Tool => {}
        }
    }
    let mut body = json!({
        "contents": contents,
        "generationConfig": {"maxOutputTokens": req.max_tokens},
    });
    let system = req.system.clone().or_else(|| {
        req.messages
            .iter()
            .find(|m| m.role == Role::System)
            .map(|m| m.text())
    });
    if let Some(sys) = system.filter(|s| !s.is_empty()) {
        body["systemInstruction"] = json!({"parts": [{"text": sys}]});
    }
    if let Some(t) = req.temperature {
        body["generationConfig"]["temperature"] = json!(t);
    }
    if !req.tools.is_empty() {
        body["tools"] = json!([{
            "functionDeclarations": req.tools.iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "parameters": t.input_schema,
            })).collect::<Vec<_>>(),
        }]);
    }
    body
}

pub fn from_wire(v: &Value) -> (Message, Usage, StopReason) {
    let mut usage = Usage::default();
    if let Some(u) = v.get("usageMetadata") {
        usage.input_tokens = u.get("promptTokenCount").and_then(|x| x.as_u64()).unwrap_or(0);
        usage.output_tokens = u
            .get("candidatesTokenCount")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        usage.cache_read_tokens = u
            .get("cachedContentTokenCount")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
    }
    let mut content = Vec::new();
    let mut stop = StopReason::EndTurn;
    let mut counter = 0usize;
    if let Some(cand) = v
        .get("candidates")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
    {
        if let Some(parts) = cand
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.as_array())
        {
            for p in parts {
                if let Some(t) = p.get("text").and_then(|t| t.as_str()) {
                    if !t.is_empty() {
                        content.push(Content::text(t));
                    }
                }
                if let Some(fc) = p.get("functionCall") {
                    counter += 1;
                    content.push(Content::ToolUse {
                        // Gemini does not return call ids; synthesize a
                        // stable one for the conversation round-trip.
                        id: format!("gemini-call-{counter}"),
                        name: fc.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                        input: fc.get("args").cloned().unwrap_or(Value::Null),
                        // Gemini 3.x signs functionCall parts; the
                        // signature must round-trip or the next request
                        // is rejected (see to_wire).
                        thought_signature: p
                            .get("thoughtSignature")
                            .and_then(|s| s.as_str())
                            .map(|s| s.to_string()),
                    });
                }
            }
        }
        stop = match cand.get("finishReason").and_then(|s| s.as_str()) {
            Some("MAX_TOKENS") => StopReason::MaxTokens,
            Some("STOP") => {
                if content.iter().any(|c| matches!(c, Content::ToolUse { .. })) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                }
            }
            Some(other) => StopReason::Other(other.to_string()),
            None => StopReason::EndTurn,
        };
        if content.iter().any(|c| matches!(c, Content::ToolUse { .. })) && stop == StopReason::EndTurn {
            stop = StopReason::ToolUse;
        }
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

#[async_trait]
impl Provider for GeminiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.base_url.trim_end_matches('/'),
            req.model
        );
        let mut b = self.client.post(&url).header("content-type", "application/json");
        match &self.credentials {
            ResolvedCredentials::ApiKey(key) => {
                b = b.header("x-goog-api-key", key);
            }
            ResolvedCredentials::BearerToken(token) => {
                b = b.bearer_auth(token);
            }
            _ => {}
        }
        let resp = b.json(&to_wire(req)).send().await?;
        let resp = super::ensure_success(resp, "Gemini API").await?;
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
