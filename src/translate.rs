//! Cross-format translation.
//!
//! Only used when the ingress surface's format differs from the routed
//! upstream's. When they match, the proxy forwards bytes verbatim and this
//! module is never touched — that invariant is what keeps identity traffic
//! (and therefore prompt caching) exactly as the client sent it.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::Stream;
use serde_json::Value;

use crate::config::{Route, WireFormat};
use crate::format::{self, StreamParser, StreamRenderer};
use crate::ir::{RespEvent, TokenUsage};
use crate::tee::Finalizer;
use crate::usage::Usage;

/// Translate a request body from `ingress` to the route's format, applying the
/// route's model alias. Returns the new body and the upstream path to post it to
/// (each format has its own endpoint).
pub fn request(ingress: WireFormat, route: &Route, body: &Value) -> (Value, &'static str) {
    let mut req = format::parse_request(ingress, body);
    req.model = route.map_model(&req.model).to_string();
    // `passthrough` carries the source format's unmodeled top-level fields so a
    // same-format round trip loses nothing. Crossing formats it must be dropped:
    // the target provider rejects fields it does not know (Anthropic 400s on
    // Codex's `store`/`previous_response_id`, OpenAI 400s on `container`), so
    // replaying them would fail every crossing request outright.
    req.passthrough.clear();
    (
        format::render_request(route.format, &req),
        route.format.endpoint_path(),
    )
}

fn to_usage(t: &TokenUsage) -> Usage {
    Usage {
        uncached_input: t.input,
        cache_read: t.cache_read,
        cache_creation: t.cache_creation,
        output: t.output,
    }
}

type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

/// A response body that reads the upstream's format and emits the client's.
///
/// Unlike [`crate::tee::TeeBody`] (which passes bytes through untouched), this
/// re-encodes: upstream bytes → IR events → client frames. Usage comes from the
/// IR events rather than a byte-level parser, so it works for every format.
/// The finalizer runs exactly once — on EOF, upstream error, or client
/// disconnect via `Drop` — same discipline as the passthrough tee.
pub struct TranslatingBody {
    inner: ByteStream,
    parser: Box<dyn StreamParser + Send>,
    renderer: Box<dyn StreamRenderer + Send>,
    fin: Option<Finalizer>,
    usage: TokenUsage,
    saw_usage: bool,
    pending: VecDeque<Bytes>,
    upstream_done: bool,
    /// How many IR events the upstream body yielded. Zero on a successful
    /// response means the body did not parse as `egress` at all — almost always
    /// a misconfigured route `format`, which would otherwise surface only as a
    /// mysteriously empty answer.
    events_seen: usize,
    egress: WireFormat,
    finalized: bool,
}

impl TranslatingBody {
    pub fn new(
        inner: ByteStream,
        egress: WireFormat,
        ingress: WireFormat,
        model: String,
        streaming: bool,
        fin: Option<Finalizer>,
    ) -> TranslatingBody {
        TranslatingBody {
            inner,
            parser: format::stream_parser(egress),
            renderer: format::stream_renderer(ingress, model, streaming),
            fin,
            usage: TokenUsage::default(),
            saw_usage: false,
            pending: VecDeque::new(),
            upstream_done: false,
            events_seen: 0,
            egress,
            finalized: false,
        }
    }

    /// Absorb IR events: track usage and queue the rendered client frames.
    fn absorb(&mut self, events: Vec<RespEvent>) {
        self.events_seen += events.len();
        for event in &events {
            match event {
                RespEvent::Start { usage, .. } | RespEvent::Stop { usage, .. } => {
                    // Later events carry more complete usage (output arrives last).
                    if *usage != TokenUsage::default() {
                        self.usage = *usage;
                        self.saw_usage = true;
                    }
                }
                _ => {}
            }
            for frame in self.renderer.render(event) {
                self.pending.push_back(Bytes::from(frame));
            }
        }
    }

