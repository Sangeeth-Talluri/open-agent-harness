//! Tiny in-memory fake MCP server for the `tests/mcp.rs` integration
//! tests. Std-only, no filesystem, no network: it speaks JSON-RPC 2.0
//! newline-delimited over stdin/stdout.
//!
//! Tools:
//! - `echo` — returns `echo: <text>` for `{"text": ...}`.
//! - `reverse` — returns the reversed `text`.
//! - `picture` — returns an `image` content block (lets the client
//!   prove non-text blocks fail honestly).
//!
//! Modes (for failure-path tests):
//! - `--die` — exit immediately without answering anything.
//! - `--hang` — read requests and never answer (timeout test).
//! - `--garbage` — answer every request with a non-JSON line.

use std::io::{BufRead, Write};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--die") {
        std::process::exit(0);
    }
    let hang = args.iter().any(|a| a == "--hang");
    let garbage = args.iter().any(|a| a == "--garbage");

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        if hang {
            continue; // never answer: the client must time out.
        }
        if garbage {
            writeln!(stdout, "this is not json").unwrap();
            stdout.flush().unwrap();
            continue;
        }
        let req: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        // Notifications (no id) get no reply.
        let Some(id) = req.get("id").cloned() else {
            continue;
        };
        let params = req.get("params").cloned().unwrap_or(serde_json::json!({}));
        let resp = match method {
            "initialize" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "mcp-stub", "version": "0.1.0" },
                },
            }),
            "ping" => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            "tools/list" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": [
                    {
                        "name": "echo",
                        "description": "Echo the text back.",
                        "inputSchema": {
                            "type": "object",
                            "properties": { "text": { "type": "string" } },
                            "required": ["text"],
                        },
                    },
                    {
                        "name": "reverse",
                        "description": "Reverse the text.",
                        "inputSchema": {
                            "type": "object",
                            "properties": { "text": { "type": "string" } },
                            "required": ["text"],
                        },
                    },
                    {
                        "name": "picture",
                        "description": "Return an image block (not text).",
                        "inputSchema": { "type": "object", "properties": {} },
                    },
                ]},
            }),
            "tools/call" => {
                let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(serde_json::json!({}));
                let text = args.get("text").and_then(|t| t.as_str()).unwrap_or("");
                match name {
                    "echo" => serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("echo: {text}") }],
                            "isError": false,
                        },
                    }),
                    "reverse" => serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": text.chars().rev().collect::<String>() }],
                            "isError": false,
                        },
                    }),
                    "picture" => serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {
                            "content": [{ "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" }],
                            "isError": false,
                        },
                    }),
                    _ => serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": { "code": -32602, "message": format!("unknown tool '{name}'") },
                    }),
                }
            }
            _ => serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("method not found: {method}") },
            }),
        };
        writeln!(stdout, "{}", resp.to_string()).unwrap();
        stdout.flush().unwrap();
    }
}
