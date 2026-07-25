//! M6 integration: the warm request is shaped correctly and sent directly to the
//! route's upstream with replayed auth headers; and the live warmer task actually
//! fires a warm when the main lineage is idle with an active subagent.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::any;
use bytes::Bytes;
use http::header::{HeaderMap, HeaderValue};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;

use switchboard::config::{Config, Glob, LogsCfg, Route, Rule, WarmingCfg};
use switchboard::eventlog::{EventWriterHandle, spawn_event_writer};
use switchboard::proxy;
use switchboard::state::AppState;
use switchboard::warmer::{WarmJob, send_warm};

#[derive(Default, Clone)]
struct Captured {
    target: String,
    headers: HeaderMap,
    body: Value,
}

type Slot = Arc<Mutex<Option<Captured>>>;

async fn mock_handler(State(slot): State<Slot>, req: Request) -> Json<Value> {
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    *slot.lock() = Some(Captured {
        target: parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_default(),
        headers: parts.headers.clone(),
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    });
    // Respond with a non-streaming Message body carrying usage.
    Json(json!({
        "id": "m",
        "type": "message",
        "usage": {
            "input_tokens": 3,
            "cache_read_input_tokens": 4096,
            "cache_creation_input_tokens": 0,
            "output_tokens": 1
        }
    }))
}

async fn spawn_mock() -> (SocketAddr, Slot) {
    let slot: Slot = Arc::new(Mutex::new(None));
    let router = Router::new()
        .route("/{*rest}", any(mock_handler))
        .with_state(slot.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, slot)
}

#[tokio::test]
async fn warm_request_is_shaped_and_sent_direct_with_replayed_headers() {
    let (mock, slot) = spawn_mock().await;

    // Captured auth headers as they'd be stored on the main lineage: host and
    // content-length already stripped at capture; auth + content-type present.
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", HeaderValue::from_static("sk-live"));
    headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("oauth-2025-04-20"),
    );
    headers.insert("content-type", HeaderValue::from_static("application/json"));

    let job = WarmJob {
        lineage: switchboard::lineage::LineageId::empty(),
        auth: switchboard::config::AuthMode::Passthrough,
        body: json!({
            "model": "claude-sonnet-5",
            "max_tokens": 1,
            "stream": false,
            "system": "prefix",
            "tools": [{"name": "Read"}],
            "messages": [{"role": "user", "content": "hi"}]
        }),
        headers,
        base_url: format!("http://{mock}"),
        cycle: 1,
        idle_for_sec: 42.0,
    };

    let client = reqwest::Client::new();
    let usage = send_warm(&client, &job).await.unwrap();

    // Usage parsed from the warm response.
    assert_eq!(usage.cache_read, 4096);

    let captured = slot.lock().clone().expect("mock received the warm request");
    // Sent directly to the upstream's /v1/messages.
    assert_eq!(captured.target, "/v1/messages");
    // Body shape preserved; generation neutralized.
    assert_eq!(captured.body["max_tokens"], 1);
    assert_eq!(captured.body["stream"], false);
    assert_eq!(captured.body["system"], "prefix");
    assert_eq!(captured.body["tools"], json!([{"name": "Read"}]));
    // Auth headers replayed.
    assert_eq!(captured.headers.get("x-api-key").unwrap(), "sk-live");
    assert_eq!(
        captured.headers.get("anthropic-beta").unwrap(),
        "oauth-2025-04-20"
    );
    // Identity encoding forced so the JSON response parses.
    assert_eq!(captured.headers.get("accept-encoding").unwrap(), "identity");
}

// ---- End-to-end: the live warmer task fires ----

#[derive(Clone)]
struct E2eState {
    warms: Arc<Mutex<Vec<Value>>>,
}

async fn e2e_mock_handler(State(st): State<E2eState>, req: Request) -> Response {
    let (_parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);

    // A warm request: max_tokens == 1 and not streaming.
    if v.get("max_tokens") == Some(&json!(1)) {
        st.warms.lock().push(v.clone());
        return Json(json!({
            "type": "message",
            "usage": {"input_tokens": 1, "cache_read_input_tokens": 5000, "cache_creation_input_tokens": 0, "output_tokens": 1}
        }))
        .into_response();
    }
    // The subagent request: hold open forever so it stays in flight.
    if v.get("system") == Some(&json!("subagent-hold")) {
        futures::future::pending::<()>().await;
        unreachable!();
    }
    // The main request: quick SSE with usage so the main lineage goes idle.
    let frames: Vec<&'static str> = vec![
        "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":9,\"cache_read_input_tokens\":80,\"cache_creation_input_tokens\":0}}}\n\n",
        "event: message_delta\ndata: {\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\ndata: {}\n\n",
    ];
    let stream = futures::stream::unfold(0usize, move |i| {
        let frames = frames.clone();
        async move {
            if i >= frames.len() {
                return None;
            }
            Some((
                Ok::<Bytes, std::io::Error>(Bytes::from_static(frames[i].as_bytes())),
                i + 1,
            ))
        }
    });
    let mut resp = Response::new(Body::from_stream(stream));
    resp.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("text/event-stream"),
    );
    resp
}

