//! Phase C integration: managed credentials, quota learning, and 429 failover.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use http::HeaderMap;
use parking_lot::Mutex;
use serde_json::Value;
use tempfile::TempDir;

use switchboard::auth::store::{self, Credential, Provider, Secret};
use switchboard::config::{AccountsCfg, AuthMode, Config, Glob, LogsCfg, Route, Rule, WireFormat};
use switchboard::eventlog::{EventWriterHandle, spawn_event_writer};
use switchboard::proxy;
use switchboard::state::AppState;

/// A mock Anthropic upstream that records each request's auth headers and can be
/// told to rate-limit specific accounts.
#[derive(Clone)]
struct Mock {
    seen: Arc<Mutex<Vec<HeaderMap>>>,
    /// Bearer tokens that should get a 429.
    limited: Arc<Vec<String>>,
    calls: Arc<AtomicUsize>,
    /// Rate-limit headers to include on success, if any.
    quota_headers: Arc<Vec<(String, String)>>,
}

async fn mock_handler(State(mock): State<Mock>, req: Request) -> Response {
    let (parts, _body) = req.into_parts();
    mock.seen.lock().push(parts.headers.clone());
    mock.calls.fetch_add(1, Ordering::Relaxed);

    let bearer = parts
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if mock.limited.iter().any(|t| bearer.contains(t.as_str())) {
        return (
            http::StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "60")],
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"limit"}}"#,
        )
            .into_response();
    }

    let body = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":2}}"#;
    let mut resp = (http::StatusCode::OK, body).into_response();
    for (k, v) in mock.quota_headers.iter() {
        if let (Ok(name), Ok(value)) = (
            http::HeaderName::from_bytes(k.as_bytes()),
            http::HeaderValue::from_str(v),
        ) {
            resp.headers_mut().insert(name, value);
        }
    }
    resp
}

async fn spawn_mock(
    limited: Vec<String>,
    quota_headers: Vec<(String, String)>,
) -> (SocketAddr, Mock) {
    let mock = Mock {
        seen: Arc::new(Mutex::new(Vec::new())),
        limited: Arc::new(limited),
        calls: Arc::new(AtomicUsize::new(0)),
        quota_headers: Arc::new(quota_headers),
    };
    let router = Router::new()
        .fallback(mock_handler)
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, mock)
}

fn oauth(account: &str, token: &str) -> Credential {
    Credential {
        provider: Provider::Anthropic,
        account: account.to_string(),
        secret: Secret::OAuth {
            access: token.to_string(),
            refresh: None,
            expires_at: None,
        },
        subscription: Some("max".into()),
        origin: switchboard::auth::store::Origin::Imported,
    }
}

struct Sb {
    app: AppState,
    addr: SocketAddr,
    writer: EventWriterHandle,
    logs: std::path::PathBuf,
    _tmp: TempDir,
    _auth: TempDir,
}

