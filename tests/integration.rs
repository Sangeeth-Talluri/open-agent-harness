//! Integration tests: provider adapters and auth flows against a
//! local mock HTTP server. No real API keys, no real model calls —
//! these tests verify the wire formats and plumbing only.

use open_agent_harness::auth::{self, Resolved, ResolvedCredentials, Source};
use open_agent_harness::provider::{build_provider, ProviderConfig};
use open_agent_harness::types::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Handler = Arc<dyn Fn(&str, &str, &str) -> (String, String) + Send + Sync>;
type FullHandler = Arc<dyn Fn(&str, &str, &str) -> (u16, String, String) + Send + Sync>;

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<(String, String, String)>>>, // method, path, body
    content_types: Arc<Mutex<Vec<String>>>,              // Content-Type per request
    headers: Arc<Mutex<Vec<String>>>,                    // raw header block per request
}

/// Start a mock server. The handler receives (method, path, body) and
/// returns (content_type, response_body); the response is always 200.
async fn mock_server(handler: Handler) -> MockServer {
    mock_server_full(Arc::new(move |m, p, b| {
        let (content_type, body) = handler(m, p, b);
        (200, content_type, body)
    }))
    .await
}

/// Start a mock server whose handler also picks the response status:
/// it returns (status, content_type, response_body).
async fn mock_server_full(handler: FullHandler) -> MockServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let reqs = requests.clone();
    let content_types: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let ctypes = content_types.clone();
    let headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hdrs = headers.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => return,
            };
            let handler = handler.clone();
            let reqs = reqs.clone();
            let ctypes = ctypes.clone();
            let hdrs = hdrs.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Read headers.
                let header_end;
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = find(&buf, b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut parts = header_text.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                let content_length: usize = header_text
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            v.trim().parse().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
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
                reqs.lock().unwrap().push((method.clone(), path.clone(), body_text.clone()));
                hdrs.lock().unwrap().push(header_text.clone());
                let req_content_type = header_text
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("content-type") {
                            Some(v.trim().to_string())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_default();
                ctypes.lock().unwrap().push(req_content_type);
                let (status, content_type, resp_body) = handler(&method, &path, &body_text);
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    MockServer {
        base_url: format!("http://{addr}"),
        requests,
        content_types,
        headers,
    }
}

/// Case-insensitive header lookup in a recorded raw header block.
fn header_value(block: &str, name: &str) -> Option<String> {
    block.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim().eq_ignore_ascii_case(name) {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn resolved_key() -> Resolved {
    Resolved {
        credentials: ResolvedCredentials::ApiKey("sk-fake-test".to_string()),
        source: Source::Env("TEST".to_string()),
    }
}

fn resolved_oauth() -> Resolved {
    Resolved {
        credentials: ResolvedCredentials::BearerToken("sk-ant-oat-test".to_string()),
        source: Source::Env("TEST".to_string()),
    }
}

fn cfg(base: &str) -> ProviderConfig {
    let mut c = ProviderConfig::new();
    c.base_url = Some(base.to_string());
    c
}

#[tokio::test]
async fn anthropic_adapter_roundtrip() {
    let handler: Handler = Arc::new(|_m, path, body| {
        assert!(path.ends_with("/v1/messages"), "path: {path}");
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["model"], "claude-sonnet-4-5");
        (
            "application/json".to_string(),
            json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "I'll check."},
                    {"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "ls"}}
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 100, "output_tokens": 25, "cache_read_input_tokens": 40}
            })
            .to_string(),
        )
    });
    let server = mock_server(handler).await;
    let provider = build_provider("anthropic", &cfg(&server.base_url), &resolved_key()).unwrap();
    let req = ChatRequest::new("claude-sonnet-4-5", vec![Message::user_text("hi")]);
    let resp = provider.chat(&req).await.unwrap();
    assert_eq!(resp.message.text(), "I'll check.");
    assert_eq!(resp.message.tool_uses().len(), 1);
    assert_eq!(resp.usage.input_tokens, 100);
    assert_eq!(resp.usage.cache_read_tokens, 40);
    assert!(resp.cost_usd.is_some(), "known model must have a cost");
    assert_eq!(resp.stop_reason, StopReason::ToolUse);
}

fn ok_message_handler() -> Handler {
    Arc::new(|_m, _path, _body| {
        (
            "application/json".to_string(),
            json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "text", "text": "hi there"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 3}
            })
            .to_string(),
        )
    })
}

