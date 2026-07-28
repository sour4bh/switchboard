use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use bytes::Bytes;
use http::header::{ACCEPT_ENCODING, CONNECTION, CONTENT_TYPE, HeaderMap};
use http::{HeaderValue, StatusCode, Uri};
use serde_json::Value;

use crate::auth::pool::NoAccount;
use crate::auth::quota;
use crate::auth::store::Provider;
use crate::config::{AuthMode, WireFormat};
use crate::eventlog::Event;
use crate::lineage::{LineageId, extract_session_id};
use crate::state::{AppState, unix_now};
use crate::tee::{Finalizer, TeeBody};
use crate::translate::{self, TranslatingBody};

/// Cap on a buffered request body. Claude Code request bodies are multi-MB
/// (full conversation history); 64 MiB is comfortably above any real request
/// while still bounding memory against a hostile client.
const MAX_BODY: usize = 64 * 1024 * 1024;

/// The one endpoint we observe. Exact-match (not prefix): `/v1/messages/count_tokens`
/// and everything else pass through unobserved.
const MESSAGES_PATH: &str = "/v1/messages";

/// RFC 9110 hop-by-hop headers, never forwarded end-to-end. The `Connection`
/// header may additionally *name* headers that are hop-by-hop for this message;
/// those are stripped dynamically (see `connection_named`).
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Build the proxy router: a single catch-all forwarding every request to the
/// routed upstream, observing `/v1/messages` traffic along the way.
pub fn router(state: AppState) -> Router {
    Router::new()
        // /status is not an Anthropic API path, so it never collides with proxied
        // traffic; explicit route wins over the fallback.
        .route("/status", get(status_handler))
        // Served locally: the answer is switchboard's own routing table, which no
        // single upstream can report.
        .route("/v1/models", get(models_handler))
        // DefaultBodyLimit::disable(): axum's 2 MiB default would 413 real requests.
        // We bound the body ourselves in the handler via MAX_BODY.
        .fallback(proxy_handler)
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

async fn status_handler(State(app): State<AppState>) -> Json<crate::stats::StatusSnapshot> {
    Json(crate::stats::status_snapshot(&app))
}

/// OpenAI-shaped model list: every model name switchboard can route, which is
/// the union of the routing rules' literal patterns and the alias keys. A
/// wildcard pattern names no specific model and is skipped.
async fn models_handler(State(app): State<AppState>) -> Json<Value> {
    let cfg = app.cfg();
    let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for rule in &cfg.rules {
        let pattern = rule.pattern.as_str();
        if !pattern.contains('*') {
            names.insert(pattern.to_string());
        }
    }
    for route in cfg.routes.values() {
        names.extend(route.models.keys().cloned());
    }
    let data: Vec<Value> = names
        .into_iter()
        .map(|id| {
            let (route_name, _) = cfg.pick_route(&id);
            serde_json::json!({
                "id": id,
                "object": "model",
                "owned_by": route_name,
            })
        })
        .collect();
    Json(serde_json::json!({"object": "list", "data": data}))
}

async fn proxy_handler(State(app): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();

    let body_bytes = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("failed to read request body: {e}"),
            );
        }
    };

    // Parse once for routing + observation. Non-JSON bodies route via the '*' rule.
    let parsed: Option<Value> = serde_json::from_slice(&body_bytes).ok();
    let model = parsed
        .as_ref()
        .and_then(|v| v.get("model").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_default();

    // Which client-facing format this path speaks, if it is a chat endpoint.
    let ingress = ingress_format(parts.uri.path());

    // Observe only exact /v1/messages requests that carry a session id. Session
    // identity comes from Anthropic's metadata.user_id, which the OpenAI surfaces
    // have no equivalent of — so those are routed and translated but not tracked
    // per session.
    let observed: Option<(String, LineageId)> = if parts.uri.path() == MESSAGES_PATH {
        parsed
            .as_ref()
            .and_then(|v| extract_session_id(v).map(|sid| (sid, LineageId::from_request_body(v))))
    } else {
        None
    };

    // Route selection (owned copies so the cfg borrow is released here).
    let (route_name, base_url, egress, route) = {
        let (name, route) = app.cfg().pick_route(&model);
        (
            name.to_string(),
            route.base_url.clone(),
            route.format,
            route.clone(),
        )
    };
    app.route_hit(&route_name);

    // Translate only when the client's format differs from the upstream's. An
    // identity pair forwards the original bytes untouched, which is what keeps
    // prompt caching and every provider-specific field intact.
    let translating = match (ingress, parsed.as_ref()) {
        (Some(ingress), Some(_)) => ingress != egress,
        _ => false,
    };

    let (url, out_body) = if translating {
        let ingress = ingress.expect("translating implies a known ingress format");
        let body = parsed
            .as_ref()
            .expect("translating implies a parsed JSON body");
        let (translated, path) = translate::request(ingress, &route, body);
        (
            format!("{base_url}{path}"),
            Bytes::from(translated.to_string()),
        )
    } else {
        (
            format!("{base_url}{}", path_and_query(&parts.uri)),
            body_bytes.clone(),
        )
    };

    let mut req_headers = filter_request_headers(&parts.headers);
    if observed.is_some() || translating {
        // Force identity so the response body can be parsed (for usage, or to
        // re-encode it). Unobserved passthrough keeps whatever the client
        // negotiated.
        req_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    }
    if translating {
        // The body was re-encoded, so any length the client sent is now wrong and
        // its content-type may not match the upstream's format.
        req_headers.remove(http::header::CONTENT_LENGTH);
        req_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        strip_foreign_provider_headers(&mut req_headers);
    }

    let body_arc = parsed.map(Arc::new);

    // Record the request (in_flight++) and emit first-sight events before sending.
    if let Some((sid, lineage)) = &observed {
        let now = unix_now();
        let arc = body_arc
            .clone()
            .expect("observed request implies a parsed JSON body");
        let obs = app.observe_request(sid, lineage, arc, req_headers.clone(), &route_name, now);
        if obs.new_session {
            app.emit(
                sid,
                lineage,
                Event::SessionStart {
                    session_id: sid.clone(),
                },
            );
        }
        if obs.new_lineage {
            app.emit(
                sid,
                lineage,
                Event::LineageSeen {
                    has_tools: obs.has_tools,
                },
            );
        }
    }

    // Managed routes swap the client's credential for one switchboard owns, and
    // may retry on a different account if this one is rate-limited.
    let session_for_pool = observed.as_ref().map(|(sid, _)| sid.clone());
    let mut account: Option<String> = None;
    if let AuthMode::Managed { provider } = route.auth {
        match select_account(
            &app,
            provider,
            session_for_pool.as_deref(),
            &mut req_headers,
        ) {
            Ok(label) => account = Some(label),
            Err(response) => {
                // No usable account: fail the request rather than fall back to the
                // client's own credential, which would silently bill the wrong
                // subscription.
                if let Some((sid, lineage)) = &observed {
                    app.observe_response(sid, lineage, unix_now());
                }
                return *response;
            }
        }
    }

    let mut sent = app
        .http()
        .request(parts.method.clone(), &url)
        .headers(req_headers.clone())
        .body(out_body.clone())
        .send()
        .await;

    // One failover attempt on a rate-limited managed account. This is the single
    // sanctioned POST retry: a 429 means the upstream did no work, so replaying
    // cannot double-execute anything.
    if let (AuthMode::Managed { provider }, Some(failed)) = (route.auth, account.clone())
        && let Ok(resp) = &sent
        && is_account_rate_limited(resp.status())
    {
        let retry_at = quota::retry_at(resp.headers(), unix_now());
        app.lock_pool().mark_exhausted(&failed, retry_at);
        if let Some(next) = failover_account(
            &app,
            provider,
            session_for_pool.as_deref(),
            &failed,
            &mut req_headers,
        ) {
            tracing::info!(
                from = failed,
                to = next,
                status = resp.status().as_u16(),
                "account rate-limited; retrying on another account"
            );
            if let Some((sid, lineage)) = &observed {
                app.emit(
                    sid,
                    lineage,
                    Event::AccountSwitched {
                        from: failed,
                        to: next.clone(),
                        reason: "rate_limited".to_string(),
                    },
                );
            }
            account = Some(next.clone());
            sent = app
                .http()
                .request(parts.method.clone(), &url)
                .headers(req_headers)
                .body(out_body)
                .send()
                .await;
            // If the retry is limited too, mark that account as well —
            // otherwise it stays "usable" and every later request pays
            // another upstream round trip to rediscover the limit.
            if let Ok(retry_resp) = &sent
                && is_account_rate_limited(retry_resp.status())
            {
                let until = quota::retry_at(retry_resp.headers(), unix_now());
                app.lock_pool().mark_exhausted(&next, until);
            }
        }
    }

    // Learn this account's remaining capacity from whatever the upstream said.
    if let (Some(label), Ok(resp)) = (&account, &sent)
        && let Some(quota) = quota::from_headers(resp.headers())
    {
        app.lock_pool().update_quota(label, quota);
    }

    match sent {
        Ok(resp) => {
            if translating {
                let ingress = ingress.expect("translating implies a known ingress format");
                let streaming = parsed_stream_flag(&body_arc);
                translated_response(&app, resp, egress, ingress, model, streaming, observed)
            } else {
                match observed {
                    Some((sid, lineage)) => observed_response(&app, resp, sid, lineage),
                    None => streaming_response(resp),
                }
            }
        }
        Err(e) => {
            // reqwest's Display is just "error sending request for url (...)" — the
            // actual cause (DNS, refused, TLS) lives in the source chain, so walk it.
            // Without this a missing TLS backend and a downed host look identical.
            let cause = std::iter::successors(std::error::Error::source(&e), |e| e.source())
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(": ");
            let detail = if cause.is_empty() {
                e.to_string()
            } else {
                format!("{e}: {cause}")
            };
            tracing::warn!(route = route_name, url = %url, error = %detail, "upstream request failed");
            // On a pre-stream failure there is no tee to run: decrement in_flight
            // and record the error here so warm logic isn't poisoned.
            if let Some((sid, lineage)) = &observed {
                app.observe_response(sid, lineage, unix_now());
                app.emit(
                    sid,
                    lineage,
                    Event::UpstreamError {
                        status: None,
                        error: e.to_string(),
                    },
                );
            }
            error_response(
                StatusCode::BAD_GATEWAY,
                &format!("upstream request failed: {detail}"),
            )
        }
    }
}

