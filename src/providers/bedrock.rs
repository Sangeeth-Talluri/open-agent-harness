//! AWS Bedrock adapter using the Converse API — one wire format for
//! every Bedrock model family (Claude, Llama, Mistral, Titan, …).
//! Requests are SigV4-signed with credentials from the AWS chain, or
//! sent with a Bedrock API key as a Bearer token when one is set.

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::auth::ResolvedCredentials;
use crate::cloud;
use crate::pricing;
use crate::provider::Provider;
use crate::types::*;

pub struct BedrockProvider {
    pub id: String,
    pub client: reqwest::Client,
    pub base_url: String,
    pub region: String,
    pub credentials: ResolvedCredentials,
}

pub fn to_wire(req: &ChatRequest) -> Value {
    let mut messages = Vec::new();
    for m in &req.messages {
        match m.role {
            Role::System => {}
            Role::User => {
                let mut blocks = Vec::new();
                for c in &m.content {
                    match c {
                        Content::Text { text } => blocks.push(json!({"text": text})),
                        Content::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                        } => blocks.push(json!({
                            "toolResult": {
                                "toolUseId": tool_use_id,
                                "content": [{"text": content}],
                                "status": if *is_error { "error" } else { "success" },
                            }
                        })),
                        Content::ToolUse { .. } => {}
                    }
                }
                if !blocks.is_empty() {
                    messages.push(json!({"role": "user", "content": blocks}));
                }
            }
            Role::Assistant => {
                let mut blocks = Vec::new();
                for c in &m.content {
                    match c {
                        Content::Text { text } => blocks.push(json!({"text": text})),
                        Content::ToolUse { id, name, input } => blocks.push(json!({
                            "toolUse": {"toolUseId": id, "name": name, "input": input}
                        })),
                        Content::ToolResult { .. } => {}
                    }
                }
                if !blocks.is_empty() {
                    messages.push(json!({"role": "assistant", "content": blocks}));
                }
            }
            Role::Tool => {}
        }
    }
    let mut body = json!({
        "messages": messages,
        "inferenceConfig": {"maxTokens": req.max_tokens},
    });
    let system = req.system.clone().or_else(|| {
        req.messages
            .iter()
            .find(|m| m.role == Role::System)
            .map(|m| m.text())
    });
    if let Some(sys) = system.filter(|s| !s.is_empty()) {
        body["system"] = json!([{"text": sys}]);
    }
    if let Some(t) = req.temperature {
        body["inferenceConfig"]["temperature"] = json!(t);
    }
    if !req.tools.is_empty() {
        body["toolConfig"] = json!({
            "tools": req.tools.iter().map(|t| json!({
                "toolSpec": {
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": {"json": t.input_schema},
                }
            })).collect::<Vec<_>>(),
        });
    }
    body
}

pub fn from_wire(v: &Value) -> (Message, Usage, StopReason) {
    let mut usage = Usage::default();
    if let Some(u) = v.get("usage") {
        usage.input_tokens = u.get("inputTokens").and_then(|x| x.as_u64()).unwrap_or(0);
        usage.output_tokens = u.get("outputTokens").and_then(|x| x.as_u64()).unwrap_or(0);
        usage.cache_read_tokens = u
            .get("cacheReadInputTokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        usage.cache_write_tokens = u
            .get("cacheWriteInputTokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
    }
    let mut content = Vec::new();
    if let Some(blocks) = v
        .get("output")
        .and_then(|o| o.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
    {
        for b in blocks {
            if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                if !t.is_empty() {
                    content.push(Content::text(t));
                }
            }
            if let Some(tu) = b.get("toolUse") {
                content.push(Content::ToolUse {
                    id: tu
                        .get("toolUseId")
                        .and_then(|i| i.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: tu.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                    input: tu.get("input").cloned().unwrap_or(Value::Null),
                });
            }
        }
    }
    let stop = match v.get("stopReason").and_then(|s| s.as_str()) {
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("end_turn") | Some("stop_sequence") => StopReason::EndTurn,
        Some(other) => StopReason::Other(other.to_string()),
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

#[async_trait]
impl Provider for BedrockProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = format!(
            "{}/model/{}/converse",
            self.base_url.trim_end_matches('/'),
            urlencoding::encode(&req.model)
        );
        let body = serde_json::to_vec(&to_wire(req))?;
        let mut builder = self
            .client
            .post(&url)
            .header("content-type", "application/json");
        match &self.credentials {
            ResolvedCredentials::Aws(creds) => {
                let parsed = url::Url::parse(&url)?;
                let signed = cloud::sigv4_sign(
                    "POST",
                    &parsed,
                    &[("content-type".to_string(), "application/json".to_string())],
                    &body,
                    creds,
                    &self.region,
                    "bedrock",
                    &cloud::amz_date_now(),
                );
                builder = builder
                    .header("authorization", signed.authorization)
                    .header("x-amz-date", signed.amz_date)
                    .header("x-amz-content-sha256", signed.content_sha256);
                if let Some(tok) = &creds.session_token {
                    builder = builder.header("x-amz-security-token", tok);
                }
            }
            ResolvedCredentials::ApiKey(key) | ResolvedCredentials::BearerToken(key) => {
                builder = builder.bearer_auth(key);
            }
            _ => return Err(anyhow!("Bedrock requires AWS credentials or a Bedrock API key")),
        }
        let resp = builder.body(body).send().await?;
        let resp = super::ensure_success(resp, "Bedrock Converse API").await?;
        let v: Value = resp.json().await?;
        let (message, usage, stop_reason) = from_wire(&v);
        // Bedrock model ids are prefixed (anthropic.claude-…);
        // pricing lookup falls back to the model-family price.
        let cost_usd = pricing::cost_for("bedrock", &req.model, &usage)
            .or_else(|| pricing::cost_for("anthropic", &req.model, &usage));
        Ok(ChatResponse {
            message,
            usage,
            stop_reason,
            cost_usd,
        })
    }
}