/// The Claude Code OAuth contract, asserted on the wire for both the
/// plain and the streaming call: Bearer auth, both beta flags, a
/// claude-cli user-agent, and the system prompt as an array whose
/// first block is exactly the identity string.
#[tokio::test]
async fn anthropic_oauth_request_follows_claude_code_contract() {
    let server = mock_server(ok_message_handler()).await;
    let provider = build_provider("anthropic", &cfg(&server.base_url), &resolved_oauth()).unwrap();
    let mut req = ChatRequest::new("claude-sonnet-4-5", vec![Message::user_text("hello")]);
    req.system = Some("You are oah, a coding harness.".to_string());
    let resp = provider.chat(&req).await.unwrap();
    assert_eq!(resp.message.text(), "hi there");
    // The streaming call must carry the same shape.
    struct Collect(Vec<String>);
    #[async_trait::async_trait]
    impl StreamSink for Collect {
        async fn on_event(&mut self, event: StreamEvent) {
            if let StreamEvent::TextDelta(t) = event {
                self.0.push(t);
            }
        }
    }
    let mut sink = Collect(Vec::new());
    let _ = provider.chat_stream(&req, &mut sink).await.unwrap();

    let headers = server.headers.lock().unwrap();
    assert_eq!(headers.len(), 2, "one plain + one streaming request");
    // The expected Authorization value, derived from the credential
    // under test rather than a second copy of the token string.
    let expected_auth = match &resolved_oauth().credentials {
        ResolvedCredentials::BearerToken(t) => format!("Bearer {t}"),
        _ => unreachable!("resolved_oauth is a bearer credential"),
    };
    for block in headers.iter() {
        assert_eq!(
            header_value(block, "authorization"),
            Some(expected_auth.clone()),
            "headers: {block}"
        );
        assert_eq!(
            header_value(block, "anthropic-beta").as_deref(),
            Some("claude-code-20250219,oauth-2025-04-20"),
            "headers: {block}"
        );
        let ua = header_value(block, "user-agent").expect("OAuth sends a user-agent");
        assert!(ua.starts_with("claude-cli/"), "user-agent: {ua}");
        assert_eq!(header_value(block, "x-app").as_deref(), Some("cli"));
        assert!(header_value(block, "x-api-key").is_none(), "headers: {block}");
    }
    let requests = server.requests.lock().unwrap();
    for (_, path, body) in requests.iter() {
        assert!(path.starts_with("/v1/messages"), "path: {path}");
        assert!(path.contains("beta=true"), "path: {path}");
        let v: Value = serde_json::from_str(body).unwrap();
        let system = v["system"]
            .as_array()
            .expect("OAuth system must be an array of blocks");
        assert_eq!(system.len(), 2, "body: {body}");
        assert_eq!(system[0]["type"], "text");
        assert_eq!(
            system[0]["text"],
            "You are Claude Code, Anthropic's official CLI for Claude."
        );
        assert_eq!(system[1]["text"], "You are oah, a coding harness.");
    }
}

/// With no harness system prompt, an OAuth request still sends the
/// identity block — alone. (No system at all is a 400 on this path.)
#[tokio::test]
async fn anthropic_oauth_request_without_system_sends_identity_only() {
    let server = mock_server(ok_message_handler()).await;
    let provider = build_provider("anthropic", &cfg(&server.base_url), &resolved_oauth()).unwrap();
    let req = ChatRequest::new("claude-sonnet-4-5", vec![Message::user_text("hello")]);
    provider.chat(&req).await.unwrap();
    let requests = server.requests.lock().unwrap();
    let v: Value = serde_json::from_str(&requests[0].2).unwrap();
    let system = v["system"].as_array().expect("OAuth system must be an array");
    assert_eq!(system.len(), 1);
    assert_eq!(
        system[0]["text"],
        "You are Claude Code, Anthropic's official CLI for Claude."
    );
}

/// The API-key path must NOT pick up any of the OAuth shaping:
/// x-api-key auth, no beta flags, no claude-cli identity. The
/// system prompt is an array of one text block — the array form
/// is what prompt caching requires (the block carries the cache
/// breakpoint); it is not the OAuth identity shaping.
#[tokio::test]
async fn anthropic_api_key_request_shape_unchanged() {
    let server = mock_server(ok_message_handler()).await;
    let provider = build_provider("anthropic", &cfg(&server.base_url), &resolved_key()).unwrap();
    let mut req = ChatRequest::new("claude-sonnet-4-5", vec![Message::user_text("hello")]);
    req.system = Some("You are oah, a coding harness.".to_string());
    provider.chat(&req).await.unwrap();

    let headers = server.headers.lock().unwrap();
    let block = &headers[0];
    assert_eq!(
        header_value(block, "x-api-key").as_deref(),
        Some("sk-fake-test")
    );
    assert!(header_value(block, "authorization").is_none(), "headers: {block}");
    assert!(
        header_value(block, "anthropic-beta").is_none(),
        "headers: {block}"
    );
    if let Some(ua) = header_value(block, "user-agent") {
        assert!(!ua.starts_with("claude-cli/"), "user-agent: {ua}");
    }
    let requests = server.requests.lock().unwrap();
    let (_, path, body) = &requests[0];
    assert_eq!(path, "/v1/messages");
    let v: Value = serde_json::from_str(body).unwrap();
    let system = v["system"]
        .as_array()
        .expect("system is an array (prompt-caching form)");
    assert_eq!(system.len(), 1);
    assert_eq!(system[0]["text"], "You are oah, a coding harness.");
    assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
}

