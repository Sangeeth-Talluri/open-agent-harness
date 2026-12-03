//! AWS Bedrock adapter using the Converse API — one wire format for
//! every Bedrock model family (Claude, Llama, Mistral, Titan, …).
//! Requests are SigV4-signed with credentials from the AWS chain, or
//! sent with a Bedrock API key as a Bearer token when one is set.

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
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
                        Content::ToolUse { id, name, input, .. } => blocks.push(json!({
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
                    thought_signature: None,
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

// ---------------- AWS event-stream framing (ConverseStream) ----------------
//
// `converse-stream` answers in the AWS event-stream binary framing:
// each message is
//
//   total_len u32be | headers_len u32be | prelude_crc u32be |
//   headers | payload | message_crc u32be
//
// where both CRCs are CRC-32 (IEEE) — the prelude CRC covers the
// first 8 bytes, the message CRC covers everything before it.
// Headers are length-prefixed typed name/value pairs; the ones this
// client reads (`:event-type`, `:message-type`, `:exception-type`)
// are strings (type 7). The parser is incremental: feed it bytes as
// they arrive; it yields one frame at a time and keeps the rest.

/// CRC-32 (IEEE 802.3, polynomial 0xEDB88320) — the event-stream
/// checksum. Verified against the standard "123456789" vector in
/// the tests below.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    use std::sync::OnceLock;
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *slot = c;
        }
        t
    });
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// One decoded event-stream frame: its string headers and payload.
#[derive(Debug, Clone, PartialEq)]
pub struct EventFrame {
    pub headers: Vec<(String, String)>,
    pub payload: Vec<u8>,
}