/// switchboard with one managed Anthropic route and the given accounts on disk.
async fn spawn_switchboard(upstream: SocketAddr, accounts: Vec<Credential>) -> Sb {
    let tmp = tempfile::tempdir().unwrap();
    let auth_dir = tempfile::tempdir().unwrap();
    for cred in &accounts {
        store::save(auth_dir.path(), cred).unwrap();
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let mut routes = BTreeMap::new();
    routes.insert(
        "anthropic".to_string(),
        Route {
            base_url: format!("http://{upstream}"),
            format: WireFormat::Anthropic,
            auth: AuthMode::Managed {
                provider: Provider::Anthropic,
            },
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
        accounts: AccountsCfg {
            dir: auth_dir.path().to_path_buf(),
            ..Default::default()
        },
        logs: LogsCfg {
            dir: tmp.path().to_path_buf(),
            ..Default::default()
        },
        ..Default::default()
    };
    let (writer, _join) = spawn_event_writer(tmp.path().to_path_buf());
    let app = AppState::new(cfg, writer.clone()).unwrap();
    let router = proxy::router(app.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    Sb {
        app,
        addr,
        writer,
        logs: tmp.path().to_path_buf(),
        _tmp: tmp,
        _auth: auth_dir,
    }
}

fn body_for(session: &str) -> String {
    format!(
        r#"{{"model":"claude-sonnet-5","max_tokens":64,"messages":[{{"role":"user","content":"hi"}}],"metadata":{{"user_id":"{{\"session_id\": \"{session}\"}}"}}}}"#
    )
}

async fn post(
    addr: SocketAddr,
    session: &str,
    client_key: Option<&str>,
) -> (u16, HeaderMap, String) {
    let mut req = reqwest::Client::new()
        .post(format!("http://{addr}/v1/messages"))
        .body(body_for(session));
    if let Some(key) = client_key {
        req = req.header("x-api-key", key);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    (status, headers, resp.text().await.unwrap())
}

#[tokio::test]
async fn managed_route_injects_the_pool_credential_and_drops_the_client_key() {
    let (mock, m) = spawn_mock(vec![], vec![]).await;
    let sb = spawn_switchboard(mock, vec![oauth("work", "tok-work")]).await;

    let (status, _, _) = post(sb.addr, "s1", Some("sk-ant-CLIENT-SECRET")).await;
    assert_eq!(status, 200);

    let seen = m.seen.lock().clone();
    assert_eq!(seen.len(), 1);
    // The pool's token is used...
    assert_eq!(seen[0].get("authorization").unwrap(), "Bearer tok-work");
    // ...and the client's own credential never reaches the upstream, so the wrong
    // subscription can never be billed.
    assert!(
        seen[0].get("x-api-key").is_none(),
        "the client's key must be stripped on a managed route"
    );
    // OAuth tokens need the beta flag or /v1/messages rejects them.
    assert_eq!(seen[0].get("anthropic-beta").unwrap(), "oauth-2025-04-20");
}

#[tokio::test]
async fn a_session_pins_to_one_account_across_turns() {
    // Prompt cache is per-account, so consecutive turns of one session must keep
    // hitting the same upstream identity.
    let (mock, m) = spawn_mock(vec![], vec![]).await;
    let sb = spawn_switchboard(
        mock,
        vec![oauth("work", "tok-work"), oauth("personal", "tok-personal")],
    )
    .await;

    for _ in 0..3 {
        assert_eq!(post(sb.addr, "s1", None).await.0, 200);
    }
    let seen = m.seen.lock().clone();
    let tokens: Vec<String> = seen
        .iter()
        .map(|h| {
            h.get("authorization")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(tokens.len(), 3);
    assert!(
        tokens.iter().all(|t| t == &tokens[0]),
        "a session must not hop accounts between turns: {tokens:?}"
    );
}

#[tokio::test]
async fn rate_limited_account_fails_over_and_the_client_never_sees_the_429() {
    // Accounts are selected in label order (credentials load from a sorted
    // directory listing), so "personal" is tried first — rate-limit that one and
    // "work" becomes the failover target.
    let (mock, m) = spawn_mock(vec!["tok-personal".to_string()], vec![]).await;
    let sb = spawn_switchboard(
        mock,
        vec![oauth("work", "tok-work"), oauth("personal", "tok-personal")],
    )
    .await;

    let (status, _, text) = post(sb.addr, "sFail", None).await;
    assert_eq!(status, 200, "failover should hide the rate limit: {text}");
    assert!(text.contains("\"text\":\"ok\""));

    // Two upstream calls: the limited one, then the retry on the other account.
    assert_eq!(m.calls.load(Ordering::Relaxed), 2);
    let seen = m.seen.lock().clone();
    assert_eq!(seen[0].get("authorization").unwrap(), "Bearer tok-personal");
    assert_eq!(seen[1].get("authorization").unwrap(), "Bearer tok-work");

    // The switch is recorded — it costs a cache rewrite, so it must be visible.
    sb.writer.barrier().await;
    let events = std::fs::read_to_string(sb.logs.join("sFail").join("events.jsonl")).unwrap();
    let switched: Vec<Value> = events
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["event"] == "account_switched")
        .collect();
    assert_eq!(switched.len(), 1, "{events}");
    assert_eq!(switched[0]["from"], "personal");
    assert_eq!(switched[0]["to"], "work");
    assert_eq!(switched[0]["reason"], "rate_limited");

    // The failed account is marked exhausted, honoring retry-after (60s).
    let pool = sb.app.lock_pool();
    let limited = pool
        .accounts()
        .iter()
        .find(|a| a.label == "personal")
        .unwrap();
    assert!(limited.exhausted_until.is_some());
    // And the session is now pinned to the account that worked.
    assert_eq!(pool.pinned_label("sFail"), Some("work"));
}

#[tokio::test]
async fn all_accounts_limited_returns_429_with_retry_after() {
    let (mock, m) = spawn_mock(vec!["tok-".to_string()], vec![]).await;
    let sb = spawn_switchboard(
        mock,
        vec![oauth("work", "tok-work"), oauth("personal", "tok-personal")],
    )
    .await;

    // First request burns both accounts (initial + one failover), and the client
    // gets the upstream's own 429 back.
    let (status, _, _) = post(sb.addr, "sAll", None).await;
    assert_eq!(status, 429);
    assert_eq!(m.calls.load(Ordering::Relaxed), 2);

    // A follow-up short-circuits: no account is usable, so switchboard answers
    // without touching the upstream at all, and says when to come back.
    let (status, headers, text) = post(sb.addr, "sAll2", None).await;
    assert_eq!(status, 429);
    assert_eq!(
        m.calls.load(Ordering::Relaxed),
        2,
        "must not hammer an upstream that just rate-limited every account"
    );
    assert!(headers.get("retry-after").is_some());
    assert!(text.contains("rate-limited"));
}

#[tokio::test]
async fn quota_is_learned_from_response_headers() {
    let reset = "2099-01-01T00:00:00Z";
    let (mock, _m) = spawn_mock(
        vec![],
        vec![
            ("anthropic-ratelimit-unified-5h-limit".into(), "1000".into()),
            (
                "anthropic-ratelimit-unified-5h-remaining".into(),
                "100".into(),
            ),
            ("anthropic-ratelimit-unified-5h-reset".into(), reset.into()),
        ],
    )
    .await;
    let sb = spawn_switchboard(mock, vec![oauth("work", "tok-work")]).await;

    assert_eq!(post(sb.addr, "sQ", None).await.0, 200);

    let pool = sb.app.lock_pool();
    let work = pool.accounts().iter().find(|a| a.label == "work").unwrap();
    let window = work
        .quota
        .five_hour
        .expect("5h window learned from headers");
    assert!((window.utilization - 0.9).abs() < 1e-9, "{window:?}");
}

#[tokio::test]
async fn managed_route_with_no_accounts_fails_loudly() {
    // Failing closed matters: falling back to the client's own credential would
    // silently bill the wrong subscription.
    let (mock, m) = spawn_mock(vec![], vec![]).await;
    let sb = spawn_switchboard(mock, vec![]).await;

    let (status, _, text) = post(sb.addr, "sNone", Some("sk-ant-CLIENT")).await;
    assert_eq!(status, 500);
    assert!(
        text.contains("no anthropic account is configured"),
        "{text}"
    );
    assert_eq!(
        m.calls.load(Ordering::Relaxed),
        0,
        "must not fall back to the client's credential"
    );
}

#[tokio::test]
async fn passthrough_route_still_forwards_the_client_credential() {
    // The default mode must be unchanged by Phase C.
    let (mock, m) = spawn_mock(vec![], vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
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
    let cfg = Config {
        listen: addr,
        routes,
        rules: vec![Rule {
            pattern: Glob::new("*"),
            route: "anthropic".to_string(),
        }],
        logs: LogsCfg {
            dir: tmp.path().to_path_buf(),
            ..Default::default()
        },
        ..Default::default()
    };
    let (writer, _join) = spawn_event_writer(tmp.path().to_path_buf());
    let app = AppState::new(cfg, writer).unwrap();
    let router = proxy::router(app);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (status, _, _) = post(addr, "sPass", Some("sk-ant-CLIENT")).await;
    assert_eq!(status, 200);
    let seen = m.seen.lock().clone();
    assert_eq!(seen[0].get("x-api-key").unwrap(), "sk-ant-CLIENT");
}

#[tokio::test]
async fn warm_requests_use_the_pinned_account_not_the_client_credential() {
    // The stored request headers hold whatever the *client* sent, so a warm that
    // replayed them verbatim would authenticate as the wrong identity (or not at
    // all) on a managed route — and warm the wrong account's cache.
    let (mock, m) = spawn_mock(vec![], vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let auth_dir = tempfile::tempdir().unwrap();
    store::save(auth_dir.path(), &oauth("work", "tok-work")).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut routes = BTreeMap::new();
    routes.insert(
        "anthropic".to_string(),
        Route {
            base_url: format!("http://{mock}"),
            warm: true,
            auth: AuthMode::Managed {
                provider: Provider::Anthropic,
            },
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
        // Fire immediately rather than after the production 270s idle window.
        warming: switchboard::config::WarmingCfg {
            enabled: true,
            idle_threshold_sec: 0.0,
            warm_interval_sec: 0.0,
            max_cycles: Some(1),
            subagent_active_window_sec: 999.0,
            poll_interval_sec: 0.05,
        },
        accounts: AccountsCfg {
            dir: auth_dir.path().to_path_buf(),
            ..Default::default()
        },
        logs: LogsCfg {
            dir: tmp.path().to_path_buf(),
            ..Default::default()
        },
    };
    let (writer, _join) = spawn_event_writer(tmp.path().to_path_buf());
    let app = AppState::new(cfg, writer).unwrap();
    tokio::spawn(switchboard::warmer::run(app.clone()));
    let router = proxy::router(app.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    // A main turn (tool-bearing) completes, then a subagent turn stays in flight
    // so the warmer sees "main idle, subagent active".
    let main_body = r#"{"model":"claude-sonnet-5","max_tokens":64,"system":"main","tools":[{"name":"Read","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"hi"}],"metadata":{"user_id":"{\"session_id\": \"sWarm\"}"}}"#;
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/messages"))
        .header("x-api-key", "sk-ant-CLIENT-SECRET")
        .body(main_body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.bytes().await.unwrap();

    let sub_body = r#"{"model":"claude-sonnet-5","max_tokens":64,"system":"sub","tools":[{"name":"Grep","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"hi"}],"metadata":{"user_id":"{\"session_id\": \"sWarm\"}"}}"#;
    {
        // Register the subagent lineage as in flight without completing it.
        let sub: Value = serde_json::from_str(sub_body).unwrap();
        let lineage = switchboard::lineage::LineageId::from_request_body(&sub);
        app.observe_request(
            "sWarm",
            &lineage,
            std::sync::Arc::new(sub),
            HeaderMap::new(),
            "anthropic",
            switchboard::state::unix_now(),
        );
    }

    // Wait for a warm to land.
    let mut warmed = None;
    for _ in 0..60 {
        let seen = m.seen.lock().clone();
        if let Some(h) = seen.get(1) {
            warmed = Some(h.clone());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let warmed = warmed.expect("the warmer should have fired");
    assert_eq!(
        warmed.get("authorization").unwrap(),
        "Bearer tok-work",
        "the warm must authenticate as the session's pinned account"
    );
    assert!(
        warmed.get("x-api-key").is_none(),
        "the client's credential must never be replayed on a managed warm"
    );
}

#[tokio::test]
async fn overload_529_is_not_treated_as_account_exhaustion() {
    // A 529 is global API overload, not a per-account limit. Failing over cannot
    // help, and marking accounts spent would take switchboard offline over a
    // transient blip — so it must pass through untouched.
    let router = Router::new().fallback(|| async {
        (
            http::StatusCode::from_u16(529).unwrap(),
            r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#,
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let sb = spawn_switchboard(
        mock,
        vec![oauth("work", "tok-work"), oauth("personal", "tok-personal")],
    )
    .await;

    let (status, _, text) = post(sb.addr, "s529", None).await;
    assert_eq!(status, 529, "the overload must reach the client: {text}");

    let pool = sb.app.lock_pool();
    assert!(
        pool.accounts().iter().all(|a| a.exhausted_until.is_none()),
        "a 529 must not mark any account exhausted"
    );
}

#[tokio::test]
async fn retiring_a_session_releases_its_account_pin() {
    // Pins are keyed by session id; without cleanup the map grows for the whole
    // lifetime of the daemon.
    let (mock, _m) = spawn_mock(vec![], vec![]).await;
    let sb = spawn_switchboard(mock, vec![oauth("work", "tok-work")]).await;

    assert_eq!(post(sb.addr, "sPin", None).await.0, 200);
    assert_eq!(sb.app.lock_pool().pinned_label("sPin"), Some("work"));
    assert_eq!(sb.app.lock_pool().pinned_count("work"), 1);

    // Retire the session (now = +inf, idle_timeout = 0).
    switchboard::flush::flush_once(&sb.app, f64::INFINITY, 0.0);
    sb.writer.barrier().await;

    assert_eq!(
        sb.app.lock_pool().pinned_label("sPin"),
        None,
        "a retired session must release its pin"
    );
    assert_eq!(sb.app.lock_pool().pinned_count("work"), 0);
}

#[tokio::test]
async fn status_reports_account_quota_without_secrets() {
    let reset = "2099-01-01T00:00:00Z";
    let (mock, _m) = spawn_mock(
        vec![],
        vec![
            ("anthropic-ratelimit-unified-5h-limit".into(), "100".into()),
            (
                "anthropic-ratelimit-unified-5h-remaining".into(),
                "40".into(),
            ),
            ("anthropic-ratelimit-unified-5h-reset".into(), reset.into()),
        ],
    )
    .await;
    let sb = spawn_switchboard(mock, vec![oauth("work", "tok-SECRET-work")]).await;
    assert_eq!(post(sb.addr, "sStat", None).await.0, 200);

    let body: Value = reqwest::get(format!("http://{}/status", sb.addr))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let account = &body["accounts"][0];
    assert_eq!(account["account"], "work");
    assert_eq!(account["provider"], "anthropic");
    assert_eq!(account["subscription"], "max");
    assert_eq!(account["utilization"], 0.6);
    assert_eq!(account["pinned_sessions"], 1);
    assert!(account["five_hour"]["resets_in_sec"].as_f64().unwrap() > 0.0);

    // The whole snapshot must be free of credential material.
    let blob = body.to_string();
    assert!(
        !blob.contains("tok-SECRET-work"),
        "/status must never expose credentials"
    );
}