/// A rejected Messages call must surface the status and the API's own
/// error body — this text is what a provider_error stop now prints.
#[tokio::test]
async fn anthropic_error_surfaces_status_and_body() {
    let handler: FullHandler = Arc::new(|_m, _p, _b| {
        (
            400,
            "application/json".to_string(),
            json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": "system prefix missing"}
            })
            .to_string(),
        )
    });
    let server = mock_server_full(handler).await;
    let provider = build_provider("anthropic", &cfg(&server.base_url), &resolved_oauth()).unwrap();
    let req = ChatRequest::new("claude-sonnet-4-5", vec![Message::user_text("hello")]);
    let err = provider.chat(&req).await.unwrap_err();
    let text = format!("{err}");
    assert!(text.contains("Anthropic API returned 400"), "error: {text}");
    assert!(text.contains("system prefix missing"), "error: {text}");
}

#[tokio::test]
async fn openai_chat_adapter_roundtrip() {
    let handler: Handler = Arc::new(|_m, path, _body| {
        assert!(path.ends_with("/chat/completions"), "path: {path}");
        (
            "application/json".to_string(),
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "c1", "type": "function",
                            "function": {"name": "read", "arguments": "{\"path\": \"x.txt\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10,
                          "prompt_tokens_details": {"cached_tokens": 20}}
            })
            .to_string(),
        )
    });
    let server = mock_server(handler).await;
    let provider = build_provider("openai", &cfg(&server.base_url), &resolved_key()).unwrap();
    let req = ChatRequest::new("gpt-5", vec![Message::user_text("hi")]);
    let resp = provider.chat(&req).await.unwrap();
    let calls = resp.message.tool_uses();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "read");
    assert_eq!(calls[0].2["path"], "x.txt");
    assert_eq!(resp.usage.cache_read_tokens, 20);
}

#[tokio::test]
async fn openai_streaming_parses_deltas() {
    let handler: Handler = Arc::new(|_m, _p, _b| {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        );
        ("text/event-stream".to_string(), sse.to_string())
    });
    let server = mock_server(handler).await;
    let provider = build_provider("openai", &cfg(&server.base_url), &resolved_key()).unwrap();
    let req = ChatRequest::new("gpt-5", vec![Message::user_text("hi")]);
    struct Collect(Vec<String>);
    #[async_trait::async_trait]
    impl StreamSink for Collect {
        async fn on_event(&mut self, event: StreamEvent) {
            if let StreamEvent::TextDelta(t) = event {
                self.0.push(t);
            }
        }
    }
    let mut sink = Collect(Vec::new());
    let resp = provider.chat_stream(&req, &mut sink).await.unwrap();
    assert_eq!(sink.0.join(""), "Hello");
    assert_eq!(resp.message.text(), "Hello");
    assert_eq!(resp.usage.input_tokens, 5);
}

#[tokio::test]
async fn gemini_adapter_roundtrip() {
    let handler: Handler = Arc::new(|_m, path, _b| {
        assert!(path.contains(":generateContent"), "path: {path}");
        (
            "application/json".to_string(),
            json!({
                "candidates": [{
                    "content": {"role": "model", "parts": [
                        {"text": "working"},
                        {"functionCall": {"name": "grep", "args": {"pattern": "foo"}}}
                    ]},
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 30, "candidatesTokenCount": 12}
            })
            .to_string(),
        )
    });
    let server = mock_server(handler).await;
    let provider = build_provider("gemini", &cfg(&server.base_url), &resolved_key()).unwrap();
    let req = ChatRequest::new("gemini-2.5-flash", vec![Message::user_text("hi")]);
    let resp = provider.chat(&req).await.unwrap();
    assert_eq!(resp.message.text(), "working");
    let calls = resp.message.tool_uses();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "grep");
    assert_eq!(resp.stop_reason, StopReason::ToolUse);
}

