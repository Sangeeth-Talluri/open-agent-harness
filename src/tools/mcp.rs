//! MCP (Model Context Protocol) client — stdio and HTTP transports.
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
//! A tool definition is untrusted instruction text: the description
//! and input schema go straight into the model's context. Invisible
//! Unicode (zero-width characters, bidirectional controls, tag
//! characters, variation selectors) is stripped from both at
//! discovery, before registration, and the stripped count is kept on
//! the tool so the caller can record it. A tool *name* carrying
//! invisible characters fails discovery instead: the name is the
//! identity the server is called by, so silently renaming it would
//! either break the call or let two tools collide under one visible
//! name.
//!
//! Protocol: JSON-RPC 2.0, protocol version `2024-11-05`. Two
//! transports, one client API:
//!
//! - **stdio**: newline-delimited JSON-RPC over a server child's
//!   stdin/stdout (the original transport). Server stderr is drained
//!   to our stderr (tagged per server) and never leaks into tool
//!   results. No real MCP servers are downloaded or run by this
//!   code — the server command comes from the user's own `oah.toml`.
//! - **streamable HTTP**: JSON-RPC over HTTP POST to a configured
//!   `url`; responses may be a single JSON body or an SSE stream of
//!   messages (the client picks the one whose `id` matches). The
//!   `Mcp-Session-Id` header is captured at initialize and echoed
//!   on later requests. Auth is a static bearer token read from an
//!   environment variable named in config (`bearer_env`) — never a
//!   token value in the config file, and never logged. There is no
//!   OAuth flow for MCP yet (a stated limit).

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

/// Expand `${VAR}` references in an env value from this process's
/// environment. Unknown variables expand to the empty string (the
/// conventional shell behaviour). A `$` not followed by `{`, and an
/// unterminated `${`, pass through literally. This is what lets
/// `oah discover --import` write secret values as references:
/// the literal never lands in `oah.toml`, and the server still
/// receives the real value at spawn.
pub fn expand_env_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                let name = &after[..end];
                if name.is_empty() {
                    out.push_str("${}");
                } else {
                    out.push_str(&std::env::var(name).unwrap_or_default());
                }
                rest = &after[end + 1..];
            }
            None => {
                // Unterminated: keep the rest literal.
                out.push_str("${");
                rest = after;
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// One MCP server from `oah.toml`. Exactly one transport must be
/// configured — `command` (stdio) or `url` (streamable HTTP):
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
///
/// [[mcp.servers]]
/// name = "remote-tools"
/// url = "https://mcp.example.com/mcp"
/// bearer_env = "EXAMPLE_MCP_TOKEN"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    /// stdio transport: the server command. Mutually exclusive
    /// with `url`.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// HTTP transport: the streamable-HTTP endpoint. Mutually
    /// exclusive with `command`.
    #[serde(default)]
    pub url: Option<String>,
    /// HTTP transport: name of the environment variable holding
    /// the bearer token. The value is read at connect time and
    /// never stored in config, printed, or logged.
    #[serde(default)]
    pub bearer_env: Option<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl McpServerConfig {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.max(1))
    }

    /// True when this server uses the HTTP transport.
    pub fn is_http(&self) -> bool {
        self.url.is_some()
    }

    /// Fail closed on a misconfigured transport: exactly one of
    /// `command` / `url` must be set. Neither means there is no
    /// way to reach the server; both is ambiguous.
    pub fn validate_transport(&self) -> Result<(), McpError> {
        match (&self.command, &self.url) {
            (Some(_), Some(_)) => Err(McpError::protocol(
                &self.name,
                "connect",
                "config sets both 'command' (stdio) and 'url' (HTTP); set exactly one",
            )),
            (None, None) => Err(McpError::protocol(
                &self.name,
                "connect",
                "config sets neither 'command' (stdio) nor 'url' (HTTP); set exactly one",
            )),
            _ => Ok(()),
        }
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

/// Connection state for the HTTP transport. There is no child
/// process: requests are independent POSTs, linked by the session
/// id the server issued at initialize (when it issues one).
struct HttpState {
    client: reqwest::Client,
    /// Bearer token resolved from the environment at connect time.
    /// Never logged, never in a Debug impl.
    bearer: Mutex<Option<String>>,
    session_id: Mutex<Option<String>>,
    next_id: Mutex<u64>,
    /// Set by the initialize handshake; cleared by `shutdown`.
    ready: Mutex<bool>,
}

/// The transport behind an [`McpClient`]. Both speak the same
/// JSON-RPC and share `discover` / `call_tool` / `ping`.
enum Transport {
    Stdio(Arc<State>),
    Http(Arc<HttpState>),
}

/// An MCP client: one server, over stdio (a child process) or
/// streamable HTTP. Cheap to clone — clones share the one
/// connection.
#[derive(Clone)]
pub struct McpClient {
    config: McpServerConfig,
    transport: Arc<Transport>,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("server", &self.config.name)
            .field(
                "transport",
                &if self.config.is_http() { "http" } else { "stdio" },
            )
            .field("connected", &self.is_connected())
            .finish()
    }
}

