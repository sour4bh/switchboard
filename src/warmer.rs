use std::time::Duration;

use http::HeaderValue;
use http::header::{ACCEPT_ENCODING, HeaderMap};
use serde_json::Value;

use crate::config::{AuthMode, Config};
use crate::eventlog::Event;
use crate::lineage::LineageId;
use crate::state::{AppState, Episode, SessionState, unix_now};
use crate::usage::{Usage, parse_usage_json};

const WARM_TIMEOUT: Duration = Duration::from_secs(60);

/// Headers never replayed on the direct warm request: host/content-length point
/// at the wrong body/target, and content-type is set by reqwest's `.json()`.
const STRIPPED: &[&str] = &["host", "content-length", "content-type"];

/// Turn a stored real request body into a minimal-output warm request. The entire
/// cacheable prefix (model, system, tools, messages, thinking, tool_choice, cache
/// breakpoints) is preserved exactly, so the warm reads and refreshes every cache
/// tier the real request uses. Only generation is neutralized: max_tokens capped
/// at 1 (0 is rejected when thinking is enabled), streaming disabled, output_config
/// dropped. The single generated token is discarded — the cache is written during
/// prefill, before generation.
pub fn build_warm_request(body: &Value) -> Value {
    let mut warm = body.clone();
    if let Some(obj) = warm.as_object_mut() {
        obj.insert("max_tokens".to_string(), Value::from(1));
        obj.insert("stream".to_string(), Value::from(false));
        obj.remove("output_config");
    }
    warm
}

/// A ready-to-send warm request, produced by `evaluate` under the sessions lock
/// and dispatched outside it.
pub struct WarmJob {
    pub lineage: LineageId,
    /// How this route authenticates. On a managed route the stored request
    /// headers hold the *client's* credential, not the one actually forwarded,
    /// so the warm must resolve the session's pinned account instead.
    pub auth: AuthMode,
    pub body: Value,
    pub headers: HeaderMap,
    pub base_url: String,
    pub cycle: u32,
    pub idle_for_sec: f64,
}

/// The per-session decision for one warmer tick.
#[derive(Debug, PartialEq)]
pub(crate) enum Decision {
    Nothing,
    Resume { lineage: LineageId },
    Cap { lineage: LineageId, cycle: u32 },
    Warm(WarmJobMeta),
}

/// The warm decision minus the request payload, so `Decision` can derive PartialEq
/// for table-driven tests. The loop rebuilds the full `WarmJob` from this + state.
#[derive(Debug, PartialEq)]
pub(crate) struct WarmJobMeta {
    pub lineage: LineageId,
    pub base_url: String,
    pub cycle: u32,
    pub auth: AuthMode,
}

fn reset(episode: &mut Episode) {
    episode.warm_count = 0;
    episode.last_warm_sent = f64::NEG_INFINITY;
    episode.cap_emitted = false;
    episode.main_request_count = None;
    // in_progress is owned by the fire path's completion, not by reset.
}

/// Decide whether to warm the main lineage. Mirrors thermos `Warmer.tick`: warm
/// only when the main lineage is idle, a subagent is active, the interval has
/// elapsed since the last warm-or-real main request, and the cycle cap is not hit.
/// Sets `in_progress` when it returns a Warm decision.
pub(crate) fn evaluate(
    state: &SessionState,
    episode: &mut Episode,
    cfg: &Config,
    now: f64,
) -> Decision {
    let w = &cfg.warming;

    // Snapshot everything we need from the main lineage, releasing the borrow.
    // (idle_for_sec is computed by the loop from fresh state, not from here.)
    let (main_id, main_route, main_request_count, main_last_request_sent) = {
        let Some(main) = state.main_lineage() else {
            return Decision::Nothing;
        };
        (
            main.lineage_id.clone(),
            main.route.clone(),
            main.request_count,
            main.last_request_sent,
        )
    };

    // Warming is per-route: only warm-enabled routes participate at all.
    let (base_url, auth) = match cfg.routes.get(&main_route) {
        Some(r) if r.warm => (r.base_url.clone(), r.auth),
        _ => return Decision::Nothing,
    };

    // Resume: the main lineage sent a new real request since the episode began.
    if let Some(prev) = episode.main_request_count
        && main_request_count > prev
    {
        reset(episode);
        return Decision::Resume { lineage: main_id };
    }

    let idle = state.is_main_idle(now, w.idle_threshold_sec);
    let active = state.subagent_active(now, w.subagent_active_window_sec);
    if !(idle && active) {
        if !active {
            reset(episode);
        }
        return Decision::Nothing;
    }

    if episode.main_request_count.is_none() {
        episode.main_request_count = Some(main_request_count);
    }

    if let Some(max) = w.max_cycles
        && episode.warm_count >= max
    {
        if !episode.cap_emitted {
            episode.cap_emitted = true;
            return Decision::Cap {
                lineage: main_id,
                cycle: episode.warm_count,
            };
        }
        return Decision::Nothing;
    }

    let last_activity = main_last_request_sent.max(episode.last_warm_sent);
    if now - last_activity < w.warm_interval_sec {
        return Decision::Nothing;
    }

    if episode.in_progress {
        return Decision::Nothing;
    }
    // Main must have a stored body to warm from.
    if state
        .main_lineage()
        .and_then(|m| m.last_request_body.as_ref())
        .is_none()
    {
        return Decision::Nothing;
    }

    episode.in_progress = true;
    Decision::Warm(WarmJobMeta {
        lineage: main_id,
        base_url,
        cycle: episode.warm_count + 1,
        auth,
    })
}

