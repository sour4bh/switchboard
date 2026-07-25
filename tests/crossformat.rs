//! Phase B integration: cross-format ingress/egress through the real proxy.
//!
//! The load-bearing assertion in this file is the *negative* one: an identity
//! pair (client format == upstream format) must reach the upstream byte-for-byte
//! identical to what the client sent. Everything else in switchboard depends on
//! that — prompt caching, provider-specific fields, and the "we proxy, we don't
//! modify" contract.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use bytes::Bytes;
use http::HeaderValue;
use parking_lot::Mutex;
use serde_json::{Value, json};

use switchboard::config::{Config, Glob, LogsCfg, Route, Rule, WarmingCfg, WireFormat};
use switchboard::eventlog::spawn_event_writer;
use switchboard::proxy;
use switchboard::state::AppState;

#[derive(Clone)]
struct Captured {
    path: String,
    /// Exact request bytes, for the byte-identity assertion.
    raw: Vec<u8>,
    headers: http::HeaderMap,
}

#[derive(Clone)]
struct Mock {
    log: Arc<Mutex<Vec<Captured>>>,
    /// Frames the mock streams back, in order.
    frames: Arc<Vec<String>>,
    content_type: &'static str,
}

async fn mock_handler(State(mock): State<Mock>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let raw = axum::body::to_bytes(body, 1 << 22).await.unwrap();
    mock.log.lock().push(Captured {
        path: parts.uri.path().to_string(),
        raw: raw.to_vec(),
        headers: parts.headers.clone(),
    });

    let frames = mock.frames.clone();
    let stream = futures::stream::unfold(0usize, move |i| {
        let frames = frames.clone();
        async move {
            if i >= frames.len() {
                return None;
            }
            Some((
                Ok::<Bytes, std::io::Error>(Bytes::from(frames[i].clone())),
                i + 1,
            ))
        }
    });
    let mut resp = Response::new(Body::from_stream(stream));
    resp.headers_mut()
        .insert("content-type", HeaderValue::from_static(mock.content_type));
    resp
}

async fn spawn_mock(frames: Vec<String>, content_type: &'static str) -> (SocketAddr, Mock) {
    let mock = Mock {
        log: Arc::new(Mutex::new(Vec::new())),
        frames: Arc::new(frames),
        content_type,
    };
    let router = Router::new()
        .fallback(mock_handler)
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, mock)
}

/// switchboard with one route in `format`, catching all models.
async fn spawn_switchboard(upstream: SocketAddr, format: WireFormat) -> SocketAddr {
    let tmp = std::env::temp_dir();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let mut routes = BTreeMap::new();
    routes.insert(
        "up".to_string(),
        Route {
            base_url: format!("http://{upstream}"),
            format,
            ..Default::default()
        },
    );
    let cfg = Config {
        listen: addr,
        routes,
        rules: vec![Rule {
            pattern: Glob::new("*"),
            route: "up".to_string(),
        }],
        warming: WarmingCfg {
            enabled: false,
            idle_threshold_sec: 270.0,
            warm_interval_sec: 270.0,
            max_cycles: Some(4),
            subagent_active_window_sec: 540.0,
            poll_interval_sec: 5.0,
        },
        logs: LogsCfg {
            dir: tmp,
            summary_flush_interval_sec: 15.0,
            session_idle_timeout_sec: 1800.0,
        },
    };
    let (writer, _join) = spawn_event_writer(std::env::temp_dir());
    let app = AppState::new(cfg, writer).unwrap();
    let router = proxy::router(app);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

async fn post(addr: SocketAddr, path: &str, body: &str) -> (u16, String) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}{path}"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap())
}

fn anthropic_frames() -> Vec<String> {
    vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":9,\"cache_read_input_tokens\":80,\"cache_creation_input_tokens\":0}}}\n\n".into(),
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n".into(),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".into(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n".into(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".into(),
    ]
}

fn openai_chat_frames() -> Vec<String> {
    vec![
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n".into(),
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n".into(),
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"Read\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n".into(),
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"/x\\\"}\"}}]},\"finish_reason\":null}]}\n\n".into(),
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".into(),
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[],\"usage\":{\"prompt_tokens\":90,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":80}}}\n\n".into(),
        "data: [DONE]\n\n".into(),
    ]
}

// ---- The invariant: identity pairs are byte-verbatim -----------------------