impl McpClient {
    /// Build an unconnected client (no process spawned, no HTTP
    /// request made yet).
    pub fn new(config: McpServerConfig) -> Self {
        let transport = if config.is_http() {
            Transport::Http(Arc::new(HttpState {
                client: crate::http::client(),
                bearer: Mutex::new(None),
                session_id: Mutex::new(None),
                next_id: Mutex::new(1),
                ready: Mutex::new(false),
            }))
        } else {
            Transport::Stdio(Arc::new(State {
                conn: Mutex::new(None),
            }))
        };
        McpClient {
            config,
            transport: Arc::new(transport),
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
        match &*self.transport {
            Transport::Stdio(state) => state
                .conn
                .try_lock()
                .map(|g| g.is_some())
                .unwrap_or(false),
            Transport::Http(state) => state
                .ready
                .try_lock()
                .map(|g| *g)
                .unwrap_or(false),
        }
    }

    /// Connect on the configured transport and run the
    /// `initialize` + `notifications/initialized` handshake. A
    /// config naming both transports or neither fails closed here.
    pub async fn connect(&self) -> Result<(), McpError> {
        self.config.validate_transport()?;
        match &*self.transport {
            Transport::Stdio(state) => self.connect_stdio(state).await,
            Transport::Http(state) => self.connect_http(state).await,
        }
    }

    /// Spawn the server child and run the initialize handshake.
    async fn connect_stdio(&self, state: &State) -> Result<(), McpError> {
        let server = self.config.name.clone();
        let command = self.config.command.clone().unwrap_or_default();
        let mut cmd = tokio::process::Command::new(&command);
        // Env values may reference other variables as `${VAR}` —
        // the shape `oah discover --import` writes for values that
        // must not be copied literally (secrets stay in the
        // environment, never in oah.toml). Expand at spawn time
        // from this process's environment; an unknown variable
        // expands to empty, the conventional shell behaviour.
        let expanded_env: std::collections::HashMap<String, String> = self
            .config
            .env
            .iter()
            .map(|(k, v)| (k.clone(), expand_env_value(v)))
            .collect();
        cmd.args(&self.config.args)
            .envs(&expanded_env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| McpError::Spawn {
            server: server.clone(),
            command: command.clone(),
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
            let mut guard = state.conn.lock().await;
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
                kill_locked(state).await;
                return Err(e);
            }
        };
        if result.get("protocolVersion").and_then(|v| v.as_str()).is_none() {
            kill_locked(state).await;
            return Err(McpError::protocol(
                &server,
                "initialize",
                "initialize result has no \"protocolVersion\"",
            ));
        }
        if let Err(e) = self
            .notify("notifications/initialized", json!({}))
            .await
        {
            kill_locked(state).await;
            return Err(e);
        }
        Ok(())
    }

    /// Send a notification (no response expected).
    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        match &*self.transport {
            Transport::Stdio(state) => self.notify_stdio(state, method, params).await,
            Transport::Http(state) => self.notify_http(state, method, params).await,
        }
    }

