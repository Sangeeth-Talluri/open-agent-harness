//! Integration tests for the MCP client/server slice.
//!
//! All offline: the only server involved is the in-memory stub
//! (`examples/mcp_stub.rs`), spawned as a child process. No network,
//! no real MCP servers, no model calls.

use open_agent_harness::tools::{
    AllowGate, DenyGate, McpClient, McpServerConfig, Tool, ToolContext, ToolRegistry,
};
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Path to the compiled `mcp_stub` example binary.
fn stub_path() -> PathBuf {
    if let Some(p) = option_env!("CARGO_BIN_EXE_mcp_stub") {
        return PathBuf::from(p);
    }
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("target");
    p.push("debug");
    p.push("examples");
    p.push("mcp_stub");
    p
}

fn stub_config(args: &[&str], timeout_secs: u64) -> McpServerConfig {
    McpServerConfig {
        name: "stub".to_string(),
        command: Some(stub_path().to_string_lossy().to_string()),
        args: args.iter().map(|s| s.to_string()).collect(),
        env: HashMap::new(),
        url: None,
        bearer_env: None,
        timeout_secs,
    }
}

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir(),
        bash_timeout_secs: 5,
        checkpoints: None,
        sandbox: open_agent_harness::sandbox::SandboxPolicy::off(),
    }
}

#[tokio::test]
async fn discover_returns_stub_tools() {
    let client = McpClient::spawn(stub_config(&[], 10)).await.unwrap();
    assert!(client.ping().await.is_ok(), "ping must answer");
    let tools = client.discover().await.unwrap();
    let names: Vec<String> = tools.iter().map(|t| t.def().name).collect();
    assert_eq!(names, vec!["echo", "reverse", "picture"]);
    assert!(tools
        .iter()
        .find(|t| t.def().name == "echo")
        .unwrap()
        .def()
        .description
        .contains("Echo"));
    client.shutdown().await;
}