/// Blind streaming response (unobserved requests): forward status + hygienic
/// headers and stream the body through untouched.
fn streaming_response(resp: reqwest::Response) -> Response {
    let status = resp.status();
    let headers = filter_response_headers(resp.headers());
    let mut response = Response::new(Body::from_stream(resp.bytes_stream()));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// Observed streaming response: identical byte forwarding, but the body is wrapped
/// in a tee that parses usage and finalizes exactly once on any termination.
fn observed_response(
    app: &AppState,
    resp: reqwest::Response,
    session_id: String,
    lineage: LineageId,
) -> Response {
    let status = resp.status();
    let headers = filter_response_headers(resp.headers());

    // An error status carries no usage, so without this the turn would be
    // indistinguishable from a successful usage-less one. Record it explicitly:
    // rate limits (429) and overloads (529) are exactly what one needs to see when
    // a session stalls, and account failover keys off them.
    if !status.is_success() {
        app.emit(
            &session_id,
            &lineage,
            Event::UpstreamError {
                status: Some(status.as_u16()),
                error: status
                    .canonical_reason()
                    .unwrap_or("upstream error")
                    .to_string(),
            },
        );
    }

    // The tee still wraps the body on an error status: it owns the in_flight
    // decrement, which must happen exactly once regardless of outcome.
    let fin = Finalizer::new(app.clone(), session_id, lineage);
    let tee = TeeBody::new(Box::pin(resp.bytes_stream()), fin);
    let mut response = Response::new(Body::from_stream(tee));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// Translated streaming response: the upstream's format in, the client's out.
/// Headers are rebuilt rather than forwarded — the upstream's `content-length`
/// and `content-type` describe a body we are replacing.
fn translated_response(
    app: &AppState,
    resp: reqwest::Response,
    egress: WireFormat,
    ingress: WireFormat,
    model: String,
    streaming: bool,
    observed: Option<(String, LineageId)>,
) -> Response {
    let status = resp.status();
    if !status.is_success() {
        if let Some((sid, lineage)) = &observed {
            app.observe_response(sid, lineage, unix_now());
            app.emit(
                sid,
                lineage,
                Event::UpstreamError {
                    status: Some(status.as_u16()),
                    error: status
                        .canonical_reason()
                        .unwrap_or("upstream error")
                        .to_string(),
                },
            );
        }
        // An error body is in the upstream's error shape, not a chat response;
        // pass it through as-is rather than pushing it through a translator that
        // would find no events in it.
        return streaming_response(resp);
    }

    let fin = observed.map(|(sid, lineage)| Finalizer::new(app.clone(), sid, lineage));
    let body = TranslatingBody::new(
        Box::pin(resp.bytes_stream()),
        egress,
        ingress,
        model,
        streaming,
        fin,
    );

    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        if streaming {
            HeaderValue::from_static("text/event-stream")
        } else {
            HeaderValue::from_static("application/json")
        },
    );
    response
}

/// Whether this response means *this account* is out of quota, so the request can
/// be safely replayed on another one (a rate-limited request consumed nothing).
///
/// Deliberately 429 only. A 529 is the API reporting global overload, not an
/// account limit: failing over cannot help, and marking accounts spent for the
/// backoff window would take switchboard offline over a transient upstream blip.
/// 529 is passed through so the client's own retry logic handles it.
fn is_account_rate_limited(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
}

/// Pick a managed account and write its credential into `headers`, replacing the
/// client's. On failure returns the response to send instead.
fn select_account(
    app: &AppState,
    provider: Provider,
    session_id: Option<&str>,
    headers: &mut HeaderMap,
) -> Result<String, Box<Response>> {
    let mut pool = app.lock_pool();
    match pool.select(provider, session_id, unix_now()) {
        Ok(account) => {
            account.credential.apply_to(headers);
            Ok(account.label.clone())
        }
        Err(NoAccount::NoneConfigured) => Err(Box::new(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!(
                "route uses auth = \"managed\" but no {} account is configured; \
                 run `switchboard accounts import` or `accounts add`",
                provider.as_str()
            ),
        ))),
        Err(NoAccount::AllUnusable) => {
            // Surface a 429 so the client's own backoff applies, and say when the
            // soonest account frees up.
            let soonest = pool
                .accounts()
                .iter()
                .filter(|a| a.credential.provider == provider)
                .filter_map(|a| a.exhausted_until)
                .fold(None, |acc: Option<f64>, u| {
                    Some(acc.map_or(u, |a: f64| a.min(u)))
                });
            let wait = soonest
                .map(|until| (until - unix_now()).max(0.0).ceil() as u64)
                .unwrap_or(0);
            let mut response = error_response(
                StatusCode::TOO_MANY_REQUESTS,
                &format!(
                    "every {} account is rate-limited or expired",
                    provider.as_str()
                ),
            );
            if wait > 0
                && let Ok(v) = HeaderValue::from_str(&wait.to_string())
            {
                response.headers_mut().insert("retry-after", v);
            }
            Err(Box::new(response))
        }
    }
}

