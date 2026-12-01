//! MCP (Model Context Protocol) over stdio — client side.
//!
//! Design doc: `docs/plans/unified-loop-orchestrator.md` §2 and §5.
//! The constraint is absolute: MCP tools are second-class in no way.
//! Discovered tools register through the same [`ToolRegistry`] as the
//! built-ins, so the same human-only gate, the same result budgets
//! (`cap_result` in `ToolRegistry::execute`), and the same trace spans
//! apply to them with no second path.
//!
//! Discovery fails closed: any protocol error, timeout, or malformed
//! `tools/list` response means zero tools are registered and the
//! caller gets an error naming the server.
//!
//! Protocol: JSON-RPC 2.0, newline-delimited, over the server child's
//! stdin/stdout. Protocol version `2024-11-05`. No new dependencies:
//! tokio process + serde_json only. No network, no real MCP servers
//! are downloaded or run by this code — the server command comes from
//! the user's own `oah.toml`.
//!
//! Server stderr is drained to our stderr (tagged per server) and
//! never leaks into tool results.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use crate::tools::{Tool, ToolContext, ToolOutput};
use crate::types::ToolDef;

/// MCP protocol version this client speaks.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Default per-request timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// How much of a tool call's arguments goes into the human-only gate
/// subject (characters of the JSON arguments, truncated).
pub const GATE_SUMMARY_CHARS: usize = 200;

// ---------------- errors ----------------

/// Every failure names the server it came from, so a broken server
/// can never be mistaken for a broken harness.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("MCP server '{server}': failed to spawn '{command}': {detail}")]
    Spawn {
        server: String,
        command: String,
        detail: String,
    },
    #[error("MCP server '{server}': I/O error during '{method}': {detail}")]
    Io {
        server: String,
        method: String,
        detail: String,
    },
    #[error("MCP server '{server}': '{method}' timed out after {timeout_secs}s")]
    Timeout {
        server: String,
        method: String,
        timeout_secs: u64,
    },
    #[error("MCP server '{server}': protocol error during '{method}': {message}")]
    Protocol {
        server: String,
        method: String,
        message: String,
    },
    #[error("MCP server '{server}': server error during '{method}': code {code}: {message}")]
    Server {
        server: String,
        method: String,
        code: i64,
        message: String,
    },
    #[error("MCP server '{server}': client is closed (the server process is gone)")]
    Closed { server: String },
}

impl McpError {
    fn protocol(server: &str, method: &str, message: impl Into<String>) -> Self {
        McpError::Protocol {
            server: server.to_string(),
            method: method.to_string(),
            message: message.into(),
        }
    }
    fn io(server: &str, method: &str, source: std::io::Error) -> Self {
        McpError::Io {
            server: server.to_string(),
            method: method.to_string(),
            detail: source.to_string(),
        }
    }
}

// ---------------- config ----------------

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

/// One MCP server from `oah.toml`:
///
/// ```toml
/// [[mcp.servers]]
/// name = "filesystem"
/// command = "npx"
/// args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
/// timeout_secs = 30
///
/// [mcp.servers.env]
/// FOO = "bar"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl McpServerConfig {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.max(1))
    }
}

// ---------------- JSON-RPC framing (pure, unit-tested) ----------------

/// Encode one JSON-RPC 2.0 request (no trailing newline).
pub fn encode_request(id: u64, method: &str, params: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string()
}

/// Encode one JSON-RPC 2.0 notification (no `id`, so no response is
/// expected).
pub fn encode_notification(method: &str, params: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
    .to_string()
}

/// Decode one response line, checking the `jsonrpc` tag, the request
/// id, and the error/result split. Any mismatch is a protocol error —
/// the caller fails closed.
pub fn decode_response(line: &str, server: &str, method: &str, expected_id: u64) -> Result<Value, McpError> {
    let v: Value = serde_json::from_str(line).map_err(|e| {
        McpError::protocol(server, method, format!("response is not valid JSON: {e} (line: {line}"))
    })?;
    let obj = v.as_object().ok_or_else(|| {
        McpError::protocol(server, method, "response is not a JSON object")
    })?;
    if obj.get("jsonrpc").and_then(|j| j.as_str()) != Some("2.0") {
        return Err(McpError::protocol(
            server,
            method,
            "response is missing \"jsonrpc\": \"2.0\"",
        ));
    }
    match obj.get("id").and_then(|i| i.as_u64()) {
        Some(id) if id == expected_id => {}
        Some(id) => {
            return Err(McpError::protocol(
                server,
                method,
                format!("response id {id} does not match request id {expected_id}"),
            ));
        }
        None => {
            return Err(McpError::protocol(
                server,
                method,
                "response has no numeric id",
            ));
        }
    }
    if let Some(err) = obj.get("error") {
        let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        let message = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error")
            .to_string();
        return Err(McpError::Server {
            server: server.to_string(),
            method: method.to_string(),
            code,
            message,
        });
    }
    match obj.get("result") {
        Some(r) => Ok(r.clone()),
        None => Err(McpError::protocol(
            server,
            method,
            "response has neither \"result\" nor \"error\"",
        )),
    }
}