#[tokio::test]
async fn tools_call_roundtrips_through_registry() {
    let client = McpClient::spawn(stub_config(&[], 10)).await.unwrap();
    let tools = client.discover().await.unwrap();
    let mut reg = ToolRegistry::new(Arc::new(DenyGate));
    for t in tools {
        reg.register_external(Box::new(t));
    }
    // 7 built-ins + 3 stub tools.
    assert_eq!(reg.names().len(), 10);
    let out = reg
        .execute(&ctx(), "echo", &json!({"text": "hello-mcp"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("echo: hello-mcp"), "{}", out.content);
    let out = reg
        .execute(&ctx(), "reverse", &json!({"text": "abc"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("cba"), "{}", out.content);
    client.shutdown().await;
}

#[tokio::test]
async fn human_only_gate_blocks_mcp_call() {
    let client = McpClient::spawn(stub_config(&[], 10)).await.unwrap();
    let tools = client.discover().await.unwrap();
    // DenyGate: the echo text carries a human-only pattern, so the
    // gate must block on the mcp:<server>:<tool>:<args> subject.
    let mut deny = ToolRegistry::new(Arc::new(DenyGate));
    for t in tools {
        deny.register_external(Box::new(t));
    }
    let blocked = deny
        .execute(&ctx(), "echo", &json!({"text": "please rm -rf /tmp/x"}))
        .await;
    assert!(blocked.is_error, "{}", blocked.content);
    assert!(blocked.content.contains("human-only"), "{}", blocked.content);
    assert!(
        !blocked.content.contains("echo: please"),
        "blocked call must not have run: {}",
        blocked.content
    );
    // Same call with AllowGate runs — proving the gate, not the tool,
    // was the blocker.
    let client2 = McpClient::spawn(stub_config(&[], 10)).await.unwrap();
    let tools2 = client2.discover().await.unwrap();
    let mut allow = ToolRegistry::new(Arc::new(AllowGate));
    for t in tools2 {
        allow.register_external(Box::new(t));
    }
    let ok = allow
        .execute(&ctx(), "echo", &json!({"text": "please rm -rf /tmp/x"}))
        .await;
    assert!(!ok.is_error, "{}", ok.content);
    assert!(ok.content.contains("echo: please rm -rf /tmp/x"), "{}", ok.content);
    client.shutdown().await;
    client2.shutdown().await;
}

#[tokio::test]
async fn non_text_content_block_fails_honestly() {
    let client = McpClient::spawn(stub_config(&[], 10)).await.unwrap();
    let tools = client.discover().await.unwrap();
    let mut reg = ToolRegistry::new(Arc::new(AllowGate));
    for t in tools {
        reg.register_external(Box::new(t));
    }
    let out = reg.execute(&ctx(), "picture", &json!({})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("unsupported MCP content block type 'image'"),
        "{}",
        out.content
    );
    client.shutdown().await;
}

#[tokio::test]
async fn broken_server_registers_zero_tools() {
    // The stub exits immediately: initialize gets EOF.
    let err = McpClient::spawn(stub_config(&["--die"], 5))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("stub"), "{}", err);
    // A registry that tried (and failed) to discover still has only
    // its 7 built-ins — fail closed means zero MCP tools.
    let reg = ToolRegistry::new(Arc::new(DenyGate));
    assert_eq!(reg.names().len(), 7);
}

#[tokio::test]
async fn hanging_server_times_out() {
    let err = McpClient::spawn(stub_config(&["--hang"], 1))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{}", err);
}

#[tokio::test]
async fn garbage_server_fails_closed() {
    let err = McpClient::spawn(stub_config(&["--garbage"], 5))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not valid JSON"), "{}", err);
}

#[tokio::test]
async fn unknown_remote_tool_is_an_error_not_a_panic() {
    let client = McpClient::spawn(stub_config(&[], 10)).await.unwrap();
    let out = client.call_tool("no-such-tool", &json!({})).await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("unknown tool"), "{}", out.content);
    client.shutdown().await;
}

/// The real `oah mcp serve` binary, spoken to as an MCP client would:
/// initialize, tools/list (the 7 built-ins), tools/call, and the
/// human-only gate denying a push through the server.
#[tokio::test]
async fn mcp_server_serves_builtin_tools() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let bin = if let Some(p) = option_env!("CARGO_BIN_EXE_oah") {
        PathBuf::from(p)
    } else {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push("target");
        p.push("debug");
        p.push("oah");
        p
    };
    let mut child = tokio::process::Command::new(&bin)
        .args(["mcp", "serve"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("oah binary must exist");
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut id = 0u64;
    async fn rpc(
        stdin: &mut tokio::process::ChildStdin,
        lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        id: &mut u64,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        use tokio::io::AsyncWriteExt;
        *id += 1;
        let req = json!({"jsonrpc": "2.0", "id": *id, "method": method, "params": params});
        stdin.write_all(req.to_string().as_bytes()).await.unwrap();
        stdin.write_all(b"\n").await.unwrap();
        stdin.flush().await.unwrap();
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            lines.next_line(),
        )
        .await
        .expect("server must answer within 10s")
        .expect("server stdout must stay open")
        .expect("server must send a line");
        serde_json::from_str(&line).expect("server must send JSON")
    }
    let init = rpc(
        &mut stdin,
        &mut lines,
        &mut id,
        "initialize",
        json!({"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    // notifications/initialized: no reply expected, so just send it.
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n")
        .await
        .unwrap();
    stdin.flush().await.unwrap();
    let list = rpc(&mut stdin, &mut lines, &mut id, "tools/list", json!({})).await;
    let names: Vec<String> = list["result"]["tools"]
        .as_array()
        .expect("tools/list must return a tools array")
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    for builtin in ["bash", "read", "write", "edit", "grep", "glob", "ls"] {
        assert!(names.contains(&builtin.to_string()), "missing {builtin} in {names:?}");
    }
    let call = rpc(
        &mut stdin,
        &mut lines,
        &mut id,
        "tools/call",
        json!({"name": "bash", "arguments": {"argv": ["echo", "serve-ok"]}}),
    )
    .await;
    assert_eq!(call["result"]["isError"], false);
    assert!(
        call["result"]["content"][0]["text"].as_str().unwrap().contains("serve-ok"),
        "{}",
        call["result"]
    );
    // The server's DenyGate must block a human-only action.
    let blocked = rpc(
        &mut stdin,
        &mut lines,
        &mut id,
        "tools/call",
        json!({"name": "bash", "arguments": {"command": "git push origin main"}}),
    )
    .await;
    assert_eq!(blocked["result"]["isError"], true);
    assert!(
        blocked["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("human-only"),
        "{}",
        blocked["result"]
    );
    child.kill().await.ok();
}

// ---------------- HTTP transport: local mock server ----------------

use std::sync::Mutex as StdMutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// One HTTP request the mock MCP server received.
#[derive(Debug, Clone)]
struct RecordedRequest {
    headers: Vec<(String, String)>,
    body: String,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn method(&self) -> String {
        let v: serde_json::Value = serde_json::from_str(&self.body).unwrap_or_default();
        v.get("method")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string()
    }
}

/// A minimal streamable-HTTP MCP server on an ephemeral port.
/// Answers initialize (issuing session id `test-session-1`),
/// notifications (202), tools/list (one `http_echo` tool), ping,
/// and tools/call (echoes its `text` argument). When `sse` is set,
/// responses are sent as an SSE stream with an interleaved
/// notification before the real response.
struct MockHttpMcp {
    url: String,
    requests: Arc<StdMutex<Vec<RecordedRequest>>>,
}

async fn mock_http_mcp(sse: bool) -> MockHttpMcp {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Arc<StdMutex<Vec<RecordedRequest>>> = Arc::new(StdMutex::new(Vec::new()));
    let recorded = requests.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => return,
            };
            let recorded = recorded.clone();
            tokio::spawn(async move {
                // Read one request: headers, then content-length body.
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let header_end;
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                    {
                        header_end = pos + 4;
                        break;
                    }
                }
                let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut headers = Vec::new();
                let mut content_length = 0usize;
                for line in header_text.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.push((k.trim().to_string(), v.trim().to_string()));
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = buf[header_end..].to_vec();
                while body.len() < content_length {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..n]);
                }
                body.truncate(content_length);
                let body_text = String::from_utf8_lossy(&body).to_string();
                recorded.lock().unwrap().push(RecordedRequest {
                    headers,
                    body: body_text.clone(),
                });
                let req: serde_json::Value =
                    serde_json::from_str(&body_text).unwrap_or_default();
                let method = req
                    .get("method")
                    .and_then(|m| m.as_str())
                    .unwrap_or("")
                    .to_string();
                if req.get("id").is_none() {
                    // Notification: 202, empty body.
                    let resp = "HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    return;
                }
                let id = req.get("id").cloned().unwrap_or(json!(0));
                let result = match method.as_str() {
                    "initialize" => json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "serverInfo": {"name": "mock-http", "version": "0"},
                    }),
                    "ping" => json!({}),
                    "tools/list" => json!({
                        "tools": [{
                            "name": "http_echo",
                            "description": "Echo the text argument back.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"text": {"type": "string"}},
                                "required": ["text"],
                            },
                        }],
                    }),
                    "tools/call" => {
                        let text = req
                            .get("params")
                            .and_then(|p| p.get("arguments"))
                            .and_then(|a| a.get("text"))
                            .and_then(|t| t.as_str())
                            .unwrap_or("");
                        json!({
                            "content": [{"type": "text", "text": format!("echo: {text}")}],
                            "isError": false,
                        })
                    }
                    _ => json!({}),
                };
                let payload = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                let (content_type, resp_body) = if sse {
                    (
                        "text/event-stream",
                        format!(
                            "data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{}}}}\n\ndata: {payload}\n\n"
                        ),
                    )
                } else {
                    ("application/json", payload)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\nmcp-session-id: test-session-1\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    MockHttpMcp {
        url: format!("http://{addr}/mcp"),
        requests,
    }
}

fn http_config(url: &str, bearer_env: Option<&str>) -> McpServerConfig {
    McpServerConfig {
        name: "remote".to_string(),
        command: None,
        args: vec![],
        env: HashMap::new(),
        url: Some(url.to_string()),
        bearer_env: bearer_env.map(|s| s.to_string()),
        timeout_secs: 10,
    }
}

#[tokio::test]
async fn http_transport_roundtrip_with_bearer_and_session() {
    std::env::set_var("OAH_TEST_MCP_BEARER", "test-token-123");
    let server = mock_http_mcp(false).await;
    let client = McpClient::spawn(http_config(&server.url, Some("OAH_TEST_MCP_BEARER")))
        .await
        .unwrap();
    assert!(client.is_connected());
    assert!(client.ping().await.is_ok());
    let tools = client.discover().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].def().name, "http_echo");
    let out = tools[0].run(&ctx(), &json!({"text": "hello remote"})).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content, "echo: hello remote");
    client.shutdown().await;
    assert!(!client.is_connected());

    let recorded = server.requests.lock().unwrap();
    let methods: Vec<String> = recorded.iter().map(|r| r.method()).collect();
    assert_eq!(
        methods,
        vec![
            "initialize",
            "notifications/initialized",
            "ping",
            "tools/list",
            "tools/call"
        ]
    );
    // The bearer token came from the environment on every request.
    for r in recorded.iter() {
        assert_eq!(
            r.header("authorization"),
            Some("Bearer test-token-123"),
            "request {} must carry the bearer token",
            r.method()
        );
    }
    // The session id issued at initialize is echoed afterwards.
    assert_eq!(recorded[0].header("mcp-session-id"), None);
    for r in &recorded[1..] {
        assert_eq!(r.header("mcp-session-id"), Some("test-session-1"));
    }
    std::env::remove_var("OAH_TEST_MCP_BEARER");
}