#[tokio::test]
async fn gemini_thought_signature_roundtrips() {
    // Regression (live run, 2026-12-03): Gemini 3.x signs functionCall
    // parts with a thoughtSignature and rejects the follow-up request
    // with 400 INVALID_ARGUMENT when the history omits it. The adapter
    // must carry the signature from the response back into the next
    // request's functionCall part, verbatim.
    let handler: Handler = Arc::new(|_m, _path, _b| {
        (
            "application/json".to_string(),
            json!({
                "candidates": [{
                    "content": {"role": "model", "parts": [
                        {"functionCall": {"name": "write", "args": {"path": "a.txt"}},
                         "thoughtSignature": "sig-abc-123"}
                    ]},
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5}
            })
            .to_string(),
        )
    });
    let server = mock_server(handler).await;
    let provider = build_provider("gemini", &cfg(&server.base_url), &resolved_key()).unwrap();
    let req = ChatRequest::new("gemini-3.5-flash-lite", vec![Message::user_text("write it")]);
    let resp = provider.chat(&req).await.unwrap();
    // The parsed ToolUse carries the signature.
    let sig = match &resp.message.content[0] {
        Content::ToolUse { thought_signature, .. } => thought_signature.clone(),
        other => panic!("expected ToolUse, got {other:?}"),
    };
    assert_eq!(sig.as_deref(), Some("sig-abc-123"));
    // Follow-up turn: assistant tool call + tool result go back out;
    // the functionCall part must carry the signature.
    let follow = ChatRequest::new(
        "gemini-3.5-flash-lite",
        vec![
            Message::user_text("write it"),
            resp.message.clone(),
            Message::tool_results(vec![Content::ToolResult {
                tool_use_id: "gemini-call-1".to_string(),
                content: "ok".to_string(),
                is_error: false,
            }]),
        ],
    );
    let _ = provider.chat(&follow).await.unwrap();
    let reqs = server.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let body: Value = serde_json::from_str(&reqs[1].2).unwrap();
    let parts = body["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(parts[0]["thoughtSignature"], json!("sig-abc-123"));
    assert_eq!(parts[0]["functionCall"]["name"], json!("write"));
}

#[tokio::test]
async fn cohere_adapter_roundtrip() {
    let handler: Handler = Arc::new(|_m, path, _b| {
        assert!(path.ends_with("/v2/chat"), "path: {path}");
        (
            "application/json".to_string(),
            json!({
                "id": "x",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "hello from cohere"}]},
                "finish_reason": "COMPLETE",
                "usage": {"tokens": {"input_tokens": 11, "output_tokens": 7}}
            })
            .to_string(),
        )
    });
    let server = mock_server(handler).await;
    let provider = build_provider("cohere", &cfg(&server.base_url), &resolved_key()).unwrap();
    let req = ChatRequest::new("command-r", vec![Message::user_text("hi")]);
    let resp = provider.chat(&req).await.unwrap();
    assert_eq!(resp.message.text(), "hello from cohere");
    assert_eq!(resp.usage.total(), 18);
}

#[tokio::test]
async fn responses_adapter_roundtrip() {
    let handler: Handler = Arc::new(|_m, path, _b| {
        assert!(path.ends_with("/responses"), "path: {path}");
        (
            "application/json".to_string(),
            json!({
                "id": "resp_1",
                "status": "completed",
                "output": [
                    {"type": "function_call", "call_id": "fc1", "name": "bash",
                     "arguments": "{\"command\": \"pwd\"}"},
                    {"type": "message", "role": "assistant",
                     "content": [{"type": "output_text", "text": "done"}]}
                ],
                "usage": {"input_tokens": 40, "output_tokens": 9}
            })
            .to_string(),
        )
    });
    let server = mock_server(handler).await;
    let provider = build_provider("openai-responses", &cfg(&server.base_url), &resolved_key()).unwrap();
    let req = ChatRequest::new("gpt-5", vec![Message::user_text("hi")]);
    let resp = provider.chat(&req).await.unwrap();
    assert_eq!(resp.message.tool_uses().len(), 1);
    assert_eq!(resp.stop_reason, StopReason::ToolUse);
}