    /// Run once per body, from whichever of poll-EOF / stream-error / Drop
    /// happens first. `finalized` gates the whole thing — `fin.take()` alone
    /// would still let the warning log twice, since poll-EOF and Drop both run.
    fn finalize(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        if self.upstream_done && self.events_seen == 0 {
            tracing::warn!(
                egress = self.egress.as_str(),
                "translated response yielded no events; check the route's `format` \
                 matches what the upstream actually speaks"
            );
        }
        if let Some(fin) = self.fin.take() {
            fin.complete(self.saw_usage.then(|| to_usage(&self.usage)));
        }
    }
}

impl Stream for TranslatingBody {
    type Item = Result<Bytes, reqwest::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(chunk) = this.pending.pop_front() {
                return Poll::Ready(Some(Ok(chunk)));
            }
            if this.upstream_done {
                this.finalize();
                return Poll::Ready(None);
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    let events = this.parser.feed(&chunk);
                    this.absorb(events);
                    // A chunk may complete no event (a ping, a partial line); loop
                    // rather than returning an empty frame.
                }
                Poll::Ready(Some(Err(e))) => {
                    this.upstream_done = true;
                    this.finalize();
                    return Poll::Ready(Some(Err(e)));
                }
                Poll::Ready(None) => {
                    // End of upstream body: flush the parser (non-streaming bodies
                    // parse here) and the renderer's trailer.
                    let events = this.parser.finish();
                    this.absorb(events);
                    for frame in this.renderer.finish() {
                        this.pending.push_back(Bytes::from(frame));
                    }
                    this.upstream_done = true;
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl Drop for TranslatingBody {
    fn drop(&mut self) {
        // Client disconnect mid-stream: still record what was observed.
        self.finalize();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use futures::StreamExt;
    use serde_json::json;

    use super::*;
    use crate::config::Route;

    fn route(format: WireFormat, models: &[(&str, &str)]) -> Route {
        Route {
            base_url: "http://up".into(),
            format,
            models: models
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
            ..Default::default()
        }
    }

    #[test]
    fn request_translation_maps_model_and_endpoint() {
        let body = json!({
            "model": "claude-sonnet-5",
            "max_tokens": 100,
            "system": "sys",
            "messages": [{"role": "user", "content": "hi"}],
        });
        let (out, path) = request(
            WireFormat::Anthropic,
            &route(WireFormat::OpenaiChat, &[("claude-sonnet-5", "gpt-5")]),
            &body,
        );
        assert_eq!(path, "/v1/chat/completions");
        assert_eq!(out["model"], "gpt-5");
        // Anthropic's system becomes an OpenAI system message.
        assert_eq!(out["messages"][0]["role"], "system");
        assert_eq!(out["messages"][0]["content"], "sys");
        assert_eq!(out["messages"][1]["role"], "user");
    }

    #[test]
    fn unmapped_model_passes_through() {
        let (out, _) = request(
            WireFormat::Anthropic,
            &route(WireFormat::OpenaiChat, &[("other", "x")]),
            &json!({"model": "claude-opus-5", "messages": []}),
        );
        assert_eq!(out["model"], "claude-opus-5");
    }

    #[test]
    fn crossing_drops_fields_the_target_provider_would_reject() {
        // Anthropic-only top-level fields must not reach an OpenAI upstream.
        let (out, _) = request(
            WireFormat::Anthropic,
            &route(WireFormat::OpenaiChat, &[]),
            &json!({
                "model": "claude-sonnet-5", "max_tokens": 8,
                "messages": [{"role": "user", "content": "hi"}],
                "container": "ctr_x", "mcp_servers": [{"name": "m"}], "betas": ["x"],
            }),
        );
        for leaked in ["container", "mcp_servers", "betas"] {
            assert!(out.get(leaked).is_none(), "{leaked} reached OpenAI");
        }
        // The modeled fields still translate. Text-only content is a plain
        // string on the OpenAI side, not an array of parts.
        assert_eq!(out["messages"][0]["content"], "hi");

        // And Codex's Responses statefulness must not reach Anthropic, which
        // 400s on unknown body fields.
        let (out, _) = request(
            WireFormat::OpenaiResponses,
            &route(WireFormat::Anthropic, &[]),
            &json!({
                "model": "gpt-5", "input": "hi",
                "previous_response_id": "resp_1", "store": true, "truncation": "auto",
            }),
        );
        for leaked in ["previous_response_id", "store", "truncation"] {
            assert!(out.get(leaked).is_none(), "{leaked} reached Anthropic");
        }
        assert_eq!(out["messages"][0]["content"][0]["text"], "hi");
    }

    /// Drive a TranslatingBody over one upstream body and collect client bytes.
    async fn translate_body(
        upstream: &'static str,
        egress: WireFormat,
        ingress: WireFormat,
        streaming: bool,
    ) -> String {
        let inner = futures::stream::once(async move {
            Ok::<Bytes, reqwest::Error>(Bytes::from_static(upstream.as_bytes()))
        });
        let mut body = TranslatingBody::new(
            Box::pin(inner),
            egress,
            ingress,
            "gpt-5".into(),
            streaming,
            None,
        );
        let mut out = String::new();
        while let Some(chunk) = body.next().await {
            out.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        }
        out
    }

    const OPENAI_SSE: &str = "data: {\"id\":\"c1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"id\":\"c1\",\"model\":\"gpt-5\",\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"total_tokens\":10}}\n\n\
data: [DONE]\n\n";

    #[tokio::test]
    async fn openai_stream_becomes_anthropic_sse() {
        let out = translate_body(
            OPENAI_SSE,
            WireFormat::OpenaiChat,
            WireFormat::Anthropic,
            true,
        )
        .await;
        assert!(out.contains("event: message_start"));
        assert!(out.contains("\"type\":\"text_delta\""));
        assert!(out.contains("Hello"));
        assert!(out.contains("event: message_delta"));
        assert!(out.contains("event: message_stop"));
        // Anthropic clients must not see OpenAI's terminator.
        assert!(!out.contains("[DONE]"));
    }

    const ANTHROPIC_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":5,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hey\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    #[tokio::test]
    async fn anthropic_stream_becomes_openai_chunks() {
        let out = translate_body(
            ANTHROPIC_SSE,
            WireFormat::Anthropic,
            WireFormat::OpenaiChat,
            true,
        )
        .await;
        assert!(out.contains("chat.completion.chunk"));
        assert!(out.contains("Hey"));
        assert!(out.contains("\"finish_reason\":\"stop\""));
        // OpenAI clients require the terminator.
        assert!(out.trim_end().ends_with("data: [DONE]"));
    }

    #[tokio::test]
    async fn anthropic_stream_becomes_responses_events() {
        let out = translate_body(
            ANTHROPIC_SSE,
            WireFormat::Anthropic,
            WireFormat::OpenaiResponses,
            true,
        )
        .await;
        assert!(out.contains("event: response.created"));
        assert!(out.contains("event: response.output_text.delta"));
        assert!(out.contains("Hey"));
        assert!(out.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn non_streaming_translation_emits_one_json_body() {
        let upstream = r#"{"id":"c1","object":"chat.completion","model":"gpt-5","choices":[{"index":0,"message":{"role":"assistant","content":"Hi there"},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#;
        let out = translate_body(
            upstream,
            WireFormat::OpenaiChat,
            WireFormat::Anthropic,
            false,
        )
        .await;
        let body: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(body["type"], "message");
        assert_eq!(body["content"][0]["text"], "Hi there");
        assert_eq!(body["stop_reason"], "end_turn");
        assert_eq!(body["usage"]["output_tokens"], 3);
    }

    #[tokio::test]
    async fn usage_is_observed_from_ir_events() {
        // Feed an OpenAI stream and confirm the final usage the body tracked is
        // the one from the terminal usage chunk.
        let inner = futures::stream::once(async move {
            Ok::<Bytes, reqwest::Error>(Bytes::from_static(OPENAI_SSE.as_bytes()))
        });
        let mut body = TranslatingBody::new(
            Box::pin(inner),
            WireFormat::OpenaiChat,
            WireFormat::Anthropic,
            "m".into(),
            true,
            None,
        );
        while body.next().await.is_some() {}
        assert!(body.saw_usage);
        assert_eq!(body.usage.input, 7);
        assert_eq!(body.usage.output, 3);
    }
}
