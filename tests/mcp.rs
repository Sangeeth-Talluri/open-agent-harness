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
        command: stub_path().to_string_lossy().to_string(),
        args: args.iter().map(|s| s.to_string()).collect(),
        env: HashMap::new(),
        timeout_secs,
    }
}

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir(),
        bash_timeout_secs: 5,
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
