//! M7 integration: summary flushing, idle retirement + resurrection, /status.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use bytes::Bytes;
use http::HeaderValue;
use tempfile::TempDir;

use switchboard::config::{Config, Glob, LogsCfg, Route, Rule, WarmingCfg};
use switchboard::eventlog::{Event, EventWriterHandle, read_summary, spawn_event_writer};
use switchboard::state::AppState;
use switchboard::stats::status_snapshot;
use switchboard::usage::Usage;
use switchboard::{flush, proxy};

async fn mock_usage_handler(_req: Request) -> Response {
    let frames: Vec<&'static str> = vec![
        "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":5}}}\n\n",
        "event: message_delta\ndata: {\"usage\":{\"output_tokens\":42}}\n\n",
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

async fn spawn_mock() -> SocketAddr {
    let router = Router::new().fallback(mock_usage_handler);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

struct Sb {
    app: AppState,
    addr: SocketAddr,
    writer: EventWriterHandle,
    logs: PathBuf,
    _tmp: TempDir,
}

async fn spawn_switchboard(upstream: SocketAddr, idle_timeout: f64) -> Sb {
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
            session_idle_timeout_sec: idle_timeout,
        },
    };
    let (writer, _join) = spawn_event_writer(logs.clone());
    let app = AppState::new(cfg, writer.clone()).unwrap();
    let router = proxy::router(app.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Sb {
        app,
        addr,
        writer,
        logs,
        _tmp: tmp,
    }
}

fn body_for(session: &str) -> String {
    format!(
        r#"{{"model":"claude-sonnet-5","tools":[{{"name":"Read"}}],"metadata":{{"user_id":"{{\"session_id\": \"{session}\"}}"}}}}"#
    )
}

async fn drive(addr: SocketAddr, session: &str) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/messages"))
        .body(body_for(session))
        .send()
        .await
        .unwrap();
    let _ = resp.bytes().await.unwrap();
}

#[tokio::test]
async fn idle_retirement_then_resurrection_keeps_totals_monotonic() {
    let mock = spawn_mock().await;
    // idle_timeout = 0: any session is immediately retirable by a flush pass.
    let sb = spawn_switchboard(mock, 0.0).await;

    // First life: one request, plus banked warming savings.
    drive(sb.addr, "sessR").await;
    {
        let mut sessions = sb.app.lock_sessions();
        let entry = sessions.get_mut("sessR").unwrap();
        entry.accum.observe(&Event::WarmFired {
            cycle: 1,
            idle_for_sec: 0.0,
            subagent_active: true,
        });
        entry.accum.observe(&Event::WarmResult {
            cycle: 1,
            usage: Usage {
                cache_read: 1000,
                ..Default::default()
            },
            ttl_refreshed: true,
        });
        entry.accum.observe(&Event::ResumeDetected);
        entry.dirty = true;
    }
    // A flush pass with now=+inf and idle_timeout=0 retires the session, persisting
    // its summary and emitting session_end.
    flush::flush_once(&sb.app, f64::INFINITY, 0.0);
    sb.writer.barrier().await;

    let after_first = read_summary(&sb.logs, "sessR").expect("summary persists after retirement");
    assert_eq!(after_first.warms_fired, 1);
    assert_eq!(after_first.rewrite_avoided_tokens, 1000);
    // Session was retired from memory.
    assert!(sb.app.lock_sessions().get("sessR").is_none());

    // Second life: same session id resumes. Its accumulator must seed from disk,
    // so totals never regress below the persisted values.
    drive(sb.addr, "sessR").await;
    {
        let sessions = sb.app.lock_sessions();
        let entry = sessions.get("sessR").expect("session resurrected");
        let seeded = entry.accum.to_json();
        assert_eq!(
            seeded.warms_fired, after_first.warms_fired,
            "resurrected accumulator seeds warms_fired from disk"
        );
        assert_eq!(
            seeded.rewrite_avoided_tokens, after_first.rewrite_avoided_tokens,
            "resurrected accumulator seeds rewrite_avoided from disk"
        );
    }
}

