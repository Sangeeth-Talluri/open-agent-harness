//! Minimal stdio MCP server: exposes the harness's built-in tools so
//! other MCP clients can use them.
//!
//! Speaks the same JSON-RPC 2.0 / newline-delimited protocol as
//! [`crate::tools::mcp`] (protocol version `2024-11-05`). Served tools
//! are the built-in registry defs; `tools/call` executes through
//! [`ToolRegistry::execute`] with the [`DenyGate`] default, so the
//! human-only gate and the result budget apply to remote callers
//! exactly as they apply to the harness's own loop.
//!
//! Wired behind `oah mcp serve` (see `src/main.rs`).

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::tools::mcp::MCP_PROTOCOL_VERSION;
use crate::tools::{DenyGate, ToolContext, ToolRegistry};

/// Serve MCP over stdin/stdout until stdin closes. One JSON-RPC
/// message per line; notifications get no reply.
pub async fn serve_stdio() -> Result<()> {
    let registry = ToolRegistry::new(Arc::new(DenyGate));
    let ctx = ToolContext::default();
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut stdout = tokio::io::stdout();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break, // EOF: client went away.
            Ok(_) => {}
            Err(e) => return Err(e).context("reading MCP stdin"),
        }
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle_line(&line, &registry, &ctx).await {
            stdout
                .write_all(response.as_bytes())
                .await
                .context("writing MCP stdout")?;
            stdout.write_all(b"\n").await.context("writing MCP stdout")?;
            stdout.flush().await.context("writing MCP stdout")?;
        }
    }
    Ok(())
}

/// Handle one input line. Returns `Some(response line)` for requests,
/// `None` for notifications (and for unparseable input, which gets a
/// parse-error response when an id can be recovered — here: none, so
/// the line is dropped with a stderr note).
async fn handle_line(line: &str, registry: &ToolRegistry, ctx: &ToolContext) -> Option<String> {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[mcp serve] dropping unparseable line: {e}");
            return None;
        }
    };
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = req.get("id").cloned();
    // Notifications have no id and get no reply.
    if id.is_none() {
        return None;
    }
    let id = id.unwrap();
    let params = req.get("params").cloned().unwrap_or(json!({}));
    let response = match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "open-agent-harness",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            },
        }),
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": registry.defs() },
        }),
        "tools/call" => {
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or(json!({}));
            if name.is_empty() {
                return Some(error_response(&id, -32602, "tools/call needs a \"name\""));
            }
            let out = registry.execute(ctx, name, &arguments).await;
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{"type": "text", "text": out.content}],
                    "isError": out.is_error,
                },
            })
        }
        _ => return Some(error_response(&id, -32601, format!("method not found: {method}"))),
    };
    Some(response.to_string())
}

fn error_response(id: &Value, code: i64, message: impl Into<String>) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
    .to_string()
}