#[tokio::test]
async fn identity_pair_forwards_request_bytes_unmodified() {
    let (mock, log) = spawn_mock(anthropic_frames(), "text/event-stream").await;
    let sb = spawn_switchboard(mock, WireFormat::Anthropic).await;

    // A body with provider-specific fields switchboard's IR does NOT model:
    // cache_control breakpoints, a server tool, container reuse, and a beta flag.
    // All of it must arrive untouched, in the original key order.
    let body = r#"{"model":"claude-sonnet-5","max_tokens":1024,"system":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"web_search_20260209","name":"web_search"}],"container":"ctr_x","stream":true}"#;
    let (status, _) = post(sb, "/v1/messages", body).await;
    assert_eq!(status, 200);

    let captured = log.log.lock().clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/messages");
    assert_eq!(
        std::str::from_utf8(&captured[0].raw).unwrap(),
        body,
        "identity-pair requests must reach the upstream byte-for-byte"
    );
}

#[tokio::test]
async fn identity_pair_forwards_response_bytes_unmodified() {
    let frames = anthropic_frames();
    let expected: String = frames.concat();
    let (mock, _log) = spawn_mock(frames, "text/event-stream").await;
    let sb = spawn_switchboard(mock, WireFormat::Anthropic).await;

    let (_, text) = post(
        sb,
        "/v1/messages",
        r#"{"model":"claude-sonnet-5","stream":true}"#,
    )
    .await;
    assert_eq!(
        text, expected,
        "identity-pair responses must reach the client byte-for-byte"
    );
}

// ---- Claude Code (anthropic ingress) against an OpenAI-format upstream -----