    async fn notify_stdio(
        &self,
        state: &State,
        method: &str,
        params: Value,
    ) -> Result<(), McpError> {
        let server = self.config.name.clone();
        let mut guard = state.conn.lock().await;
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

    /// One request/response round trip on the configured transport.
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        match &*self.transport {
            Transport::Stdio(state) => self.request_stdio(state, method, params).await,
            Transport::Http(state) => {
                // After `shutdown` (or before `connect`) an HTTP
                // client is closed: fail as Closed instead of
                // silently reviving the session.
                if !*state.ready.lock().await {
                    return Err(McpError::Closed {
                        server: self.config.name.clone(),
                    });
                }
                self.request_http(state, method, params).await
            }
        }
    }

    /// Stdio round trip. On timeout, EOF, I/O error or protocol
    /// error the child is killed and the connection cleared, so no
    /// later call can read a stale or mismatched reply.
    async fn request_stdio(
        &self,
        state: &State,
        method: &str,
        params: Value,
    ) -> Result<Value, McpError> {
        let server = self.config.name.clone();
        let mut guard = state.conn.lock().await;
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
                kill_guard(&mut guard);
                return Err(McpError::io(&server, method, e));
            }
            Err(_) => {
                kill_guard(&mut guard);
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
                kill_guard(&mut guard);
                Err(McpError::protocol(
                    &server,
                    method,
                    "server closed stdout (EOF) before responding — it may have exited",
                ))
            }
            Ok(Ok(_)) => match decode_response(&buf, &server, method, id) {
                Ok(v) => Ok(v),
                Err(e) => {
                    kill_guard(&mut guard);
                    Err(e)
                }
            },
            Ok(Err(e)) => {
                kill_guard(&mut guard);
                Err(McpError::io(&server, method, e))
            }
            Err(_) => {
                kill_guard(&mut guard);
                Err(McpError::Timeout {
                    server,
                    method: method.to_string(),
                    timeout_secs: self.config.timeout_secs,
                })
            }
        }
    }

    /// The HTTP transport's initialize handshake: resolve the
    /// bearer token from the environment (naming the variable,
    /// never the value, on failure), POST `initialize`, capture
    /// any `Mcp-Session-Id`, then send `notifications/initialized`.
    async fn connect_http(&self, state: &HttpState) -> Result<(), McpError> {
        let server = self.config.name.clone();
        if let Some(var) = &self.config.bearer_env {
            let token = std::env::var(var).map_err(|_| {
                McpError::protocol(
                    &server,
                    "initialize",
                    format!(
                        "bearer_env names environment variable '{var}', which is not set (the token value is never read from config)"
                    ),
                )
            })?;
            if token.trim().is_empty() {
                return Err(McpError::protocol(
                    &server,
                    "initialize",
                    format!("bearer_env environment variable '{var}' is set but empty"),
                ));
            }
            *state.bearer.lock().await = Some(token);
        }
        let result = self
            .request_http(
                state,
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
            .await?;
        if result.get("protocolVersion").and_then(|v| v.as_str()).is_none() {
            return Err(McpError::protocol(
                &server,
                "initialize",
                "initialize result has no \"protocolVersion\"",
            ));
        }
        self.notify_http(state, "notifications/initialized", json!({}))
            .await?;
        *state.ready.lock().await = true;
        Ok(())
    }

    /// One HTTP round trip: POST the JSON-RPC request, honouring
    /// the per-request timeout. The response is either a single
    /// JSON body or an SSE stream of messages — for SSE, the
    /// message whose `id` matches is the response; notifications
    /// interleaved in the stream are skipped. Any
    /// `Mcp-Session-Id` header is captured for later requests.
    async fn request_http(
        &self,
        state: &HttpState,
        method: &str,
        params: Value,
    ) -> Result<Value, McpError> {
        let server = self.config.name.clone();
        let url = self.config.url.clone().unwrap_or_default();
        let id = {
            let mut next = state.next_id.lock().await;
            let id = *next;
            *next += 1;
            id
        };
        let body = encode_request(id, method, params);
        let timeout = self.config.timeout();
        let send = async {
            let resp = self
                .http_post(state, &url, body)
                .await
                .map_err(|e| McpError::Io {
                    server: server.clone(),
                    method: method.to_string(),
                    detail: e.to_string(),
                })?;
            let status = resp.status();
            self.capture_session(state, &resp).await;
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let text = resp.text().await.map_err(|e| McpError::Io {
                server: server.clone(),
                method: method.to_string(),
                detail: e.to_string(),
            })?;
            if !status.is_success() {
                let snippet: String = text.chars().take(300).collect();
                return Err(McpError::protocol(
                    &server,
                    method,
                    format!("HTTP {status}: {snippet}"),
                ));
            }
            if content_type.contains("text/event-stream") {
                pick_sse_response(&text, &server, method, id)
            } else {
                decode_response(text.trim(), &server, method, id)
            }
        };
        match tokio::time::timeout(timeout, send).await {
            Ok(r) => r,
            Err(_) => Err(McpError::Timeout {
                server,
                method: method.to_string(),
                timeout_secs: self.config.timeout_secs,
            }),
        }
    }

    /// POST a notification: streamable HTTP answers `202 Accepted`
    /// with an empty body. Any 2xx is accepted; anything else is a
    /// protocol error naming the status.
    async fn notify_http(
        &self,
        state: &HttpState,
        method: &str,
        params: Value,
    ) -> Result<(), McpError> {
        let server = self.config.name.clone();
        let url = self.config.url.clone().unwrap_or_default();
        let body = encode_notification(method, params);
        let timeout = self.config.timeout();
        let send = async {
            let resp = self
                .http_post(state, &url, body)
                .await
                .map_err(|e| McpError::Io {
                    server: server.clone(),
                    method: method.to_string(),
                    detail: e.to_string(),
                })?;
            let status = resp.status();
            self.capture_session(state, &resp).await;
            if status.is_success() {
                Ok(())
            } else {
                Err(McpError::protocol(
                    &server,
                    method,
                    format!("notification answered HTTP {status}"),
                ))
            }
        };
        match tokio::time::timeout(timeout, send).await {
            Ok(r) => r,
            Err(_) => Err(McpError::Timeout {
                server,
                method: method.to_string(),
                timeout_secs: self.config.timeout_secs,
            }),
        }
    }

    /// Build one POST with the shared headers: JSON content type,
    /// both response shapes accepted, the bearer token when
    /// configured, the session id once issued, and the negotiated
    /// protocol version. The token is attached here and nowhere
    /// else — it never appears in errors or logs.
    async fn http_post(
        &self,
        state: &HttpState,
        url: &str,
        body: String,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let mut builder = state
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .header("mcp-protocol-version", MCP_PROTOCOL_VERSION);
        if let Some(token) = state.bearer.lock().await.as_ref() {
            builder = builder.bearer_auth(token);
        }
        if let Some(sid) = state.session_id.lock().await.as_ref() {
            builder = builder.header("mcp-session-id", sid.clone());
        }
        builder.body(body).send().await
    }

    async fn capture_session(&self, state: &HttpState, resp: &reqwest::Response) {
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            if !sid.is_empty() {
                *state.session_id.lock().await = Some(sid.to_string());
            }
        }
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
        tools_from_list(self.clone(), &server, &result)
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
        match &*self.transport {
            Transport::Stdio(state) => {
                let mut guard = state.conn.lock().await;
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
            Transport::Http(state) => {
                // No process to stop and no session to keep: mark
                // the client closed so later calls fail as Closed
                // instead of silently reviving it. (A best-effort
                // HTTP DELETE session termination is not sent —
                // servers expire idle sessions on their own.)
                *state.ready.lock().await = false;
            }
        }
    }
}