/// Run the warming loop until the task is aborted. Polls every poll_interval,
/// evaluating each session and dispatching warms outside the lock.
pub async fn run(app: AppState) {
    let poll = Duration::from_secs_f64(app.cfg().warming.poll_interval_sec.max(0.1));
    loop {
        tick(&app).await;
        tokio::time::sleep(poll).await;
    }
}

async fn tick(app: &AppState) {
    let now = unix_now();
    let cfg = app.cfg().clone();

    // Pass 1: decide under the lock, building full WarmJobs from state, then release.
    let mut actions: Vec<(String, Action)> = Vec::new();
    {
        let mut sessions = app.lock_sessions();
        for (sid, entry) in sessions.iter_mut() {
            let decision = evaluate(&entry.state, &mut entry.episode, &cfg, now);
            let action = match decision {
                Decision::Nothing => continue,
                Decision::Resume { lineage } => Action::Resume { lineage },
                Decision::Cap { lineage, cycle } => Action::Cap { lineage, cycle },
                Decision::Warm(meta) => {
                    // Rebuild the payload from the (still-locked) main lineage.
                    let Some(main) = entry.state.main_lineage() else {
                        entry.episode.in_progress = false;
                        continue;
                    };
                    let Some(body) = main.last_request_body.as_ref() else {
                        entry.episode.in_progress = false;
                        continue;
                    };
                    Action::Warm(Box::new(WarmJob {
                        lineage: meta.lineage,
                        auth: meta.auth,
                        body: build_warm_request(body),
                        headers: main.auth_headers.clone(),
                        base_url: meta.base_url,
                        cycle: meta.cycle,
                        idle_for_sec: now - main.last_response_end,
                    }))
                }
            };
            actions.push((sid.clone(), action));
        }
    }

    // Pass 2: emit + dispatch outside the lock.
    for (sid, action) in actions {
        match action {
            Action::Resume { lineage } => app.emit(&sid, &lineage, Event::ResumeDetected),
            Action::Cap { lineage, cycle } => app.emit(&sid, &lineage, Event::CapReached { cycle }),
            Action::Warm(mut job) => {
                if let AuthMode::Managed { provider } = job.auth {
                    // The warm must hit the same account the session is pinned to,
                    // or it warms a cache the next real turn will not read.
                    let resolved = {
                        let mut pool = app.lock_pool();
                        pool.select(provider, Some(&sid), unix_now())
                            .map(|acc| {
                                acc.credential.apply_to(&mut job.headers);
                            })
                            .is_ok()
                    };
                    if !resolved {
                        // No usable account: skip this warm and let the episode
                        // retry rather than sending an unauthenticated request.
                        let mut sessions = app.lock_sessions();
                        if let Some(entry) = sessions.get_mut(&sid) {
                            entry.episode.in_progress = false;
                        }
                        continue;
                    }
                }
                run_warm(app, &sid, *job).await
            }
        }
    }
}

enum Action {
    Resume { lineage: LineageId },
    Cap { lineage: LineageId, cycle: u32 },
    // Boxed: WarmJob is much larger than the other variants (body Value +
    // HeaderMap), so boxing keeps the enum small.
    Warm(Box<WarmJob>),
}