/// Swap in a different account's credential after `failed` was rate-limited.
fn failover_account(
    app: &AppState,
    provider: Provider,
    session_id: Option<&str>,
    failed: &str,
    headers: &mut HeaderMap,
) -> Option<String> {
    let mut pool = app.lock_pool();
    let account = pool
        .failover(provider, session_id, failed, unix_now())
        .ok()?;
    account.credential.apply_to(headers);
    Some(account.label.clone())
}

/// Provider-scoped request headers, stripped when a request crosses formats.
///
/// A client speaking one provider's format sends that provider's credential and
/// version headers. Forwarding them to a *different* provider would leak the
/// credential to a third party (a Claude Code user's `x-api-key` reaching an
/// OpenAI-compatible host, say) while being meaningless there. `authorization`
/// is deliberately NOT in this list: `Bearer` is the one form both providers
/// accept, so it stays as the cross-provider credential channel.
const PROVIDER_SCOPED_HEADERS: &[&str] = &[
    "x-api-key",
    "anthropic-version",
    "anthropic-beta",
    "anthropic-dangerous-direct-browser-access",
    "openai-organization",
    "openai-project",
    "openai-beta",
];

fn strip_foreign_provider_headers(headers: &mut HeaderMap) {
    for name in PROVIDER_SCOPED_HEADERS {
        headers.remove(*name);
    }
}