#[tokio::test]
async fn anthropic_ingress_to_openai_chat_upstream() {
    let (mock, log) = spawn_mock(openai_chat_frames(), "text/event-stream").await;
    let sb = spawn_switchboard(mock, WireFormat::OpenaiChat).await;

    let body = json!({
        "model": "claude-sonnet-5",
        "max_tokens": 512,
        "system": "be terse",
        "messages": [{"role": "user", "content": "read /x"}],
        "tools": [{"name": "Read", "description": "read a file",
                   "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}],
        "stream": true,
    });
    let (status, text) = post(sb, "/v1/messages", &body.to_string()).await;
    assert_eq!(status, 200);

    // Request reached the OpenAI endpoint in OpenAI shape.
    let captured = log.log.lock().clone();
    assert_eq!(captured[0].path, "/v1/chat/completions");
    let sent: Value = serde_json::from_slice(&captured[0].raw).unwrap();
    assert_eq!(sent["messages"][0]["role"], "system");
    assert_eq!(sent["messages"][0]["content"], "be terse");
    assert_eq!(sent["tools"][0]["type"], "function");
    assert_eq!(sent["tools"][0]["function"]["name"], "Read");
    // Usage must be requested or switchboard would observe nothing.
    assert_eq!(sent["stream_options"]["include_usage"], json!(true));

    // Response came back as Anthropic SSE, tool call included.
    assert!(text.contains("event: message_start"));
    assert!(text.contains("\"text_delta\""));
    assert!(text.contains("Hello"));
    assert!(text.contains("\"type\":\"tool_use\""));
    assert!(text.contains("\"name\":\"Read\""));
    assert!(text.contains("input_json_delta"));
    assert!(text.contains("\"stop_reason\":\"tool_use\""));
    assert!(text.contains("event: message_stop"));
    // An Anthropic client must never see OpenAI's terminator.
    assert!(!text.contains("[DONE]"));
}

// ---- Other harnesses (OpenAI ingress) against an Anthropic upstream --------

#[tokio::test]
async fn openai_chat_ingress_to_anthropic_upstream() {
    let (mock, log) = spawn_mock(anthropic_frames(), "text/event-stream").await;
    let sb = spawn_switchboard(mock, WireFormat::Anthropic).await;

    let body = json!({
        "model": "gpt-5",
        "messages": [
            {"role": "system", "content": "be terse"},
            {"role": "user", "content": "hello"},
        ],
        "max_completion_tokens": 256,
        "stream": true,
    });
    let (status, text) = post(sb, "/v1/chat/completions", &body.to_string()).await;
    assert_eq!(status, 200);

    // Request reached the Anthropic endpoint in Anthropic shape.
    let captured = log.log.lock().clone();
    assert_eq!(captured[0].path, "/v1/messages");
    let sent: Value = serde_json::from_slice(&captured[0].raw).unwrap();
    assert_eq!(sent["system"], "be terse");
    assert_eq!(sent["max_tokens"], 256);
    assert_eq!(sent["messages"][0]["role"], "user");

    // Response came back as OpenAI chunks with the required terminator.
    assert!(text.contains("chat.completion.chunk"));
    assert!(text.contains("Hello"));
    assert!(text.contains("\"finish_reason\":\"stop\""));
    assert!(text.contains("\"prompt_tokens\":89")); // 9 uncached + 80 cached
    assert!(text.trim_end().ends_with("data: [DONE]"));
}

#[tokio::test]
async fn openai_responses_ingress_to_anthropic_upstream() {
    let (mock, log) = spawn_mock(anthropic_frames(), "text/event-stream").await;
    let sb = spawn_switchboard(mock, WireFormat::Anthropic).await;

    // Codex CLI's shape: instructions + typed input items.
    let body = json!({
        "model": "gpt-5",
        "instructions": "you are codex",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
        ],
        "tools": [{"type": "function", "name": "shell", "description": "run",
                   "parameters": {"type": "object"}}],
        "max_output_tokens": 300,
        "stream": true,
    });
    let (status, text) = post(sb, "/v1/responses", &body.to_string()).await;
    assert_eq!(status, 200);

    let captured = log.log.lock().clone();
    assert_eq!(captured[0].path, "/v1/messages");
    let sent: Value = serde_json::from_slice(&captured[0].raw).unwrap();
    assert_eq!(sent["system"], "you are codex");
    assert_eq!(sent["max_tokens"], 300);
    assert_eq!(sent["tools"][0]["name"], "shell");
    assert_eq!(sent["tools"][0]["input_schema"], json!({"type": "object"}));

    // Response came back as Responses typed events.
    assert!(text.contains("event: response.created"));
    assert!(text.contains("event: response.output_text.delta"));
    assert!(text.contains("Hello"));
    assert!(text.contains("event: response.completed"));
}

// ---- Non-streaming and error paths ----------------------------------------

#[tokio::test]
async fn non_streaming_translation_returns_one_json_body() {
    let upstream = vec![r#"{"id":"chatcmpl-9","object":"chat.completion","model":"gpt-5","choices":[{"index":0,"message":{"role":"assistant","content":"Sure"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":2}}"#.to_string()];
    let (mock, _log) = spawn_mock(upstream, "application/json").await;
    let sb = spawn_switchboard(mock, WireFormat::OpenaiChat).await;

    let (status, text) = post(
        sb,
        "/v1/messages",
        r#"{"model":"claude-sonnet-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");
    assert_eq!(body["content"][0]["text"], "Sure");
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["usage"]["output_tokens"], 2);
}

#[tokio::test]
async fn upstream_error_body_passes_through_untranslated() {
    // A 429 body is an error envelope, not a chat response: pushing it through a
    // translator would yield an empty success. It must pass through with its
    // status intact so the client's own retry logic sees the real signal.
    let router = Router::new().fallback(|| async {
        (
            http::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#,
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let sb = spawn_switchboard(mock, WireFormat::OpenaiChat).await;
    let (status, text) = post(
        sb,
        "/v1/messages",
        r#"{"model":"claude-sonnet-5","messages":[]}"#,
    )
    .await;
    assert_eq!(status, 429);
    assert!(text.contains("slow down"));
}

#[tokio::test]
async fn count_tokens_is_never_translated() {
    // Not a chat endpoint: it must pass through to the same path even when the
    // route's format differs from the Anthropic surface it came in on.
    let (mock, log) = spawn_mock(vec!["{\"input_tokens\":5}".into()], "application/json").await;
    let sb = spawn_switchboard(mock, WireFormat::OpenaiChat).await;

    let body = r#"{"model":"claude-sonnet-5","messages":[{"role":"user","content":"x"}]}"#;
    let (status, text) = post(sb, "/v1/messages/count_tokens", body).await;
    assert_eq!(status, 200);
    assert_eq!(text, "{\"input_tokens\":5}");

    let captured = log.log.lock().clone();
    assert_eq!(captured[0].path, "/v1/messages/count_tokens");
    assert_eq!(std::str::from_utf8(&captured[0].raw).unwrap(), body);
}

#[tokio::test]
async fn models_endpoint_lists_routable_models() {
    let (mock, _log) = spawn_mock(vec![], "application/json").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let mut routes = BTreeMap::new();
    routes.insert(
        "anthropic".to_string(),
        Route {
            base_url: format!("http://{mock}"),
            ..Default::default()
        },
    );
    routes.insert(
        "nim".to_string(),
        Route {
            base_url: format!("http://{mock}"),
            format: WireFormat::OpenaiChat,
            models: [("claude-sonnet-5".to_string(), "gpt-5".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    let cfg = Config {
        listen: addr,
        routes,
        rules: vec![
            Rule {
                pattern: Glob::new("claude-opus-5"),
                route: "anthropic".to_string(),
            },
            Rule {
                pattern: Glob::new("*"),
                route: "nim".to_string(),
            },
        ],
        warming: WarmingCfg {
            enabled: false,
            idle_threshold_sec: 270.0,
            warm_interval_sec: 270.0,
            max_cycles: Some(4),
            subagent_active_window_sec: 540.0,
            poll_interval_sec: 5.0,
        },
        logs: LogsCfg {
            dir: std::env::temp_dir(),
            summary_flush_interval_sec: 15.0,
            session_idle_timeout_sec: 1800.0,
        },
    };
    let (writer, _join) = spawn_event_writer(std::env::temp_dir());
    let app = AppState::new(cfg, writer).unwrap();
    let router = proxy::router(app);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let body: Value = reqwest::get(format!("http://{addr}/v1/models"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["object"], "list");
    let ids: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    // The literal rule pattern and the alias key, not the '*' wildcard.
    assert!(ids.contains(&"claude-opus-5"));
    assert!(ids.contains(&"claude-sonnet-5"));
    assert!(!ids.iter().any(|i| i.contains('*')));
    // Each model reports the route that would serve it.
    let owned: BTreeMap<&str, &str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["id"].as_str().unwrap(), m["owned_by"].as_str().unwrap()))
        .collect();
    assert_eq!(owned["claude-opus-5"], "anthropic");
    assert_eq!(owned["claude-sonnet-5"], "nim");
}

// ---- Credential hygiene across providers -----------------------------------

#[tokio::test]
async fn crossing_formats_does_not_leak_the_source_provider_credential() {
    // A Claude Code client sends its Anthropic key as x-api-key. When the route
    // points at a different provider, forwarding that key would hand the user's
    // Anthropic credential to a third party.
    let (mock, log) = spawn_mock(openai_chat_frames(), "text/event-stream").await;
    let sb = spawn_switchboard(mock, WireFormat::OpenaiChat).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{sb}/v1/messages"))
        .header("x-api-key", "sk-ant-SECRET")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("authorization", "Bearer generic-token")
        .body(r#"{"model":"claude-sonnet-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}],"stream":true}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.unwrap();

    let captured = log.log.lock().clone();
    let sent = &captured[0].headers;
    assert!(
        sent.get("x-api-key").is_none(),
        "the Anthropic API key must not reach a non-Anthropic upstream"
    );
    assert!(sent.get("anthropic-version").is_none());
    assert!(sent.get("anthropic-beta").is_none());
    // The generic Bearer channel survives — it is how a cross-provider
    // credential is supplied.
    assert_eq!(sent.get("authorization").unwrap(), "Bearer generic-token");
}

#[tokio::test]
async fn identity_pair_keeps_every_provider_header() {
    // The same headers must pass through untouched when no translation happens —
    // stripping them would break Anthropic auth and beta features.
    let (mock, log) = spawn_mock(anthropic_frames(), "text/event-stream").await;
    let sb = spawn_switchboard(mock, WireFormat::Anthropic).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{sb}/v1/messages"))
        .header("x-api-key", "sk-ant-SECRET")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "oauth-2025-04-20")
        .body(r#"{"model":"claude-sonnet-5","stream":true}"#)
        .send()
        .await
        .unwrap();
    let _ = resp.text().await.unwrap();

    let captured = log.log.lock().clone();
    let sent = &captured[0].headers;
    assert_eq!(sent.get("x-api-key").unwrap(), "sk-ant-SECRET");
    assert_eq!(sent.get("anthropic-version").unwrap(), "2023-06-01");
    assert_eq!(sent.get("anthropic-beta").unwrap(), "oauth-2025-04-20");
}
