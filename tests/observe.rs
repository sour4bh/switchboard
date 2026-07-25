//! M4 integration: observation of /v1/messages traffic into per-session event logs.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use bytes::Bytes;
use http::HeaderValue;
use tempfile::TempDir;

use switchboard::config::{Config, Glob, LogsCfg, Route, Rule, WarmingCfg};
use switchboard::eventlog::{EventWriterHandle, spawn_event_writer};
use switchboard::proxy;
use switchboard::state::AppState;

/// A mock upstream that streams a complete Anthropic-style SSE response carrying
/// usage (input=10, cache_read=100, cache_creation=5, output=42).
async fn mock_handler(_req: Request) -> Response {
    let frames: Vec<&'static str> = vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":5}}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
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

async fn spawn_mock() -> SocketAddr {
    let router = Router::new().fallback(mock_handler);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

struct Switchboard {
    app: AppState,
    addr: SocketAddr,
    writer: EventWriterHandle,
    logs: PathBuf,
    _tmp: TempDir,
}

async fn spawn_switchboard(upstream_base: String) -> Switchboard {
    let tmp = tempfile::tempdir().unwrap();
    let logs = tmp.path().to_path_buf();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let mut routes = BTreeMap::new();
    routes.insert(
        "up".to_string(),
        Route {
            base_url: upstream_base.trim_end_matches('/').to_string(),
            warm: false,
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
            dir: logs.clone(),
            summary_flush_interval_sec: 15.0,
            session_idle_timeout_sec: 1800.0,
        },
    };
    let (writer, _join) = spawn_event_writer(logs.clone());
    let app = AppState::new(cfg, writer.clone()).unwrap();
    let router = proxy::router(app.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    Switchboard {
        app,
        addr,
        writer,
        logs,
        _tmp: tmp,
    }
}

fn body_for(session: &str) -> String {
    format!(
        r#"{{"model":"claude-sonnet-5","tools":[{{"name":"Read"}}],"system":"sys","metadata":{{"user_id":"{{\"session_id\": \"{session}\"}}"}}}}"#
    )
}

async fn send_and_drain(addr: SocketAddr, session: &str) {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/messages"))
        .header("x-api-key", "sk-test")
        .body(body_for(session))
        .send()
        .await
        .unwrap();
    // Fully consume the body so the tee reaches EOF and finalizes.
    let _ = resp.bytes().await.unwrap();
}

fn read_events(logs: &Path, session: &str) -> Vec<serde_json::Value> {
    let text = std::fs::read_to_string(logs.join(session).join("events.jsonl")).unwrap();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn two_interleaved_sessions_get_exact_event_sequences() {
    let mock = spawn_mock().await;
    let sb = spawn_switchboard(format!("http://{mock}")).await;

    // Fire both sessions concurrently.
    let a = send_and_drain(sb.addr, "sessA");
    let b = send_and_drain(sb.addr, "sessB");
    tokio::join!(a, b);

    sb.writer.barrier().await;

    for session in ["sessA", "sessB"] {
        let events = read_events(&sb.logs, session);
        assert_eq!(events.len(), 3, "session {session}: {events:?}");

        assert_eq!(events[0]["event"], "session_start");
        assert_eq!(events[0]["session_id"], session);

        assert_eq!(events[1]["event"], "lineage_seen");
        assert_eq!(events[1]["has_tools"], true);

        assert_eq!(events[2]["event"], "usage");
        assert_eq!(events[2]["usage"]["uncached_input"], 10);
        assert_eq!(events[2]["usage"]["cache_read"], 100);
        assert_eq!(events[2]["usage"]["cache_creation"], 5);
        assert_eq!(events[2]["usage"]["output"], 42);
    }
}

#[tokio::test]
async fn http_error_status_is_recorded_with_its_code() {
    // An upstream that rate-limits: the turn carries no usage, so without an
    // explicit error event it would be indistinguishable from a quiet success.
    let router = Router::new().fallback(|| async {
        (
            http::StatusCode::TOO_MANY_REQUESTS,
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let sb = spawn_switchboard(format!("http://{mock}")).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{}/v1/messages", sb.addr))
        .body(body_for("sess429"))
        .send()
        .await
        .unwrap();
    // The status is passed through to the client untouched.
    assert_eq!(resp.status(), 429);
    let _ = resp.bytes().await.unwrap();

    sb.writer.barrier().await;
    let events = read_events(&sb.logs, "sess429");
    let err = events
        .iter()
        .find(|e| e["event"] == "upstream_error")
        .expect("429 must be recorded as an upstream_error");
    assert_eq!(err["status"], 429);
    assert!(events.iter().all(|e| e["event"] != "usage"));

    // in_flight is still balanced by the tee despite the error status.
    let sessions = sb.app.lock_sessions();
    assert_eq!(sessions.get("sess429").unwrap().state.total_in_flight(), 0);
}

#[tokio::test]
async fn unreachable_upstream_records_error_not_usage() {
    let sb = spawn_switchboard("http://127.0.0.1:1".to_string()).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{}/v1/messages", sb.addr))
        .body(body_for("sessErr"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);

    sb.writer.barrier().await;
    let events = read_events(&sb.logs, "sessErr");
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec!["session_start", "lineage_seen", "upstream_error"]
    );
    assert!(events.iter().all(|e| e["event"] != "usage"));
}