/// Which client-facing wire format a request path speaks, if it is a chat
/// endpoint. Exact matches only — `/v1/messages/count_tokens` is not a chat
/// request and must never be translated or observed.
fn ingress_format(path: &str) -> Option<WireFormat> {
    match path {
        "/v1/messages" => Some(WireFormat::Anthropic),
        "/v1/chat/completions" => Some(WireFormat::OpenaiChat),
        "/v1/responses" => Some(WireFormat::OpenaiResponses),
        _ => None,
    }
}

/// Whether the client asked for a streamed response.
fn parsed_stream_flag(body: &Option<Arc<Value>>) -> bool {
    body.as_ref()
        .and_then(|v| v.get("stream"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn error_response(status: StatusCode, message: &str) -> Response {
    // Anthropic-shaped error envelope so SDK clients surface it cleanly.
    let body = serde_json::json!({
        "type": "error",
        "error": {"type": "api_error", "message": message},
    })
    .to_string();
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// The origin-form path+query of a proxied request URI, e.g. `/v1/messages?beta=true`.
fn path_and_query(uri: &Uri) -> &str {
    uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/")
}

fn is_hop_by_hop(name: &str) -> bool {
    HOP_BY_HOP.contains(&name)
}

/// Lowercased header names listed in the message's `Connection` header value.
fn connection_named(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    for val in headers.get_all(CONNECTION).iter() {
        if let Ok(s) = val.to_str() {
            for token in s.split(',') {
                let t = token.trim().to_ascii_lowercase();
                if !t.is_empty() {
                    out.push(t);
                }
            }
        }
    }
    out
}

/// Request headers forwarded upstream: drop hop-by-hop, Connection-named,
/// and host/content-length/expect (reqwest sets host + content-length; expect
/// 100-continue would stall the proxied POST).
fn filter_request_headers(src: &HeaderMap) -> HeaderMap {
    let conn = connection_named(src);
    let mut out = HeaderMap::new();
    for (name, value) in src.iter() {
        let n = name.as_str();
        if is_hop_by_hop(n) || conn.iter().any(|c| c == n) {
            continue;
        }
        if matches!(n, "host" | "content-length" | "expect") {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// Response headers forwarded to the client: drop hop-by-hop and Connection-named
/// only. content-length is preserved (body is byte-identical).
fn filter_response_headers(src: &HeaderMap) -> HeaderMap {
    let conn = connection_named(src);
    let mut out = HeaderMap::new();
    for (name, value) in src.iter() {
        let n = name.as_str();
        if is_hop_by_hop(n) || conn.iter().any(|c| c == n) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.append(
                http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        m
    }

    #[test]
    fn strips_static_hop_by_hop_from_request() {
        let src = hm(&[
            ("authorization", "Bearer x"),
            ("transfer-encoding", "chunked"),
            ("keep-alive", "timeout=5"),
            ("upgrade", "h2c"),
            ("content-type", "application/json"),
        ]);
        let out = filter_request_headers(&src);
        assert!(out.contains_key("authorization"));
        assert!(out.contains_key("content-type"));
        assert!(!out.contains_key("transfer-encoding"));
        assert!(!out.contains_key("keep-alive"));
        assert!(!out.contains_key("upgrade"));
    }

    #[test]
    fn strips_connection_named_headers_both_directions() {
        let src = hm(&[
            ("connection", "x-custom, close"),
            ("x-custom", "secret"),
            ("content-type", "text/event-stream"),
        ]);
        let req = filter_request_headers(&src);
        assert!(!req.contains_key("x-custom"));
        assert!(!req.contains_key("connection"));
        assert!(req.contains_key("content-type"));

        let resp = filter_response_headers(&src);
        assert!(!resp.contains_key("x-custom"));
        assert!(!resp.contains_key("connection"));
        assert!(resp.contains_key("content-type"));
    }

    #[test]
    fn drops_host_content_length_expect_from_request_only() {
        let src = hm(&[
            ("host", "127.0.0.1:4141"),
            ("content-length", "123"),
            ("expect", "100-continue"),
            ("x-api-key", "sk-abc"),
        ]);
        let req = filter_request_headers(&src);
        assert!(!req.contains_key("host"));
        assert!(!req.contains_key("content-length"));
        assert!(!req.contains_key("expect"));
        assert!(req.contains_key("x-api-key"));

        let resp = filter_response_headers(&hm(&[("content-length", "123")]));
        assert!(resp.contains_key("content-length"));
    }

    #[test]
    fn path_and_query_preserves_query() {
        let uri: Uri = "/v1/messages?beta=true".parse().unwrap();
        assert_eq!(path_and_query(&uri), "/v1/messages?beta=true");
        let bare: Uri = "/v1/messages".parse().unwrap();
        assert_eq!(path_and_query(&bare), "/v1/messages");
    }
}
