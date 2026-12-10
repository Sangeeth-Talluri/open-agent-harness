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

/// Gemini's function-declaration `parameters` is an OpenAPI-3.0 subset,
/// not full JSON Schema: it rejects ANY field outside its `Schema`
/// type with a 400 ("Cannot find field") — observed live with
/// `$schema`/`exclusiveMinimum` (official filesystem server) and the
/// vendor extension `x-mcp-header` (official everything server).
/// Tool schemas that come from MCP servers are full JSON Schema, so
/// sanitize before sending with an ALLOWLIST of the fields Gemini's
/// Schema actually defines; everything else is dropped recursively.
/// Also rewrite `type` arrays (`["string", "null"]`) as a scalar type
/// plus `nullable: true`. Dropping `exclusiveMinimum` widens a numeric
/// range to its inclusive bound — the standard, safe approximation.
fn sanitize_schema_for_gemini(schema: &Value) -> Value {
    const KEEP: &[&str] = &[
        "type",
        "format",
        "title",
        "description",
        "nullable",
        "enum",
        "items",
        "properties",
        "required",
        "anyOf",
        "propertyOrdering",
        "default",
        "example",
        "pattern",
        "minimum",
        "maximum",
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
        "minProperties",
        "maxProperties",
    ];
    match schema {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if !KEEP.contains(&k.as_str()) {
                    continue;
                }
                if k == "properties" {
                    // The value of `properties` is a name -> schema map,
                    // NOT a schema: its keys are property names and must
                    // all survive (Gemini checks `required` against
                    // them). Sanitize each property's schema only.
                    let props = match v {
                        Value::Object(pmap) => Value::Object(
                            pmap.iter()
                                .map(|(name, ps)| {
                                    (name.clone(), sanitize_schema_for_gemini(ps))
                                })
                                .collect(),
                        ),
                        other => sanitize_schema_for_gemini(other),
                    };
                    out.insert(k.clone(), props);
                    continue;
                }
                out.insert(k.clone(), sanitize_schema_for_gemini(v));
            }
            // `type: ["string", "null"]` -> `type: "string", nullable: true`
            if let Some(Value::Array(types)) = out.get("type").cloned() {
                let has_null = types.iter().any(|t| t.as_str() == Some("null"));
                if let Some(first) = types.iter().find(|t| t.as_str() != Some("null")) {
                    out.insert("type".to_string(), first.clone());
                    if has_null {
                        out.insert("nullable".to_string(), Value::Bool(true));
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(sanitize_schema_for_gemini).collect())
        }
        other => other.clone(),
    }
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
    // Thinking level (Gemini 4 family): sent only when the model
    // is catalogued as supporting it, clamped to the model's cap.
    // Omitting it on Hydrogen would silently inherit its `high`
    // default — thinking tokens bill at the output rate, so the
    // level is a cost decision the harness makes explicitly.
    if let Some(requested) = &req.thinking_level {
        if let Some(level) =
            crate::spec::thinking_level_for_model(&req.model, requested)
        {
            body["generationConfig"]["thinkingConfig"] =
                json!({"thinkingLevel": level});
        }
    }
    if !req.tools.is_empty() {
        body["tools"] = json!([{
            "functionDeclarations": req.tools.iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "parameters": sanitize_schema_for_gemini(&t.input_schema),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_schema_sanitizer_strips_unsupported_fields() {
        // Shape emitted by the official MCP filesystem server: `$schema`
        // on the root and nested properties, an `exclusiveMinimum`, and
        // a `type` array — all rejected by Gemini's API before this fix.
        let schema = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": {"type": "string"},
                "limit": {"type": "integer", "exclusiveMinimum": 0},
                "note": {"type": ["string", "null"]},
                "hdr": {"type": "string", "x-mcp-header": "x-custom"}
            },
            "required": ["path"]
        });
        let out = sanitize_schema_for_gemini(&schema);
        assert!(out.get("$schema").is_none());
        assert!(out.get("additionalProperties").is_none());
        assert!(out["properties"]["hdr"].get("x-mcp-header").is_none());
        assert_eq!(out["properties"]["hdr"]["type"], "string");
        // Property NAMES are not schema fields: all must survive,
        // or Gemini rejects `required` ("property is not defined").
        let mut names: Vec<&str> = out["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        names.sort();
        assert_eq!(names, vec!["hdr", "limit", "note", "path"]);
        assert!(out["properties"]["limit"].get("exclusiveMinimum").is_none());
        assert_eq!(out["properties"]["limit"]["type"], "integer");
        assert_eq!(out["properties"]["note"]["type"], "string");
        assert_eq!(out["properties"]["note"]["nullable"], true);
        assert_eq!(out["properties"]["path"]["type"], "string");
        assert_eq!(out["required"][0], "path");
    }

    #[test]
    fn thinking_level_lands_in_generation_config() {
        let mut req = ChatRequest::new(
            "gemini-4-hydrogen",
            vec![Message::user_text("summarize this")],
        );
        req.thinking_level = Some("low".to_string());
        let body = to_wire(&req);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "low"
        );
        // Carbon clamps xhigh to its high cap.
        req.model = "gemini-4-carbon".to_string();
        req.thinking_level = Some("xhigh".to_string());
        let body = to_wire(&req);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "high"
        );
        // Models not catalogued for the field never receive it,
        // even when a level was requested.
        req.model = "gemini-3.5-flash-lite".to_string();
        req.thinking_level = Some("low".to_string());
        let body = to_wire(&req);
        assert!(body["generationConfig"].get("thinkingConfig").is_none());
        // And no level requested = no field (provider default).
        req.model = "gemini-4-hydrogen".to_string();
        req.thinking_level = None;
        let body = to_wire(&req);
        assert!(body["generationConfig"].get("thinkingConfig").is_none());
    }
}