/// Convert a `tools/call` result's content blocks into a `ToolOutput`.
/// Text blocks only, to start. Any other block type is an honest
/// error naming the unsupported type — never silently dropped, never
/// rendered as if it were text.
pub fn content_blocks_to_output(content: &Value, is_error: bool) -> ToolOutput {
    let blocks = match content.as_array() {
        Some(b) => b,
        None => {
            return ToolOutput::err(
                "MCP tools/call result has no \"content\" array",
            );
        }
    };
    let mut texts = Vec::new();
    for block in blocks {
        let btype = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match btype {
            "text" => match block.get("text").and_then(|t| t.as_str()) {
                Some(t) => texts.push(t.to_string()),
                None => {
                    return ToolOutput::err(
                        "MCP text content block has no \"text\" string",
                    );
                }
            },
            other => {
                return ToolOutput::err(format!(
                    "unsupported MCP content block type '{other}': this harness renders text blocks only"
                ));
            }
        }
    }
    if texts.is_empty() {
        return ToolOutput {
            content: "(no content)".to_string(),
            is_error,
        };
    }
    ToolOutput {
        content: texts.join("\n"),
        is_error,
    }
}

// ---------------- client ----------------

struct Conn {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
    next_id: u64,
    stderr_task: tokio::task::JoinHandle<()>,
}

struct State {
    /// `None` once the connection is closed or failed. A failed
    /// request kills the child and clears this, so a desynchronised
    /// stream can never serve a later call (fail closed).
    conn: Mutex<Option<Conn>>,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.conn.try_lock() {
            if let Some(mut conn) = guard.take() {
                conn.stderr_task.abort();
                // kill_on_drop was set on spawn, so dropping the child
                // also kills the process; start_kill is the prompt path.
                let _ = conn.child.start_kill();
            }
        }
    }
}

/// A stdio MCP client: one server child process, JSON-RPC 2.0 over its
/// stdin/stdout. Cheap to clone — clones share the one connection.
#[derive(Clone)]
pub struct McpClient {
    config: McpServerConfig,
    state: Arc<State>,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("server", &self.config.name)
            .field("command", &self.config.command)
            .field("connected", &self.is_connected())
            .finish()
    }
}

impl McpClient {
    /// Build an unconnected client (no process spawned yet).
    pub fn new(config: McpServerConfig) -> Self {
        McpClient {
            config,
            state: Arc::new(State {
                conn: Mutex::new(None),
            }),
        }
    }

    /// Spawn the server and run `initialize` +
    /// `notifications/initialized`. On any failure the child is killed
    /// and no tools are registered.
    pub async fn spawn(config: McpServerConfig) -> Result<Self, McpError> {
        let client = McpClient::new(config);
        client.connect().await?;
        Ok(client)
    }

    pub fn server_name(&self) -> &str {
        &self.config.name
    }

    pub fn config(&self) -> &McpServerConfig {
        &self.config
    }