#[tokio::test]
async fn busy_sessions_are_never_retired() {
    let mock = spawn_mock().await;
    let sb = spawn_switchboard(mock, 0.0).await;

    drive(sb.addr, "sessBusy").await;

    // A session with a proxied request still in flight must survive a retirement
    // pass: its Finalizer re-locks the map on completion, and evicting underneath
    // it would drop the response accounting.
    {
        let mut sessions = sb.app.lock_sessions();
        let entry = sessions.get_mut("sessBusy").unwrap();
        entry.state.on_request(
            switchboard::lineage::LineageId::from_request_body(&serde_json::json!({"model": "m"})),
            std::sync::Arc::new(serde_json::json!({"model": "m"})),
            http::HeaderMap::new(),
            "anthropic",
            0.0,
        );
        assert!(entry.state.total_in_flight() > 0);
    }
    flush::flush_once(&sb.app, f64::INFINITY, 0.0);
    assert!(
        sb.app.lock_sessions().contains_key("sessBusy"),
        "session with an in-flight request must not be retired"
    );

    // Same protection for an in-progress warm, which spans an .await that is not
    // counted by in_flight.
    {
        let mut sessions = sb.app.lock_sessions();
        let entry = sessions.get_mut("sessBusy").unwrap();
        entry.state.on_response(
            &switchboard::lineage::LineageId::from_request_body(&serde_json::json!({"model": "m"})),
            1.0,
        );
        assert_eq!(entry.state.total_in_flight(), 0);
        entry.episode.in_progress = true;
    }
    flush::flush_once(&sb.app, f64::INFINITY, 0.0);
    assert!(
        sb.app.lock_sessions().contains_key("sessBusy"),
        "session with a warm in progress must not be retired"
    );

    // Once idle, it retires as normal.
    sb.app
        .lock_sessions()
        .get_mut("sessBusy")
        .unwrap()
        .episode
        .in_progress = false;
    flush::flush_once(&sb.app, f64::INFINITY, 0.0);
    assert!(!sb.app.lock_sessions().contains_key("sessBusy"));
}

#[tokio::test]
async fn status_snapshot_reports_live_session() {
    let mock = spawn_mock().await;
    let sb = spawn_switchboard(mock, 1800.0).await;

    drive(sb.addr, "sessS").await;

    let snap = status_snapshot(&sb.app);
    assert_eq!(snap.listen, sb.addr.to_string());
    assert!(snap.routes.contains_key("anthropic"));
    assert_eq!(snap.routes["anthropic"].requests, 1);
    assert_eq!(snap.totals.sessions_live, 1);

    let s = snap
        .sessions
        .iter()
        .find(|s| s.session_id == "sessS")
        .unwrap();
    assert_eq!(s.in_flight, 0, "request completed");
    assert_eq!(s.tokens.cache_read, 100);
    assert_eq!(s.tokens.output, 42);
    assert!(s.main_lineage.is_some());
}

#[tokio::test]
async fn summary_json_is_never_torn_under_concurrent_reads() {
    let mock = spawn_mock().await;
    let sb = spawn_switchboard(mock, 1800.0).await;

    drive(sb.addr, "sessT").await;

    // Hammer flush + read concurrently; every read that sees a file must parse.
    let logs = sb.logs.clone();
    let reader = tokio::spawn(async move {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(logs.join("sessT").join("summary.json")) {
                serde_json::from_str::<serde_json::Value>(&text)
                    .expect("summary.json must never be observed torn");
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    for _ in 0..50 {
        // Mark dirty by driving, then flush.
        drive(sb.addr, "sessT").await;
        let actions = sb.app.collect_flush(0.0, 1800.0);
        for a in actions {
            sb.writer.write_summary(a.session_id, a.summary_json);
        }
    }
    reader.await.unwrap();
}