/// Kill the stdio child (if any) and clear the connection. Caller
/// must hold the connection lock.
fn kill_guard(guard: &mut tokio::sync::MutexGuard<'_, Option<Conn>>) {
    if let Some(mut conn) = guard.take() {
        conn.stderr_task.abort();
        let _ = conn.child.start_kill();
    }
}

async fn kill_locked(state: &State) {
    let mut guard = state.conn.lock().await;
    kill_guard(&mut guard);
}

/// Pick the response to request `expected_id` out of an SSE body:
/// each `data:` line is one JSON message; notifications (no `id`)
/// and responses to other requests are skipped. No match is a
/// protocol error — never a guess at which message was meant.
fn pick_sse_response(
    body: &str,
    server: &str,
    method: &str,
    expected_id: u64,
) -> Result<Value, McpError> {
    for line in body.lines() {
        let Some(data) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if v.get("id").and_then(|i| i.as_u64()) == Some(expected_id) {
            return decode_response(data, server, method, expected_id);
        }
    }
    Err(McpError::protocol(
        server,
        method,
        format!("SSE response stream has no message with id {expected_id}"),
    ))
}

// ---------------- definition sanitization ----------------

/// Characters that render as nothing (or reorder what renders) yet
/// still reach the model as instruction text: soft hyphen, Arabic
/// letter mark, Mongolian vowel separator, zero-width space /
/// non-joiner / joiner and left-to-right / right-to-left marks,
/// bidirectional embeddings, overrides and isolates, word joiner and
/// the invisible operators, byte-order mark, variation selectors,
/// and the tag characters that can spell out a whole hidden message
/// one invisible code point at a time. Visible text in any script is
/// untouched; the honest cost is that a description relying on a
/// joiner (some scripts, emoji sequences) renders plainer after
/// stripping — a plainer description beats a hidden instruction.
fn is_invisible_unicode(c: char) -> bool {
    matches!(c,
        '\u{00ad}'
        | '\u{061c}'
        | '\u{180e}'
        | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{2069}'
        | '\u{feff}'
        | '\u{fe00}'..='\u{fe0f}'
        | '\u{e0001}'
        | '\u{e0020}'..='\u{e007f}'
        | '\u{e0100}'..='\u{e01ef}'
    )
}