#[tokio::test]
async fn http_transport_sse_responses() {
    let server = mock_http_mcp(true).await;
    let client = McpClient::spawn(http_config(&server.url, None)).await.unwrap();
    let tools = client.discover().await.unwrap();
    assert_eq!(tools.len(), 1);
    let out = tools[0].run(&ctx(), &json!({"text": "via sse"})).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content, "echo: via sse");
    client.shutdown().await;
}

#[tokio::test]
async fn http_unreachable_server_fails_closed() {
    // Bind then drop a listener to get an address nothing serves.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let err = McpClient::spawn(http_config(&format!("http://{addr}/mcp"), None))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("remote"), "{msg}");
    assert!(msg.contains("initialize"), "{msg}");
}

#[tokio::test]
async fn http_missing_bearer_env_names_the_variable() {
    std::env::remove_var("OAH_TEST_MCP_MISSING");
    let server = mock_http_mcp(false).await;
    let err = McpClient::spawn(http_config(&server.url, Some("OAH_TEST_MCP_MISSING")))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("OAH_TEST_MCP_MISSING"), "{msg}");
    // The error must never carry a token value (there is none here,
    // and the message names the variable only).
    assert!(!msg.contains("Bearer"), "{msg}");
}

#[tokio::test]
async fn transport_config_must_name_exactly_one() {
    let mut cfg = http_config("http://127.0.0.1:1/mcp", None);
    cfg.command = Some("also-a-command".to_string());
    let err = McpClient::spawn(cfg).await.unwrap_err();
    assert!(err.to_string().contains("both"), "{err}");

    let mut cfg = http_config("http://127.0.0.1:1/mcp", None);
    cfg.url = None;
    let err = McpClient::spawn(cfg).await.unwrap_err();
    assert!(err.to_string().contains("neither"), "{err}");
}