#[tokio::test]
async fn oauth_refresh_against_mock() {
    let handler: Handler = Arc::new(|_m, _p, body| {
        // The Anthropic config is used here, so the refresh grant
        // goes to the same JSON token endpoint as the exchange.
        let v: Value = serde_json::from_str(body)
            .unwrap_or_else(|_| panic!("refresh body is not JSON: {body}"));
        assert_eq!(v["grant_type"], "refresh_token");
        assert_eq!(v["refresh_token"], "RT123");
        assert_eq!(v["client_id"], "9d1c250a-e61b-44d9-88ed-5944d1962f5e");
        (
            "application/json".to_string(),
            json!({"access_token": "AT-new", "refresh_token": "RT-new", "expires_in": 3600})
                .to_string(),
        )
    });
    let server = mock_server(handler).await;
    let mut cfg = auth::oauth_config("anthropic").unwrap();
    cfg.token_url = Box::leak(format!("{}/token", server.base_url).into_boxed_str());
    let client = reqwest::Client::new();
    let tokens = auth::refresh_oauth(&client, &cfg, "RT123").await.unwrap();
    assert_eq!(tokens.access_token, "AT-new");
    match tokens.into_stored() {
        auth::StoredCredential::OAuth { expires_at, .. } => {
            assert!(expires_at > 0);
        }
        _ => panic!("expected oauth credential"),
    }
}

#[tokio::test]
async fn oauth_exchange_through_shared_http_client() {
    // The login path must work through crate::http's shared client
    // (webpki ∪ native OS roots) — this drives the real exchange_code
    // against the mock token endpoint with that client, proving the
    // centralised builder didn't break the flow. (Plain HTTP locally:
    // it proves the request path, not TLS trust — a corporate-proxy
    // CA chain can't be reproduced in a test.)
    let handler: Handler = Arc::new(|_m, _p, body| {
        // Anthropic's token endpoint takes a JSON body (a form body
        // is rejected live as "Invalid request format") — parse the
        // body as JSON and assert the fields, including the state
        // echoed from the pasted `code#state` string and the clean
        // code with no `#` suffix.
        let v: Value = serde_json::from_str(body)
            .unwrap_or_else(|_| panic!("exchange body is not JSON: {body}"));
        assert_eq!(v["grant_type"], "authorization_code");
        assert_eq!(v["code"], "CODE42");
        assert_eq!(v["state"], "STATE42");
        assert_eq!(v["client_id"], "9d1c250a-e61b-44d9-88ed-5944d1962f5e");
        assert_eq!(
            v["redirect_uri"],
            "https://console.anthropic.com/oauth/code/callback"
        );
        assert_eq!(v["code_verifier"], "verifier");
        (
            "application/json".to_string(),
            json!({"access_token": "AT-shared", "refresh_token": "RT-shared", "expires_in": 3600})
                .to_string(),
        )
    });
    let server = mock_server(handler).await;
    let mut cfg = auth::oauth_config("anthropic").unwrap();
    cfg.token_url = Box::leak(format!("{}/token", server.base_url).into_boxed_str());
    let client = open_agent_harness::http::client();
    let tokens = auth::exchange_code(&client, &cfg, "CODE42", Some("STATE42"), "verifier")
        .await
        .unwrap();
    assert_eq!(tokens.access_token, "AT-shared");
    let cts = server.content_types.lock().unwrap();
    assert_eq!(cts.len(), 1);
    assert!(
        cts[0].contains("application/json"),
        "content-type: {}",
        cts[0]
    );
    drop(cts);
    // The native-roots loading path is wired into that same client.
    assert!(open_agent_harness::http::native_roots_added() > 0);
}

#[tokio::test]
async fn oauth_exchange_omits_state_for_codex_and_google() {
    // Only Anthropic's flow echoes the state in the exchange. Codex
    // and Google keep the plain RFC request shape even when the
    // caller has a state value at hand — no `state` field may leak
    // into their requests.
    let handler: Handler = Arc::new(|_m, _p, body| {
        assert!(body.contains("grant_type=authorization_code"), "body: {body}");
        assert!(body.contains("code=CODE42"), "body: {body}");
        assert!(!body.contains("state="), "body: {body}");
        (
            "application/json".to_string(),
            json!({"access_token": "AT-plain", "refresh_token": "RT-plain", "expires_in": 3600})
                .to_string(),
        )
    });

    let server = mock_server(handler.clone()).await;
    let mut codex_cfg = auth::oauth_config("openai-codex").unwrap();
    codex_cfg.token_url = Box::leak(format!("{}/token", server.base_url).into_boxed_str());
    let client = reqwest::Client::new();
    let tokens = auth::exchange_code(&client, &codex_cfg, "CODE42", Some("STATE42"), "verifier")
        .await
        .unwrap();
    assert_eq!(tokens.access_token, "AT-plain");
    let cts = server.content_types.lock().unwrap();
    assert!(
        cts[0].contains("application/x-www-form-urlencoded"),
        "content-type: {}",
        cts[0]
    );
    drop(cts);

    let server = mock_server(handler).await;
    let mut google_cfg = auth::google_oauth_config("cid".into(), "secret".into());
    google_cfg.token_url = Box::leak(format!("{}/token", server.base_url).into_boxed_str());
    let tokens = auth::exchange_code(&client, &google_cfg, "CODE42", Some("STATE42"), "verifier")
        .await
        .unwrap();
    assert_eq!(tokens.access_token, "AT-plain");
    let cts = server.content_types.lock().unwrap();
    assert!(
        cts[0].contains("application/x-www-form-urlencoded"),
        "content-type: {}",
        cts[0]
    );
}