    pub fn is_connected(&self) -> bool {
        self.state
            .conn
            .try_lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    /// Spawn the server child and run the initialize handshake.
    pub async fn connect(&self) -> Result<(), McpError> {
        let server = self.config.name.clone();
        let mut cmd = tokio::process::Command::new(&self.config.command);
        cmd.args(&self.config.args)
            .envs(&self.config.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| McpError::Spawn {
            server: server.clone(),
            command: self.config.command.clone(),
            detail: e.to_string(),
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            McpError::protocol(&server, "initialize", "spawned server has no stdin")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            McpError::protocol(&server, "initialize", "spawned server has no stdout")
        })?;
        let stderr = child.stderr.take();
        // Drain stderr to our stderr, tagged — never into tool results.
        let stderr_server = server.clone();
        let stderr_task = tokio::spawn(async move {
            let Some(stderr) = stderr else { return };
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        eprintln!("[mcp:{stderr_server} stderr] {}", line.trim_end());
                    }
                }
            }
        });
        {
            let mut guard = self.state.conn.lock().await;
            *guard = Some(Conn {
                child,
                stdin,
                stdout: BufReader::new(stdout),
                next_id: 1,
                stderr_task,
            });
        }
        // Handshake: initialize, then the initialized notification.
        // Either failing kills the child (fail closed) via request().
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "open-agent-harness",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            )
            .await;
        let result = match result {
            Ok(r) => r,
            Err(e) => {
                self.kill_locked().await;
                return Err(e);
            }
        };
        if result.get("protocolVersion").and_then(|v| v.as_str()).is_none() {
            self.kill_locked().await;
            return Err(McpError::protocol(
                &server,
                "initialize",
                "initialize result has no \"protocolVersion\"",
            ));
        }
        if let Err(e) = self
            .notify(
                "notifications/initialized",
                json!({}),
            )
            .await
        {
            self.kill_locked().await;
            return Err(e);
        }
        Ok(())
    }

    /// Send a notification (no response expected).
    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let server = self.config.name.clone();
        let mut guard = self.state.conn.lock().await;
        let conn = guard.as_mut().ok_or_else(|| McpError::Closed {
            server: server.clone(),
        })?;
        let line = encode_notification(method, params);
        conn.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| McpError::io(&server, method, e))?;
        conn.stdin
            .write_all(b"\n")
            .await
            .map_err(|e| McpError::io(&server, method, e))?;
        conn.stdin
            .flush()
            .await
            .map_err(|e| McpError::io(&server, method, e))?;
        Ok(())
    }

    /// One request/response round trip. On timeout, EOF, I/O error or
    /// protocol error the child is killed and the connection cleared,
    /// so no later call can read a stale or mismatched reply.
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let server = self.config.name.clone();
        let mut guard = self.state.conn.lock().await;
        let conn = guard.as_mut().ok_or_else(|| McpError::Closed {
            server: server.clone(),
        })?;
        let id = conn.next_id;
        conn.next_id += 1;
        let line = encode_request(id, method, params);
        let write = async {
            conn.stdin.write_all(line.as_bytes()).await?;
            conn.stdin.write_all(b"\n").await?;
            conn.stdin.flush().await
        };
        match tokio::time::timeout(self.config.timeout(), write).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                self.kill_guard(&mut guard);
                return Err(McpError::io(&server, method, e));
            }
            Err(_) => {
                self.kill_guard(&mut guard);
                return Err(McpError::Timeout {
                    server,
                    method: method.to_string(),
                    timeout_secs: self.config.timeout_secs,
                });
            }
        }
        let mut buf = String::new();
        let read = conn.stdout.read_line(&mut buf);
        match tokio::time::timeout(self.config.timeout(), read).await {
            Ok(Ok(0)) => {
                // EOF: the server exited or closed stdout.
                self.kill_guard(&mut guard);
                Err(McpError::protocol(
                    &server,
                    method,
                    "server closed stdout (EOF) before responding — it may have exited",
                ))
            }
            Ok(Ok(_)) => match decode_response(&buf, &server, method, id) {
                Ok(v) => Ok(v),
                Err(e) => {
                    self.kill_guard(&mut guard);
                    Err(e)
                }
            },
            Ok(Err(e)) => {
                self.kill_guard(&mut guard);
                Err(McpError::io(&server, method, e))
            }
            Err(_) => {
                self.kill_guard(&mut guard);
                Err(McpError::Timeout {
                    server,
                    method: method.to_string(),
                    timeout_secs: self.config.timeout_secs,
                })
            }
        }
    }

    /// Kill the child (if any) and clear the connection. Caller must
    /// hold the connection lock.
    fn kill_guard(&self, guard: &mut tokio::sync::MutexGuard<'_, Option<Conn>>) {
        if let Some(mut conn) = guard.take() {
            conn.stderr_task.abort();
            let _ = conn.child.start_kill();
        }
    }

    async fn kill_locked(&self) {
        let mut guard = self.state.conn.lock().await;
        self.kill_guard(&mut guard);
    }

    /// `ping` — the server must answer `{}`.
    pub async fn ping(&self) -> Result<(), McpError> {
        self.request("ping", json!({})).await.map(|_| ())
    }

    /// Discover the server's tools. Fail closed: any error means the
    /// caller registers zero tools for this server.
    pub async fn discover(&self) -> Result<Vec<McpTool>, McpError> {
        let server = self.config.name.clone();
        let result = self.request("tools/list", json!({})).await?;
        let tools = result.get("tools").and_then(|t| t.as_array()).ok_or_else(|| {
            McpError::protocol(&server, "tools/list", "result has no \"tools\" array")
        })?;
        let mut out = Vec::new();
        for (i, entry) in tools.iter().enumerate() {
            let name = entry
                .get("name")
                .and_then(|n| n.as_str())
                .ok_or_else(|| {
                    McpError::protocol(
                        &server,
                        "tools/list",
                        format!("tools[{i}] has no string \"name\""),
                    )
                })?
                .to_string();
            if name.is_empty() {
                return Err(McpError::protocol(
                    &server,
                    "tools/list",
                    format!("tools[{i}] has an empty \"name\""),
                ));
            }
            let description = entry
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .to_string();
            let input_schema = match entry.get("inputSchema") {
                Some(s) if s.is_object() => s.clone(),
                Some(_) => {
                    return Err(McpError::protocol(
                        &server,
                        "tools/list",
                        format!("tool '{name}' has a non-object \"inputSchema\""),
                    ));
                }
                None => json!({"type": "object"}),
            };
            out.push(McpTool::new(
                self.clone(),
                server.clone(),
                ToolDef {
                    name,
                    description,
                    input_schema,
                },
            ));
        }
        Ok(out)
    }

    /// Call one remote tool and convert its content blocks.
    pub async fn call_tool(&self, name: &str, arguments: &Value) -> ToolOutput {
        let server = self.config.name.clone();
        let result = self
            .request(
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            )
            .await;
        match result {
            Ok(v) => {
                let is_error = v
                    .get("isError")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                match v.get("content") {
                    Some(content) => content_blocks_to_output(content, is_error),
                    None => ToolOutput::err(format!(
                        "MCP server '{server}': tools/call for '{name}' returned no \"content\""
                    )),
                }
            }
            Err(e) => ToolOutput::err(format!("MCP server '{server}': tools/call '{name}' failed: {e}")),
        }
    }

    /// Clean shutdown: close stdin, wait briefly for exit, then kill.
    /// Safe to call more than once.
    pub async fn shutdown(&self) {
        let mut guard = self.state.conn.lock().await;
        if let Some(mut conn) = guard.take() {
            conn.stderr_task.abort();
            let _ = conn.stdin.shutdown().await;
            match tokio::time::timeout(Duration::from_secs(5), conn.child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    let _ = conn.child.kill().await;
                    let _ = conn.child.wait().await;
                }
            }
        }
    }
}

