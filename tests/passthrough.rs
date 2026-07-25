//! M2 integration: switchboard as a blind streaming passthrough proxy.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use bytes::Bytes;
use futures::StreamExt;
use http::HeaderValue;
use http::header::HeaderMap;
use parking_lot::Mutex;

use switchboard::config::{Config, Glob, LogsCfg, Route, Rule, WarmingCfg};
use switchboard::eventlog::spawn_event_writer;
use switchboard::proxy;
use switchboard::state::AppState;

#[derive(Clone)]
struct Captured {
    method: String,
    target: String,
    headers: HeaderMap,
}

type Log = Arc<Mutex<Vec<Captured>>>;

/// A mock upstream that records each request and streams three SSE frames
/// spaced `GAP` apart, so a buffering proxy is distinguishable from a streaming one.
const GAP: Duration = Duration::from_millis(150);

async fn mock_handler(State(log): State<Log>, req: Request) -> Response {
    let (parts, _body) = req.into_parts();
    log.lock().push(Captured {
        method: parts.method.to_string(),
        target: parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_default(),
        headers: parts.headers.clone(),
    });

    let chunks: Vec<&'static str> = vec![
        "event: message_start\ndata: {\"n\":1}\n\n",
        "event: ping\ndata: {}\n\n",
        "event: message_stop\ndata: {\"n\":3}\n\n",
    ];
    let stream = futures::stream::unfold(0usize, move |i| {
        let chunks = chunks.clone();
        async move {
            if i >= chunks.len() {
                return None;
            }
            if i > 0 {
                tokio::time::sleep(GAP).await;
            }
            Some((
                Ok::<Bytes, std::io::Error>(Bytes::from_static(chunks[i].as_bytes())),
                i + 1,
            ))
        }
    });

    let mut resp = Response::new(Body::from_stream(stream));
    resp.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("text/event-stream"),
    );
    // A hop-by-hop header the proxy MUST strip before returning to the client.
    resp.headers_mut()
        .insert("connection", HeaderValue::from_static("keep-alive"));
    resp
}

async fn spawn_mock() -> (SocketAddr, Log) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new().fallback(mock_handler).with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, log)
}

fn test_config(upstream_base: &str, listen: SocketAddr) -> Config {
    let mut routes = BTreeMap::new();
    routes.insert(
        "up".to_string(),
        Route {
            base_url: upstream_base.trim_end_matches('/').to_string(),
            warm: false,
            ..Default::default()
        },
    );
    Config {
        listen,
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
            dir: std::env::temp_dir(),
            summary_flush_interval_sec: 15.0,
            session_idle_timeout_sec: 1800.0,
        },
    }
}

async fn spawn_switchboard(upstream_base: String) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = test_config(&upstream_base, addr);
    let (writer, _join) = spawn_event_writer(std::env::temp_dir());
    let app = AppState::new(cfg, writer).unwrap();
    let router = proxy::router(app);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

#[tokio::test]
async fn streams_without_buffering_and_scrubs_headers() {
    let (mock_addr, log) = spawn_mock().await;
    let sb_addr = spawn_switchboard(format!("http://{mock_addr}")).await;

    let client = reqwest::Client::new();
    let start = Instant::now();
    let resp = client
        .post(format!("http://{sb_addr}/v1/messages?beta=true"))
        .header("x-api-key", "sk-secret")
        .header("x-echo", "hello")
        .body(r#"{"model":"claude-sonnet-5"}"#)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    // Response header hygiene: content-type preserved, hop-by-hop stripped.
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    assert!(resp.headers().get("connection").is_none());

    // Read the stream, recording when each chunk arrives.
    let mut stream = resp.bytes_stream();
    let mut arrivals: Vec<Duration> = Vec::new();
    let mut body = Vec::new();
    while let Some(item) = stream.next().await {
        let chunk = item.unwrap();
        arrivals.push(start.elapsed());
        body.extend_from_slice(&chunk);
    }

    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("message_start"));
    assert!(text.contains("message_stop"));

    // Non-buffering proof: the first byte arrives well before the upstream has
    // finished producing the body (2 * GAP = 300ms), and arrivals are spread out.
    let first = *arrivals.first().unwrap();
    let last = *arrivals.last().unwrap();
    assert!(
        first < GAP,
        "first chunk should arrive promptly (before one GAP), got {first:?}"
    );
    assert!(
        last - first >= GAP,
        "chunk arrivals should be spread over time, got spread {:?}",
        last - first
    );

    // Request header hygiene at the upstream.
    let captured = log.lock().clone();
    assert_eq!(captured.len(), 1);
    let req = &captured[0];
    assert_eq!(req.method, "POST");
    // Query string preserved verbatim.
    assert_eq!(req.target, "/v1/messages?beta=true");
    // Auth + arbitrary headers forwarded unchanged.
    assert_eq!(req.headers.get("x-api-key").unwrap(), "sk-secret");
    assert_eq!(req.headers.get("x-echo").unwrap(), "hello");
    // Host rewritten to the upstream (not switchboard's listen addr).
    assert_eq!(req.headers.get("host").unwrap(), &mock_addr.to_string());
}

#[tokio::test]
async fn unreachable_upstream_yields_502_json() {
    // Port 1 on loopback: connection refused.
    let sb_addr = spawn_switchboard("http://127.0.0.1:1".to_string()).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{sb_addr}/v1/messages"))
        .body(r#"{"model":"claude-sonnet-5"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["type"], "error");
    assert_eq!(json["error"]["type"], "api_error");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upstream")
    );
}