#[tokio::test]
async fn google_adc_authorized_user_against_mock() {
    let handler: Handler = Arc::new(|_m, _p, body| {
        assert!(body.contains("grant_type=refresh_token"), "body: {body}");
        (
            "application/json".to_string(),
            json!({"access_token": "ya29.fake", "expires_in": 3600}).to_string(),
        )
    });
    let server = mock_server(handler).await;
    let dir = std::env::temp_dir().join(format!("oah-adc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let adc = dir.join("adc.json");
    std::fs::write(
        &adc,
        json!({
            "type": "authorized_user",
            "client_id": "fake-client",
            "client_secret": "fake-secret",
            "refresh_token": "fake-refresh"
        })
        .to_string(),
    )
    .unwrap();
    std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", &adc);
    std::env::set_var("OAH_GOOGLE_TOKEN_URL", format!("{}/token", server.base_url));
    let client = reqwest::Client::new();
    let token = open_agent_harness::cloud::google_adc_token(&client)
        .await
        .unwrap();
    assert_eq!(token.as_deref(), Some("ya29.fake"));
    std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
    std::env::remove_var("OAH_GOOGLE_TOKEN_URL");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn bedrock_converse_request_is_signed() {
    let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let cap = captured.clone();
    let handler: Handler = Arc::new(move |_m, path, _b| {
        *cap.lock().unwrap() = Some(path.to_string());
        (
            "application/json".to_string(),
            json!({
                "output": {"message": {"role": "assistant", "content": [{"text": "bedrock says hi"}]}},
                "stopReason": "end_turn",
                "usage": {"inputTokens": 12, "outputTokens": 4}
            })
            .to_string(),
        )
    });
    let server = mock_server(handler).await;
    let resolved = Resolved {
        credentials: ResolvedCredentials::Aws(Box::new(open_agent_harness::cloud::AwsCredentials {
            access_key_id: "AKIAFAKE".to_string(),
            secret_access_key: "fake-secret".to_string(),
            session_token: None,
            region: "us-east-1".to_string(),
        })),
        source: Source::AwsChain,
    };
    let provider = build_provider("bedrock", &cfg(&server.base_url), &resolved).unwrap();
    let req = ChatRequest::new(
        "anthropic.claude-sonnet-4-5-20250929-v1:0",
        vec![Message::user_text("hi")],
    );
    let resp = provider.chat(&req).await.unwrap();
    assert_eq!(resp.message.text(), "bedrock says hi");
    let path = captured.lock().unwrap().clone().unwrap();
    assert!(path.contains("/model/") && path.contains("/converse"), "path: {path}");
    assert_eq!(resp.usage.input_tokens, 12);
}

// ---------------- streaming: chunked raw-byte mock server ----------------

/// A mock server that writes raw byte chunks with a delay between
/// them (and no content-length: the body ends when the connection
/// closes). Records the instant each chunk was written, so tests
/// can prove the client consumed early chunks before later ones
/// were even sent.
struct ChunkedServer {
    base_url: String,
    sent_at: Arc<Mutex<Vec<std::time::Instant>>>,
}

async fn chunked_server(content_type: &str, chunks: Vec<Vec<u8>>, delay_ms: u64) -> ChunkedServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sent_at: Arc<Mutex<Vec<std::time::Instant>>> = Arc::new(Mutex::new(Vec::new()));
    let sent = sent_at.clone();
    let content_type = content_type.to_string();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => return,
            };
            let chunks = chunks.clone();
            let sent = sent.clone();
            let content_type = content_type.clone();
            tokio::spawn(async move {
                // Drain the request (headers + body) before replying.
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = find(&buf, b"\r\n\r\n") {
                        let header_text = String::from_utf8_lossy(&buf[..pos]).to_string();
                        let content_length: usize = header_text
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    v.trim().parse().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + content_length {
                            break;
                        }
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\nconnection: close\r\n\r\n"
                );
                if socket.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for (i, c) in chunks.iter().enumerate() {
                    if socket.write_all(c).await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                    sent.lock().unwrap().push(std::time::Instant::now());
                    if i + 1 < chunks.len() && delay_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    }
                }
                let _ = socket.shutdown().await;
            });
        }
    });
    ChunkedServer {
        base_url: format!("http://{addr}"),
        sent_at,
    }
}