// ---------------- McpTool: a remote tool as a harness Tool ----------------

/// One discovered remote tool. It implements the same [`Tool`] trait
/// as the built-ins, so `ToolRegistry::execute` applies the same
/// human-only gate and the same result budget to it.
pub struct McpTool {
    client: McpClient,
    server: String,
    def: ToolDef,
}

impl McpTool {
    pub fn new(client: McpClient, server: String, def: ToolDef) -> Self {
        McpTool { client, server, def }
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn client(&self) -> &McpClient {
        &self.client
    }
}

#[async_trait]
impl Tool for McpTool {
    fn def(&self) -> ToolDef {
        self.def.clone()
    }

    /// The gate sees `mcp:<server>:<tool>:<arguments-summary>`, so a
    /// human-only pattern matches on the remote tool name and on what
    /// it was asked to do — e.g. `mcp:fs:exec:{"command": "rm -rf …"}`
    /// matches `rm -rf` exactly like the built-in bash tool would.
    fn gate_subject(&self, input: &Value) -> String {
        let raw = input.to_string();
        let summary: String = raw.chars().take(GATE_SUMMARY_CHARS).collect();
        format!("mcp:{}:{}:{}", self.server, self.def.name, summary)
    }

    async fn run(&self, _ctx: &ToolContext, input: &Value) -> ToolOutput {
        self.client.call_tool(&self.def.name, input).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> McpServerConfig {
        McpServerConfig {
            name: "test".to_string(),
            command: "true".to_string(),
            args: vec![],
            env: HashMap::new(),
            timeout_secs: 30,
        }
    }

    #[test]
    fn framing_roundtrip() {
        let line = encode_request(7, "tools/list", json!({}));
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["id"], 7);
        assert_eq!(v["method"], "tools/list");
        let out = decode_response(
            r#"{"jsonrpc":"2.0","id":7,"result":{"tools":[]}}"#,
            "s",
            "tools/list",
            7,
        )
        .unwrap();
        assert_eq!(out["tools"], json!([]));
    }