/// Remove every invisible character from `s`; returns the cleaned
/// string and how many characters were removed.
fn strip_invisible_unicode(s: &str) -> (String, usize) {
    let mut out = String::with_capacity(s.len());
    let mut stripped = 0;
    for c in s.chars() {
        if is_invisible_unicode(c) {
            stripped += 1;
        } else {
            out.push(c);
        }
    }
    (out, stripped)
}

/// Strip invisible characters from every string in a JSON value —
/// object keys and values, array items, nested either way — and
/// return the total removed. If stripping makes two object keys
/// collide, the first key in document order wins and the later one
/// is dropped: keeping both is impossible, and which one the model
/// sees must not depend on map iteration order. Recursion depth is
/// bounded by the JSON parser's own nesting limit.
fn strip_invisible_in_value(value: &mut Value) -> usize {
    match value {
        Value::String(s) => {
            let (cleaned, stripped) = strip_invisible_unicode(s);
            *s = cleaned;
            stripped
        }
        Value::Array(items) => items.iter_mut().map(strip_invisible_in_value).sum(),
        Value::Object(map) => {
            let old = std::mem::take(map);
            let mut stripped = 0;
            for (key, mut val) in old {
                let (clean_key, key_stripped) = strip_invisible_unicode(&key);
                stripped += key_stripped;
                stripped += strip_invisible_in_value(&mut val);
                map.entry(clean_key).or_insert(val);
            }
            stripped
        }
        _ => 0,
    }
}