struct TimedSink(Vec<(std::time::Instant, StreamEvent)>);

#[async_trait::async_trait]
impl StreamSink for TimedSink {
    async fn on_event(&mut self, event: StreamEvent) {
        self.0.push((std::time::Instant::now(), event));
    }
}

impl TimedSink {
    fn text(&self) -> String {
        self.0
            .iter()
            .filter_map(|(_, e)| match e {
                StreamEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }
    fn first_text_at(&self) -> Option<std::time::Instant> {
        self.0
            .iter()
            .find(|(_, e)| matches!(e, StreamEvent::TextDelta(_)))
            .map(|(t, _)| *t)
    }
}

fn bedrock_provider(base_url: &str) -> open_agent_harness::providers::bedrock::BedrockProvider {
    open_agent_harness::providers::bedrock::BedrockProvider {
        id: "bedrock".to_string(),
        client: reqwest::Client::new(),
        base_url: base_url.to_string(),
        region: "us-east-1".to_string(),
        credentials: ResolvedCredentials::ApiKey("fake-bedrock-key".to_string()),
    }
}

#[tokio::test]
async fn bedrock_streaming_matches_non_streaming() {
    use open_agent_harness::provider::Provider as _;
    use open_agent_harness::providers::bedrock::encode_event_frame;
    // The event sequence for: text "Hello", end_turn, usage 7/3.
    let payloads: Vec<(&str, Value)> = vec![
        ("messageStart", json!({"role": "assistant"})),
        ("contentBlockStart", json!({"contentBlockIndex": 0, "start": {}})),
        ("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "Hel"}})),
        ("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"text": "lo"}})),
        ("contentBlockStop", json!({"contentBlockIndex": 0})),
        ("messageStop", json!({"stopReason": "end_turn"})),
        ("metadata", json!({"usage": {"inputTokens": 7, "outputTokens": 3}, "metrics": {"latencyMs": 5}})),
    ];
    let mut bytes = Vec::new();
    for (t, p) in &payloads {
        bytes.extend_from_slice(&encode_event_frame(t, p.to_string().as_bytes()));
    }
    // Split the byte stream at awkward boundaries (mid-prelude,
    // mid-frame) and delay between chunks: the parser must cope,
    // and the first delta must reach the sink before the last
    // chunk is even written.
    let cut1 = 5;
    let cut2 = bytes.len() / 2;
    let chunks = vec![
        bytes[..cut1].to_vec(),
        bytes[cut1..cut2].to_vec(),
        bytes[cut2..].to_vec(),
    ];
    let server = chunked_server("application/vnd.amazon.event-stream", chunks, 200).await;
    let provider = bedrock_provider(&server.base_url);
    let req = ChatRequest::new("anthropic.claude-test", vec![Message::user_text("hi")]);
    let mut sink = TimedSink(Vec::new());
    let resp = provider.chat_stream(&req, &mut sink).await.unwrap();
    assert_eq!(sink.text(), "Hello");
    let sent = server.sent_at.lock().unwrap();
    assert_eq!(sent.len(), 3);
    let first_delta = sink.first_text_at().unwrap();
    assert!(
        first_delta < sent[2],
        "first text delta must arrive before the final chunk is sent"
    );
    drop(sent);
    assert_eq!(resp.message.text(), "Hello");
    assert_eq!(resp.usage.input_tokens, 7);
    assert_eq!(resp.usage.output_tokens, 3);
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    // The same logical response over the JSON API must assemble
    // to exactly the same message, usage, and stop reason.
    let handler: Handler = Arc::new(|_m, _p, _b| {
        (
            "application/json".to_string(),
            json!({
                "output": {"message": {"role": "assistant", "content": [{"text": "Hello"}]}},
                "stopReason": "end_turn",
                "usage": {"inputTokens": 7, "outputTokens": 3}
            })
            .to_string(),
        )
    });
    let json_server = mock_server(handler).await;
    let provider2 = bedrock_provider(&json_server.base_url);
    let plain = provider2.chat(&req).await.unwrap();
    assert_eq!(resp.message, plain.message);
    assert_eq!(resp.usage, plain.usage);
    assert_eq!(resp.stop_reason, plain.stop_reason);
}

#[tokio::test]
async fn bedrock_streaming_assembles_tool_calls() {
    use open_agent_harness::provider::Provider as _;
    use open_agent_harness::providers::bedrock::encode_event_frame;
    let payloads: Vec<(&str, Value)> = vec![
        ("messageStart", json!({"role": "assistant"})),
        (
            "contentBlockStart",
            json!({"contentBlockIndex": 0, "start": {"toolUse": {"toolUseId": "tu1", "name": "bash"}}}),
        ),
        (
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"toolUse": {"input": "{\"argv\":"}}}),
        ),
        (
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"toolUse": {"input": " [\"ls\"]}"}}}),
        ),
        ("contentBlockStop", json!({"contentBlockIndex": 0})),
        ("messageStop", json!({"stopReason": "tool_use"})),
        ("metadata", json!({"usage": {"inputTokens": 9, "outputTokens": 4}})),
    ];
    let mut bytes = Vec::new();
    for (t, p) in &payloads {
        bytes.extend_from_slice(&encode_event_frame(t, p.to_string().as_bytes()));
    }
    let server = chunked_server(
        "application/vnd.amazon.event-stream",
        vec![bytes],
        0,
    )
    .await;
    let provider = bedrock_provider(&server.base_url);
    let req = ChatRequest::new("anthropic.claude-test", vec![Message::user_text("hi")]);
    let mut sink = TimedSink(Vec::new());
    let resp = provider.chat_stream(&req, &mut sink).await.unwrap();
    let calls = resp.message.tool_uses();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "tu1");
    assert_eq!(calls[0].1, "bash");
    assert_eq!(calls[0].2, json!({"argv": ["ls"]}));
    assert_eq!(resp.stop_reason, StopReason::ToolUse);
    assert_eq!(resp.usage.input_tokens, 9);
    assert!(sink
        .0
        .iter()
        .any(|(_, e)| matches!(e, StreamEvent::ToolUseStart { name, .. } if name == "bash")));
}

