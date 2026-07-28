//! Tests that touch the real network. `#[ignore]`d, so `cargo test` stays
//! hermetic and offline; run them deliberately:
//!
//! ```sh
//! cargo test --test network -- --ignored
//! ```
//!
//! These exist because every other test in this suite talks to a local plain-HTTP
//! mock. That gap hid a real defect: reqwest was configured with
//! `rustls-native-certs`, which is an optional *dependency* rather than a
//! feature, so no TLS backend was linked at all and **every** `https://` upstream
//! failed with "error sending request for url". 197 passing tests said nothing,
//! because none of them had ever opened a TLS connection.

use switchboard::config::{Config, Glob, Route, Rule, WireFormat};

/// The client the proxy actually uses, built the same way.
fn upstream_client() -> reqwest::Client {
    let cfg = Config {
        routes: [(
            "anthropic".to_string(),
            Route {
                base_url: "https://api.anthropic.com".into(),
                format: WireFormat::Anthropic,
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
        rules: vec![Rule {
            pattern: Glob::new("*"),
            route: "anthropic".into(),
        }],
        ..Default::default()
    };
    let (writer, _join) = switchboard::eventlog::spawn_event_writer(cfg.logs.dir.clone());
    switchboard::state::AppState::new(cfg, writer)
        .expect("state")
        .http()
        .clone()
}

#[tokio::test]
#[ignore = "requires network"]
async fn the_upstream_client_can_complete_a_tls_handshake() {
    // Any HTTPS response at all proves a TLS backend is linked. The status does
    // not matter — 401 is the expected answer to an unauthenticated call, and it
    // still means the handshake, certificate verification, and HTTP exchange all
    // worked.
    let resp = upstream_client()
        .post("https://api.anthropic.com/v1/messages")
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-sonnet-5","max_tokens":1,"messages":[]}"#)
        .send()
        .await;

    match resp {
        Ok(r) => assert!(
            r.status().is_client_error() || r.status().is_success(),
            "unexpected status {}",
            r.status()
        ),
        Err(e) => {
            let cause = std::iter::successors(std::error::Error::source(&e), |e| e.source())
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(": ");
            panic!(
                "no HTTPS upstream is reachable, which usually means reqwest has no \
                 TLS backend (check the `rustls` feature in Cargo.toml): {e}: {cause}"
            );
        }
    }
}