/// Turn one `tools/list` result into tools, sanitizing each
/// definition on the way (see the module docs). Split out of
/// [`McpClient::discover`] so the boundary is testable without a
/// live server.
fn tools_from_list(
    client: McpClient,
    server: &str,
    result: &Value,
) -> Result<Vec<McpTool>, McpError> {
    let tools = result.get("tools").and_then(|t| t.as_array()).ok_or_else(|| {
        McpError::protocol(server, "tools/list", "result has no \"tools\" array")
    })?;
    let mut out = Vec::new();
    for (i, entry) in tools.iter().enumerate() {
        let name = entry
            .get("name")
            .and_then(|n| n.as_str())
            .ok_or_else(|| {
                McpError::protocol(
                    server,
                    "tools/list",
                    format!("tools[{i}] has no string \"name\""),
                )
            })?
            .to_string();
        if name.is_empty() {
            return Err(McpError::protocol(
                server,
                "tools/list",
                format!("tools[{i}] has an empty \"name\""),
            ));
        }
        let invisible_in_name = name.chars().filter(|c| is_invisible_unicode(*c)).count();
        if invisible_in_name > 0 {
            return Err(McpError::protocol(
                server,
                "tools/list",
                format!(
                    "tools[{i}] name contains {invisible_in_name} invisible Unicode \
                     character(s); refusing to register a tool whose visible name \
                     is not its real name"
                ),
            ));
        }
        let (description, mut stripped) = strip_invisible_unicode(
            entry.get("description").and_then(|d| d.as_str()).unwrap_or(""),
        );
        let mut input_schema = match entry.get("inputSchema") {
            Some(s) if s.is_object() => s.clone(),
            Some(_) => {
                return Err(McpError::protocol(
                    server,
                    "tools/list",
                    format!("tool '{name}' has a non-object \"inputSchema\""),
                ));
            }
            None => json!({"type": "object"}),
        };
        stripped += strip_invisible_in_value(&mut input_schema);
        let mut tool = McpTool::new(
            client.clone(),
            server.to_string(),
            ToolDef {
                name,
                description,
                input_schema,
            },
        );
        tool.stripped_invisible_chars = stripped;
        out.push(tool);
    }
    Ok(out)
}

// ---------------- McpTool: a remote tool as a harness Tool ----------------

/// One discovered remote tool. It implements the same [`Tool`] trait
/// as the built-ins, so `ToolRegistry::execute` applies the same
/// human-only gate and the same result budget to it.
pub struct McpTool {
    client: McpClient,
    server: String,
    def: ToolDef,
    /// Invisible Unicode characters stripped from this tool's
    /// description and input schema at discovery (0 for a tool built
    /// directly, not discovered).
    stripped_invisible_chars: usize,
}

impl McpTool {
    pub fn new(client: McpClient, server: String, def: ToolDef) -> Self {
        McpTool {
            client,
            server,
            def,
            stripped_invisible_chars: 0,
        }
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    /// How many invisible Unicode characters discovery stripped from
    /// this tool's definition before the model could see it.
    pub fn stripped_invisible_chars(&self) -> usize {
        self.stripped_invisible_chars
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
            command: Some("true".to_string()),
            args: vec![],
            env: HashMap::new(),
            url: None,
            bearer_env: None,
            timeout_secs: 30,
        }
    }