    #[test]
    fn notification_has_no_id() {
        let line = encode_notification("notifications/initialized", json!({}));
        let v: Value = serde_json::from_str(&line).unwrap();
        assert!(v.get("id").is_none());
        assert_eq!(v["method"], "notifications/initialized");
    }

    #[test]
    fn decode_rejects_id_mismatch() {
        let err = decode_response(
            r#"{"jsonrpc":"2.0","id":99,"result":{}}"#,
            "s",
            "ping",
            7,
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not match request id"));
    }

    #[test]
    fn decode_rejects_malformed_and_error_responses() {
        let err = decode_response("not json", "s", "ping", 1).unwrap_err();
        assert!(err.to_string().contains("not valid JSON"));
        let err = decode_response(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"no such method"}}"#,
            "s",
            "ping",
            1,
        )
        .unwrap_err();
        assert!(err.to_string().contains("no such method"));
        let err = decode_response(
            r#"{"jsonrpc":"1.0","id":1,"result":{}}"#,
            "s",
            "ping",
            1,
        )
        .unwrap_err();
        assert!(err.to_string().contains("jsonrpc"));
    }

    #[test]
    fn content_blocks_text_only() {
        let out = content_blocks_to_output(
            &json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]),
            false,
        );
        assert_eq!(out.content, "a\nb");
        assert!(!out.is_error);
        let err = content_blocks_to_output(
            &json!([{"type": "image", "data": "xx", "mimeType": "image/png"}]),
            false,
        );
        assert!(err.is_error);
        assert!(err.content.contains("unsupported MCP content block type 'image'"));
        let err = content_blocks_to_output(&json!({"not": "an array"}), false);
        assert!(err.is_error);
    }

    #[test]
    fn gate_subject_names_server_tool_and_args() {
        let client = McpClient::new(test_config());
        let tool = McpTool::new(
            client,
            "fs".to_string(),
            ToolDef {
                name: "exec".to_string(),
                description: String::new(),
                input_schema: json!({"type": "object"}),
            },
        );
        let subject = tool.gate_subject(&json!({"command": "rm -rf /tmp/x"}));
        assert!(subject.starts_with("mcp:fs:exec:"));
        assert!(subject.contains("rm -rf"));
    }

    #[test]
    fn default_timeout_is_30s() {
        assert_eq!(DEFAULT_TIMEOUT_SECS, 30);
        let cfg = test_config();
        assert_eq!(cfg.timeout().as_secs(), 30);
    }

    #[tokio::test]
    async fn spawn_failure_names_server_and_command() {
        let cfg = McpServerConfig {
            name: "nope".to_string(),
            command: "/definitely/not/a/real/binary".to_string(),
            args: vec![],
            env: HashMap::new(),
            timeout_secs: 5,
        };
        let err = McpClient::spawn(cfg).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("nope"), "{msg}");
        assert!(msg.contains("/definitely/not/a/real/binary"), "{msg}");
    }

    #[tokio::test]
    async fn server_that_exits_immediately_fails_closed() {
        // `true` exits 0 at once: initialize gets EOF, never tools.
        let cfg = McpServerConfig {
            name: "quitter".to_string(),
            command: "true".to_string(),
            args: vec![],
            env: HashMap::new(),
            timeout_secs: 5,
        };
        let err = McpClient::spawn(cfg).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("quitter"), "{msg}");
    }

    #[tokio::test]
    async fn silent_server_times_out() {
        // `sleep` never answers: initialize must time out, not hang.
        let cfg = McpServerConfig {
            name: "silent".to_string(),
            command: "sleep".to_string(),
            args: vec!["30".to_string()],
            env: HashMap::new(),
            timeout_secs: 1,
        };
        let err = McpClient::spawn(cfg).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{}", err);
    }
}
