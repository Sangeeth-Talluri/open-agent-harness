pub mod anthropic;
pub mod bedrock;
pub mod cohere;
pub mod fake;
pub mod gemini;
pub mod openai;

use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use serde_json::Value;

/// Read an HTTP error body into an anyhow error with status context.
pub async fn ensure_success(resp: reqwest::Response, what: &str) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    Err(anyhow!("{what} returned {status}: {body}"))
}

/// Consume a server-sent-events response, calling `on_data` with the
/// JSON payload of each `data:` line. Returns when the stream ends.
pub async fn read_sse<F: FnMut(&Value)>(
    resp: reqwest::Response,
    mut on_data: F,
) -> Result<()> {
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim().to_string();
            buf.drain(..=pos);
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if data == "[DONE]" {
                    return Ok(());
                }
                if data.is_empty() {
                    continue;
                }
                let value: Value = serde_json::from_str(data)
                    .map_err(|e| anyhow!("bad SSE JSON '{data}': {e}"))?;
                on_data(&value);
            }
        }
    }
    Ok(())
}

/// Map of tool_use id → tool name across a conversation, for providers
/// (Gemini, Cohere) whose tool-result format needs the function name.
pub fn tool_name_map(messages: &[crate::types::Message]) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for m in messages {
        for (id, name, _) in m.tool_uses() {
            map.insert(id, name);
        }
    }
    map
}
