//! M5 integration: model-name routing across two upstreams; count_tokens routes
//! but is not observed.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;

use axum::Router;
use axum::response::IntoResponse;
use tempfile::TempDir;

use switchboard::config::{Config, Glob, LogsCfg, Route, Rule, WarmingCfg};
use switchboard::eventlog::{EventWriterHandle, spawn_event_writer};
use switchboard::proxy;
use switchboard::state::AppState;

/// A mock upstream that always returns a fixed tag, so the client can tell which
/// upstream served it.
async fn spawn_tagged_mock(tag: &'static str) -> SocketAddr {
    let router = Router::new().fallback(move || async move { tag.into_response() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

struct Switchboard {
    addr: SocketAddr,
    writer: EventWriterHandle,
    logs: PathBuf,
    _tmp: TempDir,
}

async fn spawn_switchboard(anthropic: SocketAddr, fallback: SocketAddr) -> Switchboard {
    let tmp = tempfile::tempdir().unwrap();
    let logs = tmp.path().to_path_buf();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let mut routes = BTreeMap::new();
    routes.insert(
        "anthropic".to_string(),
        Route {
            base_url: format!("http://{anthropic}"),
            warm: false,
            ..Default::default()
        },
    );
    routes.insert(
        "nim".to_string(),
        Route {
            base_url: format!("http://{fallback}"),
            warm: false,
            ..Default::default()
        },
    );
    let cfg = Config {
        listen: addr,
        routes,
        rules: vec![
            Rule {
                pattern: Glob::new("claude-*"),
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
            dir: logs.clone(),
            summary_flush_interval_sec: 15.0,
            session_idle_timeout_sec: 1800.0,
        },
    };
    let (writer, _join) = spawn_event_writer(logs.clone());
    let app = AppState::new(cfg, writer.clone()).unwrap();
    let router = proxy::router(app);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    Switchboard {
        addr,
        writer,
        logs,
        _tmp: tmp,
    }
}

async fn post_model(addr: SocketAddr, path: &str, model: &str, session: Option<&str>) -> String {
    let body = match session {
        Some(s) => format!(
            r#"{{"model":"{model}","metadata":{{"user_id":"{{\"session_id\": \"{s}\"}}"}}}}"#
        ),
        None => format!(r#"{{"model":"{model}"}}"#),
    };
    let client = reqwest::Client::new();
    client
        .post(format!("http://{addr}{path}"))
        .body(body)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

#[tokio::test]
async fn routes_by_model_name() {
    let anthropic = spawn_tagged_mock("FROM_ANTHROPIC").await;
    let nim = spawn_tagged_mock("FROM_NIM").await;
    let sb = spawn_switchboard(anthropic, nim).await;

    assert_eq!(
        post_model(sb.addr, "/v1/messages", "claude-sonnet-5", None).await,
        "FROM_ANTHROPIC"
    );
    assert_eq!(
        post_model(sb.addr, "/v1/messages", "gpt-5", None).await,
        "FROM_NIM"
    );
    // No model → terminal '*' rule → nim. Kept on the Anthropic surface so this
    // stays a pure routing assertion: both routes are Anthropic-format, so the
    // body passes through verbatim and the mock's tag is the literal response.
    // Cross-format ingress is covered in the translation tests.
    assert_eq!(
        post_model(sb.addr, "/v1/messages", "", None).await,
        "FROM_NIM"
    );
}

#[tokio::test]
async fn count_tokens_routes_but_is_not_observed() {
    let anthropic = spawn_tagged_mock("FROM_ANTHROPIC").await;
    let nim = spawn_tagged_mock("FROM_NIM").await;
    let sb = spawn_switchboard(anthropic, nim).await;

    // count_tokens carries a session id and a claude model: it must still route to
    // anthropic, but must NOT be observed (no event log written for the session).
    let out = post_model(
        sb.addr,
        "/v1/messages/count_tokens",
        "claude-sonnet-5",
        Some("sessCT"),
    )
    .await;
    assert_eq!(out, "FROM_ANTHROPIC");

    sb.writer.barrier().await;
    assert!(
        !sb.logs.join("sessCT").exists(),
        "count_tokens must not create a session event log"
    );
}
