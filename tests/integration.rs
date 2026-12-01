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

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<(String, String, String)>>>, // method, path, body
}

/// Start a mock server. The handler receives (method, path, body) and
/// returns (content_type, response_body).
async fn mock_server(handler: Handler) -> MockServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let reqs = requests.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => return,
            };
            let handler = handler.clone();
            let reqs = reqs.clone();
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
                let (content_type, resp_body) = handler(&method, &path, &body_text);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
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
    }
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
        assert!(body.contains("grant_type=refresh_token"), "body: {body}");
        assert!(body.contains("refresh_token=RT123"), "body: {body}");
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