impl EventFrame {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

fn read_u32be(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Parse the header block, returning (string headers, bytes used).
/// Non-string values are skipped by their encoded size so framing
/// stays aligned; a malformed block is an error, never a guess.
fn parse_event_headers(mut b: &[u8]) -> Result<(Vec<(String, String)>, usize)> {
    let start_len = b.len();
    let mut out = Vec::new();
    while !b.is_empty() {
        let name_len = b[0] as usize;
        b = &b[1..];
        if b.len() < name_len + 1 {
            return Err(anyhow!("event-stream header block is truncated"));
        }
        let name = String::from_utf8_lossy(&b[..name_len]).into_owned();
        b = &b[name_len..];
        let value_type = b[0];
        b = &b[1..];
        match value_type {
            0 | 1 => {
                // bool: no payload bytes.
            }
            2 => {
                if b.is_empty() {
                    return Err(anyhow!("event-stream header value is truncated"));
                }
                b = &b[1..];
            }
            3 => {
                if b.len() < 2 {
                    return Err(anyhow!("event-stream header value is truncated"));
                }
                b = &b[2..];
            }
            4 => {
                if b.len() < 4 {
                    return Err(anyhow!("event-stream header value is truncated"));
                }
                b = &b[4..];
            }
            5 | 8 => {
                // long / timestamp: 8 bytes.
                if b.len() < 8 {
                    return Err(anyhow!("event-stream header value is truncated"));
                }
                b = &b[8..];
            }
            6 | 7 => {
                if b.len() < 2 {
                    return Err(anyhow!("event-stream header value is truncated"));
                }
                let vlen = u16::from_be_bytes([b[0], b[1]]) as usize;
                b = &b[2..];
                if b.len() < vlen {
                    return Err(anyhow!("event-stream header value is truncated"));
                }
                if value_type == 7 {
                    out.push((name, String::from_utf8_lossy(&b[..vlen]).into_owned()));
                }
                b = &b[vlen..];
            }
            9 => {
                if b.len() < 16 {
                    return Err(anyhow!("event-stream header value is truncated"));
                }
                b = &b[16..];
            }
            other => {
                return Err(anyhow!(
                    "event-stream header has unknown value type {other}"
                ))
            }
        }
    }
    Ok((out, start_len - b.len()))
}

/// Try to decode one frame from the front of `buf`. `Ok(None)`
/// means more bytes are needed; `Ok(Some((frame, len)))` consumed
/// `len` bytes. CRC mismatches and malformed lengths are errors.
pub fn parse_event_frame(buf: &[u8]) -> Result<Option<(EventFrame, usize)>> {
    if buf.len() < 12 {
        return Ok(None);
    }
    let total_len = read_u32be(&buf[0..4]) as usize;
    let headers_len = read_u32be(&buf[4..8]) as usize;
    if total_len < 16 || headers_len + 16 > total_len {
        return Err(anyhow!(
            "event-stream frame has impossible lengths (total {total_len}, headers {headers_len})"
        ));
    }
    if buf.len() < total_len {
        return Ok(None);
    }
    let frame = &buf[..total_len];
    if crc32_ieee(&frame[..8]) != read_u32be(&frame[8..12]) {
        return Err(anyhow!("event-stream prelude CRC mismatch"));
    }
    if crc32_ieee(&frame[..total_len - 4]) != read_u32be(&frame[total_len - 4..]) {
        return Err(anyhow!("event-stream message CRC mismatch"));
    }
    let headers_bytes = &frame[12..12 + headers_len];
    let (headers, used) = parse_event_headers(headers_bytes)?;
    if used != headers_len {
        return Err(anyhow!(
            "event-stream headers consumed {used} of {headers_len} bytes"
        ));
    }
    let payload = frame[12 + headers_len..total_len - 4].to_vec();
    Ok(Some((EventFrame { headers, payload }, total_len)))
}

/// Encode one event frame (used by the mock servers in the tests;
/// kept beside the parser so the two cannot drift apart).
pub fn encode_event_frame(event_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut headers = Vec::new();
    for (name, value) in [
        (":message-type", "event"),
        (":event-type", event_type),
        (":content-type", "application/json"),
    ] {
        headers.push(name.len() as u8);
        headers.extend_from_slice(name.as_bytes());
        headers.push(7u8); // string
        headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
        headers.extend_from_slice(value.as_bytes());
    }
    let total_len = 12 + headers.len() + payload.len() + 4;
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&(total_len as u32).to_be_bytes());
    out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    let prelude_crc = crc32_ieee(&out[..8]);
    out.extend_from_slice(&prelude_crc.to_be_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(payload);
    let msg_crc = crc32_ieee(&out);
    out.extend_from_slice(&msg_crc.to_be_bytes());
    out
}

impl BedrockProvider {
    /// Build a signed POST request for `url` with a JSON body —
    /// SigV4 for AWS credentials, Bearer for a Bedrock API key.
    /// Shared by `converse` and `converse-stream`.
    fn signed_post(&self, url: &str, body: &[u8]) -> Result<reqwest::RequestBuilder> {
        let mut builder = self
            .client
            .post(url)
            .header("content-type", "application/json");
        match &self.credentials {
            ResolvedCredentials::Aws(creds) => {
                let parsed = url::Url::parse(url)?;
                let signed = cloud::sigv4_sign(
                    "POST",
                    &parsed,
                    &[("content-type".to_string(), "application/json".to_string())],
                    body,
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
        Ok(builder.body(body.to_vec()))
    }

    fn converse_url(&self, req: &ChatRequest, stream: bool) -> String {
        format!(
            "{}/model/{}/{}",
            self.base_url.trim_end_matches('/'),
            urlencoding::encode(&req.model),
            if stream { "converse-stream" } else { "converse" }
        )
    }

    fn price(&self, req: &ChatRequest, usage: &Usage) -> Option<f64> {
        // Bedrock model ids are prefixed (anthropic.claude-…);
        // pricing lookup falls back to the model-family price.
        pricing::cost_for("bedrock", &req.model, usage)
            .or_else(|| pricing::cost_for("anthropic", &req.model, usage))
    }
}

/// Accumulates ConverseStream content blocks by index while the
/// stream is in flight.
#[derive(Default)]
struct ConverseStreamState {
    /// Per-block text, in arrival order within the block.
    text_blocks: std::collections::BTreeMap<usize, String>,
    /// Per-block tool call: (id, name, partial JSON arguments).
    tool_blocks: std::collections::BTreeMap<usize, (String, String, String)>,
    usage: Usage,
    stop_reason: Option<StopReason>,
}

impl ConverseStreamState {
    fn assemble(&self) -> Message {
        let mut content = Vec::new();
        let mut indices: Vec<usize> = self
            .text_blocks
            .keys()
            .chain(self.tool_blocks.keys())
            .copied()
            .collect();
        indices.sort_unstable();
        indices.dedup();
        for i in indices {
            if let Some(t) = self.text_blocks.get(&i) {
                if !t.is_empty() {
                    content.push(Content::text(t.clone()));
                }
            }
            if let Some((id, name, args)) = self.tool_blocks.get(&i) {
                content.push(Content::ToolUse {
                    thought_signature: None,
                    id: id.clone(),
                    name: name.clone(),
                    input: serde_json::from_str(args).unwrap_or(Value::Null),
                });
            }
        }
        Message {
            role: Role::Assistant,
            content,
        }
    }
}

#[async_trait]
impl Provider for BedrockProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = self.converse_url(req, false);
        let body = serde_json::to_vec(&to_wire(req))?;
        let resp = self.signed_post(&url, &body)?.send().await?;
        let resp = super::ensure_success(resp, "Bedrock Converse API").await?;
        let v: Value = resp.json().await?;
        let (message, usage, stop_reason) = from_wire(&v);
        let cost_usd = self.price(req, &usage);
        Ok(ChatResponse {
            message,
            usage,
            stop_reason,
            cost_usd,
        })
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    /// ConverseStream: the response body is a sequence of binary
    /// event-stream frames (see the codec above). Frames are
    /// parsed incrementally as bytes arrive — text deltas reach
    /// the sink before the stream ends — and the assembled
    /// message/usage/stop reason are built from the same event
    /// payloads the JSON API returns whole.
    ///
    /// Verified against mock servers emitting this framing (see
    /// the integration tests). AWS additionally signs streaming
    /// requests the same way as `converse` (one SigV4 signature
    /// over the request); there is no per-frame signing in the
    /// REST path.
    async fn chat_stream(
        &self,
        req: &ChatRequest,
        sink: &mut dyn StreamSink,
    ) -> Result<ChatResponse> {
        let url = self.converse_url(req, true);
        let body = serde_json::to_vec(&to_wire(req))?;
        let resp = self.signed_post(&url, &body)?.send().await?;
        let resp = super::ensure_success(resp, "Bedrock ConverseStream API").await?;
        let mut state = ConverseStreamState::default();
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buf.extend_from_slice(&chunk);
            while let Some((frame, used)) = parse_event_frame(&buf)? {
                buf.drain(..used);
                // An exception frame is a hard error, not content.
                if frame.header(":message-type") == Some("exception")
                    || frame.header(":message-type") == Some("error")
                {
                    let kind = frame
                        .header(":exception-type")
                        .unwrap_or("unknown")
                        .to_string();
                    let text = String::from_utf8_lossy(&frame.payload).into_owned();
                    return Err(anyhow!(
                        "Bedrock ConverseStream exception '{kind}': {text}"
                    ));
                }
                let event_type = frame.header(":event-type").unwrap_or("").to_string();
                if frame.payload.is_empty() {
                    continue;
                }
                let v: Value = serde_json::from_slice(&frame.payload).map_err(|e| {
                    anyhow!("Bedrock ConverseStream event '{event_type}' has a non-JSON payload: {e}")
                })?;
                match event_type.as_str() {
                    "contentBlockStart" => {
                        let idx = v
                            .get("contentBlockIndex")
                            .and_then(|i| i.as_u64())
                            .unwrap_or(0) as usize;
                        if let Some(tu) = v.get("start").and_then(|s| s.get("toolUse")) {
                            let id = tu
                                .get("toolUseId")
                                .and_then(|i| i.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = tu
                                .get("name")
                                .and_then(|n| n.as_str())
                                .unwrap_or("")
                                .to_string();
                            state
                                .tool_blocks
                                .insert(idx, (id.clone(), name.clone(), String::new()));
                            if !name.is_empty() {
                                sink.on_event(StreamEvent::ToolUseStart { id, name }).await;
                            }
                        }
                    }
                    "contentBlockDelta" => {
                        let idx = v
                            .get("contentBlockIndex")
                            .and_then(|i| i.as_u64())
                            .unwrap_or(0) as usize;
                        if let Some(delta) = v.get("delta") {
                            if let Some(t) = delta.get("text").and_then(|t| t.as_str()) {
                                state
                                    .text_blocks
                                    .entry(idx)
                                    .or_default()
                                    .push_str(t);
                                if !t.is_empty() {
                                    sink.on_event(StreamEvent::TextDelta(t.to_string()))
                                        .await;
                                }
                            }
                            if let Some(tu) = delta.get("toolUse") {
                                if let Some(partial) =
                                    tu.get("input").and_then(|i| i.as_str())
                                {
                                    state
                                        .tool_blocks
                                        .entry(idx)
                                        .or_insert_with(|| {
                                            (String::new(), String::new(), String::new())
                                        })
                                        .2
                                        .push_str(partial);
                                }
                            }
                        }
                    }
                    "messageStop" => {
                        state.stop_reason = Some(match v
                            .get("stopReason")
                            .and_then(|s| s.as_str())
                        {
                            Some("tool_use") => StopReason::ToolUse,
                            Some("max_tokens") => StopReason::MaxTokens,
                            Some("end_turn") | Some("stop_sequence") => StopReason::EndTurn,
                            Some(other) => StopReason::Other(other.to_string()),
                            None => StopReason::EndTurn,
                        });
                    }
                    "metadata" => {
                        if let Some(u) = v.get("usage") {
                            state.usage.input_tokens =
                                u.get("inputTokens").and_then(|x| x.as_u64()).unwrap_or(0);
                            state.usage.output_tokens =
                                u.get("outputTokens").and_then(|x| x.as_u64()).unwrap_or(0);
                            state.usage.cache_read_tokens = u
                                .get("cacheReadInputTokens")
                                .and_then(|x| x.as_u64())
                                .unwrap_or(0);
                            state.usage.cache_write_tokens = u
                                .get("cacheWriteInputTokens")
                                .and_then(|x| x.as_u64())
                                .unwrap_or(0);
                        }
                    }
                    // messageStart / contentBlockStop carry no data
                    // the assembly needs beyond what deltas recorded.
                    _ => {}
                }
            }
        }
        if !buf.is_empty() {
            return Err(anyhow!(
                "Bedrock ConverseStream ended with {} unparsed trailing bytes",
                buf.len()
            ));
        }
        let usage = state.usage.clone();
        let cost_usd = self.price(req, &usage);
        Ok(ChatResponse {
            message: state.assemble(),
            usage,
            stop_reason: state.stop_reason.unwrap_or(StopReason::EndTurn),
            cost_usd,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_standard_vector() {
        // CRC-32/ISO-HDLC check value for "123456789".
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0);
    }

    #[test]
    fn event_frame_roundtrip_and_incremental_parse() {
        let payload = br#"{"delta":{"text":"hi"}}"#;
        let bytes = encode_event_frame("contentBlockDelta", payload);
        // Whole frame at once.
        let (frame, used) = parse_event_frame(&bytes).unwrap().unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(frame.header(":event-type"), Some("contentBlockDelta"));
        assert_eq!(frame.payload, payload.to_vec());
        // A partial frame asks for more bytes, at every prefix.
        for cut in 0..bytes.len() {
            assert!(
                parse_event_frame(&bytes[..cut]).unwrap().is_none(),
                "prefix of {cut} bytes must not parse"
            );
        }
        // Two frames back to back parse one at a time.
        let mut both = bytes.clone();
        both.extend_from_slice(&bytes);
        let (_, used) = parse_event_frame(&both).unwrap().unwrap();
        assert_eq!(used, bytes.len());
        let (frame2, used2) = parse_event_frame(&both[used..]).unwrap().unwrap();
        assert_eq!(used2, bytes.len());
        assert_eq!(frame2.payload, payload.to_vec());
    }

    #[test]
    fn event_frame_rejects_corruption() {
        let mut bytes = encode_event_frame("messageStop", br#"{"stopReason":"end_turn"}"#);
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        assert!(parse_event_frame(&bytes).is_err());
    }
}