#[tokio::test]
async fn responses_streaming_matches_non_streaming() {
    use open_agent_harness::provider::Provider as _;
    let completed = json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": "Hello"}]},
            {"type": "function_call", "call_id": "fc1", "name": "bash",
             "arguments": "{\"command\": \"pwd\"}"}
        ],
        "usage": {"input_tokens": 40, "output_tokens": 9}
    });
    let events: Vec<Value> = vec![
        json!({"type": "response.output_text.delta", "item_id": "msg1", "output_index": 0, "delta": "Hel"}),
        json!({"type": "response.output_text.delta", "item_id": "msg1", "output_index": 0, "delta": "lo"}),
        json!({"type": "response.output_item.added", "output_index": 1,
               "item": {"type": "function_call", "call_id": "fc1", "name": "bash", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 1, "delta": "{\"command\": \"pwd\"}"}),
        json!({"type": "response.output_item.done", "output_index": 1,
               "item": {"type": "function_call", "call_id": "fc1", "name": "bash", "arguments": "{\"command\": \"pwd\"}"}}),
        json!({"type": "response.completed", "response": completed}),
    ];
    let mut sse = String::new();
    for e in &events {
        sse.push_str(&format!("data: {e}\n\n"));
    }
    // Two chunks, split mid-event, delayed: deltas must be consumed
    // incrementally, not after the whole body lands.
    let bytes = sse.into_bytes();
    let cut = bytes.len() / 3;
    let chunks = vec![bytes[..cut].to_vec(), bytes[cut..].to_vec()];
    let server = chunked_server("text/event-stream", chunks, 200).await;
    let provider = build_provider("openai-responses", &cfg(&server.base_url), &resolved_key()).unwrap();
    assert!(provider.supports_streaming());
    let req = ChatRequest::new("gpt-5", vec![Message::user_text("hi")]);
    let mut sink = TimedSink(Vec::new());
    let resp = provider.chat_stream(&req, &mut sink).await.unwrap();
    assert_eq!(sink.text(), "Hello");
    let sent = server.sent_at.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(
        sink.first_text_at().unwrap() < sent[1],
        "first text delta must arrive before the final chunk is sent"
    );
    drop(sent);
    assert_eq!(resp.message.text(), "Hello");
    let calls = resp.message.tool_uses();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "bash");
    assert_eq!(resp.usage.input_tokens, 40);
    assert_eq!(resp.stop_reason, StopReason::ToolUse);

    // Equality with the non-streaming parse of the same object.
    let handler: Handler = Arc::new(move |_m, _p, _b| {
        ("application/json".to_string(), completed.to_string())
    });
    let json_server = mock_server(handler).await;
    let provider2 = build_provider("openai-responses", &cfg(&json_server.base_url), &resolved_key()).unwrap();
    let plain = provider2.chat(&req).await.unwrap();
    assert_eq!(resp.message, plain.message);
    assert_eq!(resp.usage, plain.usage);
    assert_eq!(resp.stop_reason, plain.stop_reason);
}