async fn run_warm(app: &AppState, session_id: &str, job: WarmJob) {
    app.emit(
        session_id,
        &job.lineage,
        Event::WarmFired {
            cycle: job.cycle,
            idle_for_sec: round3(job.idle_for_sec),
            subagent_active: true,
        },
    );

    match send_warm(app.http(), &job).await {
        Ok(usage) => app.emit(
            session_id,
            &job.lineage,
            Event::WarmResult {
                cycle: job.cycle,
                usage,
                ttl_refreshed: true,
            },
        ),
        Err(error) => app.emit(
            session_id,
            &job.lineage,
            Event::WarmError {
                cycle: job.cycle,
                error,
            },
        ),
    }

    // Record completion regardless of outcome (thermos try/finally).
    {
        let mut sessions = app.lock_sessions();
        if let Some(entry) = sessions.get_mut(session_id) {
            entry.episode.warm_count += 1;
            entry.episode.last_warm_sent = unix_now();
            entry.episode.in_progress = false;
        }
    }
}

/// Send a warm request directly to the route's upstream, failing quiet. Any
/// failure — non-2xx, network error, timeout, parse error — is returned as a
/// short string, never raised, so a failed warm cannot disturb real traffic.
pub async fn send_warm(client: &reqwest::Client, job: &WarmJob) -> Result<Usage, String> {
    let url = format!("{}/v1/messages", job.base_url);
    let resp = client
        .post(&url)
        .headers(replay_headers(&job.headers))
        .json(&job.body)
        .timeout(WARM_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("{e}"))?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!(
            "HTTP {}: {}",
            status.as_u16(),
            api_error_message(&text)
        ));
    }
    let value: Value = resp.json().await.map_err(|e| format!("parse error: {e}"))?;
    Ok(parse_usage_json(&value))
}

/// Drop headers that must not be replayed, and force identity encoding so the
/// warm response's JSON body parses.
fn replay_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in src.iter() {
        if STRIPPED.contains(&name.as_str()) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    out
}

