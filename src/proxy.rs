use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use http::header::{HeaderMap, ACCEPT_ENCODING, CONNECTION, CONTENT_TYPE};
use http::{HeaderValue, StatusCode, Uri};
use serde_json::Value;

use crate::eventlog::Event;
use crate::lineage::{extract_session_id, LineageId};
use crate::state::{unix_now, AppState};
use crate::tee::{Finalizer, TeeBody};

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
        // DefaultBodyLimit::disable(): axum's 2 MiB default would 413 real requests.
        // We bound the body ourselves in the handler via MAX_BODY.
        .fallback(proxy_handler)
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

async fn status_handler(State(app): State<AppState>) -> Json<crate::stats::StatusSnapshot> {
    Json(crate::stats::status_snapshot(&app))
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

    // Observe only exact /v1/messages requests that carry a session id.
    let observed: Option<(String, LineageId)> = if parts.uri.path() == MESSAGES_PATH {
        parsed
            .as_ref()
            .and_then(|v| extract_session_id(v).map(|sid| (sid, LineageId::from_request_body(v))))
    } else {
        None
    };

    // Route selection (owned copies so `route` borrow of cfg is released here).
    let (route_name, base_url) = {
        let (name, route) = app.cfg().pick_route(&model);
        (name.to_string(), route.base_url.clone())
    };
    app.route_hit(&route_name);
    let url = format!("{base_url}{}", path_and_query(&parts.uri));

    let mut req_headers = filter_request_headers(&parts.headers);
    if observed.is_some() {
        // Force identity so the tee sees an uncompressed body. Unobserved requests
        // keep whatever the client negotiated (pure passthrough).
        req_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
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

    let sent = app
        .http()
        .request(parts.method.clone(), &url)
        .headers(req_headers)
        .body(body_bytes)
        .send()
        .await;

    match sent {
        Ok(resp) => match observed {
            Some((sid, lineage)) => observed_response(&app, resp, sid, lineage),
            None => streaming_response(resp),
        },
        Err(e) => {
            tracing::warn!(route = route_name, url = %url, error = %e, "upstream request failed");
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
                &format!("upstream request failed: {e}"),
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