use axum::response::IntoResponse;

async fn spawn_e2e_mock() -> (SocketAddr, E2eState) {
    let st = E2eState {
        warms: Arc::new(Mutex::new(Vec::new())),
    };
    let router = Router::new()
        .fallback(e2e_mock_handler)
        .with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, st)
}

struct Sb {
    addr: SocketAddr,
    writer: EventWriterHandle,
    logs: PathBuf,
    _tmp: TempDir,
}

async fn spawn_switchboard_warm(upstream: SocketAddr) -> Sb {
    let tmp = tempfile::tempdir().unwrap();
    let logs = tmp.path().to_path_buf();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let mut routes = BTreeMap::new();
    routes.insert(
        "anthropic".to_string(),
        Route {
            base_url: format!("http://{upstream}"),
            warm: true,
            ..Default::default()
        },
    );
    let cfg = Config {
        listen: addr,
        routes,
        rules: vec![Rule {
            pattern: Glob::new("*"),
            route: "anthropic".to_string(),
        }],
        // Zero thresholds + a fast poll so the warmer fires immediately instead
        // of after the production 270s idle window.
        warming: WarmingCfg {
            enabled: true,
            idle_threshold_sec: 0.0,
            warm_interval_sec: 0.0,
            max_cycles: Some(2),
            subagent_active_window_sec: 999.0,
            poll_interval_sec: 0.05,
        },
        logs: LogsCfg {
            dir: logs.clone(),
            ..Default::default()
        },
        ..Default::default()
    };
    let (writer, _join) = spawn_event_writer(logs.clone());
    let app = AppState::new(cfg, writer.clone()).unwrap();
    tokio::spawn(switchboard::warmer::run(app.clone()));
    let router = proxy::router(app);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Sb {
        addr,
        writer,
        logs,
        _tmp: tmp,
    }
}

fn observed_body(session: &str, system: &str, tool: &str) -> String {
    format!(
        r#"{{"model":"claude-sonnet-5","max_tokens":1024,"system":"{system}","tools":[{{"name":"{tool}"}}],"metadata":{{"user_id":"{{\"session_id\": \"{session}\"}}"}}}}"#
    )
}

#[tokio::test]
async fn live_warmer_fires_when_main_idle_with_active_subagent() {
    let (mock, st) = spawn_e2e_mock().await;
    let sb = spawn_switchboard_warm(mock).await;
    let client = reqwest::Client::new();

    // Main request completes → main lineage goes idle.
    let main = client
        .post(format!("http://{}/v1/messages", sb.addr))
        .body(observed_body("sessW", "main", "Read"))
        .send()
        .await
        .unwrap();
    let _ = main.bytes().await.unwrap();

    // Subagent request (different lineage) held open by the mock → stays in flight.
    let sub_addr = sb.addr;
    tokio::spawn(async move {
        let _ = reqwest::Client::new()
            .post(format!("http://{sub_addr}/v1/messages"))
            .body(observed_body("sessW", "subagent-hold", "Grep"))
            .send()
            .await;
    });

    // Poll for the warm to fire (poll interval 50ms; generous ceiling).
    let mut fired = false;
    for _ in 0..60 {
        if !st.warms.lock().is_empty() {
            fired = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(fired, "warmer never fired a warm request");

    let warm = st.warms.lock()[0].clone();
    // The warm is built from the MAIN lineage's body: system "main", max_tokens 1.
    assert_eq!(warm["system"], "main");
    assert_eq!(warm["max_tokens"], 1);
    assert_eq!(warm["stream"], false);

    // Events record the warm.
    sb.writer.barrier().await;
    let text = std::fs::read_to_string(sb.logs.join("sessW").join("events.jsonl")).unwrap();
    let kinds: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(kinds.iter().any(|e| e["event"] == "warm_fired"));
    assert!(
        kinds
            .iter()
            .any(|e| e["event"] == "warm_result" && e["usage"]["cache_read"] == 5000)
    );
}