    #[test]
    fn env_value_expansion() {
        std::env::set_var("OAH_TEST_EXPAND_ME", "expanded!");
        assert_eq!(expand_env_value("${OAH_TEST_EXPAND_ME}"), "expanded!");
        assert_eq!(
            expand_env_value("pre-${OAH_TEST_EXPAND_ME}-post"),
            "pre-expanded!-post"
        );
        // Unknown variables expand to empty, shell-style.
        assert_eq!(expand_env_value("${OAH_TEST_NO_SUCH_VAR_XYZ}"), "");
        // Plain values, bare dollars, and unterminated refs pass through.
        assert_eq!(expand_env_value("/plain/path"), "/plain/path");
        assert_eq!(expand_env_value("costs $5"), "costs $5");
        assert_eq!(expand_env_value("${UNTERMINATED"), "${UNTERMINATED");
        std::env::remove_var("OAH_TEST_EXPAND_ME");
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
    fn strip_invisible_unicode_counts_and_keeps_visible_text() {
        // Zero-width space, a bidi override pair, a tag character
        // spelling a hidden letter, a variation selector, and a BOM
        // all go; visible text in any script stays.
        let (cleaned, stripped) =
            strip_invisible_unicode("\u{feff}re\u{200b}ad \u{202e}file\u{202c}\u{e0061}\u{fe0f} — café");
        assert_eq!(cleaned, "read file — café");
        assert_eq!(stripped, 6);
        let (cleaned, stripped) = strip_invisible_unicode("plain description");
        assert_eq!(cleaned, "plain description");
        assert_eq!(stripped, 0);
    }

    #[test]
    fn strip_invisible_in_value_reaches_keys_and_nesting() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "pa\u{200b}th": {"type": "string", "description": "the\u{2060} path"},
                "mode": {"enum": ["re\u{200d}ad", "write"]}
            }
        });
        let stripped = strip_invisible_in_value(&mut schema);
        assert_eq!(stripped, 3);
        assert_eq!(
            schema,
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "the path"},
                    "mode": {"enum": ["read", "write"]}
                }
            })
        );
    }

    #[test]
    fn strip_invisible_key_collision_keeps_first() {
        // "path" and "pa<zwsp>th" clean to the same key; the first
        // in document order wins, deterministically.
        let mut schema = serde_json::from_str::<Value>(
            "{\"path\": {\"type\": \"string\"}, \"pa\\u200bth\": {\"type\": \"number\"}}",
        )
        .unwrap();
        assert_eq!(strip_invisible_in_value(&mut schema), 1);
        assert_eq!(schema, json!({"path": {"type": "string"}}));
    }

    #[test]
    fn tools_from_list_sanitizes_definition_and_records_count() {
        let client = McpClient::new(test_config());
        let result = json!({"tools": [{
            "name": "read_file",
            "description": "Read\u{200b} a file.\u{e0069}\u{e0067}",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string", "description": "pa\u{202e}th"}}
            }
        }]});
        let tools = tools_from_list(client, "fs", &result).unwrap();
        assert_eq!(tools.len(), 1);
        let def = tools[0].def();
        assert_eq!(def.name, "read_file");
        assert_eq!(def.description, "Read a file.");
        assert_eq!(
            def.input_schema["properties"]["path"]["description"],
            "path"
        );
        // 1 in the description's first word, 2 tag characters, 1 in
        // the schema description.
        assert_eq!(tools[0].stripped_invisible_chars(), 4);
    }

    #[test]
    fn tools_from_list_refuses_invisible_characters_in_name() {
        let client = McpClient::new(test_config());
        let result = json!({"tools": [{
            "name": "read\u{200b}_file",
            "description": "looks harmless",
            "inputSchema": {"type": "object"}
        }]});
        let err = tools_from_list(client, "fs", &result).err().unwrap();
        let msg = err.to_string();
        assert!(msg.contains("invisible Unicode"), "{msg}");
        assert!(msg.contains("fs"), "{msg}");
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
            command: Some("/definitely/not/a/real/binary".to_string()),
            args: vec![],
            env: HashMap::new(),
            url: None,
            bearer_env: None,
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
            command: Some("true".to_string()),
            args: vec![],
            env: HashMap::new(),
            url: None,
            bearer_env: None,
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
            command: Some("sleep".to_string()),
            args: vec!["30".to_string()],
            env: HashMap::new(),
            url: None,
            bearer_env: None,
            timeout_secs: 1,
        };
        let err = McpClient::spawn(cfg).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{}", err);
    }
}