fn api_error_message(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| text.to_string())
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use serde_json::json;

    use crate::config::{Glob, Route, Rule};

    fn cfg(warm: bool) -> Config {
        let mut routes = BTreeMap::new();
        routes.insert(
            "anthropic".to_string(),
            Route {
                base_url: "https://api.anthropic.com".to_string(),
                warm,
                ..Default::default()
            },
        );
        Config {
            listen: "127.0.0.1:4141".parse().unwrap(),
            routes,
            rules: vec![Rule {
                pattern: Glob::new("*"),
                route: "anthropic".to_string(),
            }],
            ..Default::default()
        }
    }

    fn main_body() -> Arc<Value> {
        Arc::new(json!({"model": "claude-sonnet-5", "tools": [{"name": "Read"}], "system": "main"}))
    }

    fn sub_body() -> Arc<Value> {
        Arc::new(json!({"model": "claude-sonnet-5", "tools": [{"name": "Grep"}], "system": "sub"}))
    }

    /// Build a session where main responded at `main_resp` and a subagent is still
    /// in flight (requested at `sub_req`).
    fn session_with_active_subagent(main_resp: f64, sub_req: f64) -> SessionState {
        let mut s = SessionState::new("s".into());
        let main = main_body();
        let sub = sub_body();
        let main_id = LineageId::from_request_body(&main);
        let sub_id = LineageId::from_request_body(&sub);
        s.on_request(main_id.clone(), main, HeaderMap::new(), "anthropic", 0.0);
        s.on_response(&main_id, main_resp);
        s.on_request(sub_id, sub, HeaderMap::new(), "anthropic", sub_req); // in flight
        s
    }

    fn main_id() -> LineageId {
        LineageId::from_request_body(&main_body())
    }

    #[test]
    fn warms_when_idle_active_and_interval_elapsed() {
        let state = session_with_active_subagent(10.0, 20.0);
        let mut ep = Episode::default();
        // now = 300: main idle 290s (>=270), subagent active, interval elapsed.
        let d = evaluate(&state, &mut ep, &cfg(true), 300.0);
        assert_eq!(
            d,
            Decision::Warm(WarmJobMeta {
                lineage: main_id(),
                base_url: "https://api.anthropic.com".to_string(),
                cycle: 1,
                auth: AuthMode::Passthrough,
            })
        );
        assert!(ep.in_progress);
    }

    #[test]
    fn does_not_warm_before_idle_threshold() {
        let state = session_with_active_subagent(10.0, 20.0);
        let mut ep = Episode::default();
        // now = 100: main idle only 90s (<270).
        assert_eq!(
            evaluate(&state, &mut ep, &cfg(true), 100.0),
            Decision::Nothing
        );
    }

    #[test]
    fn does_not_warm_non_warm_route() {
        let state = session_with_active_subagent(10.0, 20.0);
        let mut ep = Episode::default();
        assert_eq!(
            evaluate(&state, &mut ep, &cfg(false), 300.0),
            Decision::Nothing
        );
    }

    #[test]
    fn no_subagent_resets_and_does_nothing() {
        let mut s = SessionState::new("s".into());
        let main = main_body();
        let mid = LineageId::from_request_body(&main);
        s.on_request(mid.clone(), main, HeaderMap::new(), "anthropic", 0.0);
        s.on_response(&mid, 10.0);
        let mut ep = Episode {
            warm_count: 2,
            main_request_count: Some(1),
            ..Default::default()
        };
        assert_eq!(evaluate(&s, &mut ep, &cfg(true), 300.0), Decision::Nothing);
        assert_eq!(ep.warm_count, 0, "episode reset when subagent inactive");
        assert_eq!(ep.main_request_count, None);
    }

    #[test]
    fn resume_detected_when_main_sends_new_request() {
        let mut state = session_with_active_subagent(10.0, 20.0);
        let mut ep = Episode::default();
        // First tick starts the episode (records main_request_count = 1).
        let _ = evaluate(&state, &mut ep, &cfg(true), 300.0);
        assert_eq!(ep.main_request_count, Some(1));
        ep.in_progress = false;
        ep.warm_count = 1;
        // Main sends another real request → request_count becomes 2 (a resume).
        state.on_request(main_id(), main_body(), HeaderMap::new(), "anthropic", 305.0);
        let d = evaluate(&state, &mut ep, &cfg(true), 306.0);
        assert_eq!(d, Decision::Resume { lineage: main_id() });
        assert_eq!(ep.warm_count, 0, "episode reset on resume");
        assert_eq!(ep.main_request_count, None);
    }

    #[test]
    fn cap_reached_emits_once_then_nothing() {
        let state = session_with_active_subagent(10.0, 20.0);
        let mut ep = Episode {
            warm_count: 4,
            main_request_count: Some(1),
            ..Default::default()
        };
        let d = evaluate(&state, &mut ep, &cfg(true), 300.0);
        assert_eq!(
            d,
            Decision::Cap {
                lineage: main_id(),
                cycle: 4
            }
        );
        assert!(ep.cap_emitted);
        // Second time: nothing.
        assert_eq!(
            evaluate(&state, &mut ep, &cfg(true), 305.0),
            Decision::Nothing
        );
    }

    #[test]
    fn interval_guard_blocks_second_warm_too_soon() {
        let state = session_with_active_subagent(10.0, 20.0);
        let mut ep = Episode::default();
        // Warm once at t=300.
        assert!(matches!(
            evaluate(&state, &mut ep, &cfg(true), 300.0),
            Decision::Warm(_)
        ));
        ep.in_progress = false;
        ep.last_warm_sent = 300.0;
        ep.warm_count = 1;
        // t=400: only 100s since last warm (<270) → nothing.
        assert_eq!(
            evaluate(&state, &mut ep, &cfg(true), 400.0),
            Decision::Nothing
        );
        // t=580: 280s since last warm → warm again.
        assert!(matches!(
            evaluate(&state, &mut ep, &cfg(true), 580.0),
            Decision::Warm(_)
        ));
    }

    #[test]
    fn build_warm_request_shapes_body() {
        let body = json!({
            "model": "claude-sonnet-5",
            "max_tokens": 4096,
            "stream": true,
            "output_config": {"format": "json"},
            "system": "keep me",
            "tools": [{"name": "Read"}],
        });
        let warm = build_warm_request(&body);
        assert_eq!(warm["max_tokens"], 1);
        assert_eq!(warm["stream"], false);
        assert!(warm.get("output_config").is_none());
        // Cacheable prefix preserved.
        assert_eq!(warm["system"], "keep me");
        assert_eq!(warm["tools"], json!([{"name": "Read"}]));
        assert_eq!(warm["model"], "claude-sonnet-5");
    }
}
