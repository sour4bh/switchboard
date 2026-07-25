use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::Stream;

use crate::eventlog::Event;
use crate::lineage::LineageId;
use crate::state::{AppState, unix_now};
use crate::usage::UsageParser;

/// Records the completion of one observed response: decrements in_flight and
/// emits the parsed usage (or nothing, if the response carried none). Owned by a
/// TeeBody and run exactly once — on clean EOF, upstream stream error, or client
/// disconnect — via `TeeBody`'s Drop.
pub struct Finalizer {
    app: AppState,
    session_id: String,
    lineage: LineageId,
}

impl Finalizer {
    pub fn new(app: AppState, session_id: String, lineage: LineageId) -> Finalizer {
        Finalizer {
            app,
            session_id,
            lineage,
        }
    }

    /// Record the response's completion. Called by the passthrough tee and by
    /// the translating body, both exactly once per request.
    pub(crate) fn complete(self, usage: Option<crate::usage::Usage>) {
        let now = unix_now();
        // Always decrement in_flight first; a leak here permanently poisons the
        // warm logic (fakes idle/active).
        self.app
            .observe_response(&self.session_id, &self.lineage, now);
        if let Some(usage) = usage {
            self.app
                .emit(&self.session_id, &self.lineage, Event::Usage { usage });
        }
    }
}

type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

/// A response body that streams upstream bytes to the client untouched while
/// feeding each chunk to a usage parser. The Finalizer runs exactly once from
/// whichever termination happens first — normal end (poll returns None), an
/// upstream stream error, or the body being dropped mid-stream (client
/// disconnect). The take-once Options make double-finalize structurally
/// impossible.
pub struct TeeBody {
    inner: ByteStream,
    parser: Option<UsageParser>,
    fin: Option<Finalizer>,
}

impl TeeBody {
    pub fn new(inner: ByteStream, fin: Finalizer) -> TeeBody {
        TeeBody {
            inner,
            parser: Some(UsageParser::new()),
            fin: Some(fin),
        }
    }

    fn finalize(&mut self) {
        if let (Some(parser), Some(fin)) = (self.parser.take(), self.fin.take()) {
            fin.complete(parser.finish());
        }
    }
}

impl Stream for TeeBody {
    type Item = Result<Bytes, reqwest::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // TeeBody is Unpin (boxed inner + plain Options), so get_mut is safe.
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if let Some(parser) = this.parser.as_mut() {
                    parser.feed(&chunk);
                }
                // Client delivery is never delayed by observation.
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(e))) => {
                this.finalize();
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(None) => {
                this.finalize();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for TeeBody {
    fn drop(&mut self) {
        // Covers client disconnect and shutdown abort: the body is dropped before
        // reaching EOF, but in_flight must still be decremented and any partial
        // usage recorded.
        self.finalize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use bytes::Bytes;
    use futures::StreamExt;
    use serde_json::json;

    use crate::config::{Config, Glob, LogsCfg, Route, Rule, WarmingCfg};
    use crate::eventlog::spawn_event_writer;

    fn test_app() -> AppState {
        let mut routes = BTreeMap::new();
        routes.insert(
            "up".into(),
            Route {
                base_url: "http://upstream.invalid".into(),
                ..Default::default()
            },
        );
        let cfg = Config {
            listen: "127.0.0.1:4141".parse().unwrap(),
            routes,
            rules: vec![Rule {
                pattern: Glob::new("*"),
                route: "up".into(),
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
                dir: std::env::temp_dir(),
                summary_flush_interval_sec: 15.0,
                session_idle_timeout_sec: 1800.0,
            },
        };
        let (writer, _join) = spawn_event_writer(std::env::temp_dir());
        AppState::new(cfg, writer).unwrap()
    }

    #[tokio::test]
    async fn drop_midstream_finalizes_partial_usage_and_decrements_inflight() {
        let app = test_app();
        let sid = "sess-drop";
        let body = Arc::new(json!({"model": "m", "tools": [{"name": "Read"}]}));
        let lineage = LineageId::from_request_body(&body);
        app.observe_request(
            sid,
            &lineage,
            body,
            http::HeaderMap::new(),
            "up",
            unix_now(),
        );

        // A stream that yields message_start (input/cache usage, no output yet) then
        // hangs forever — modelling a client that disconnects mid-response.
        let msg_start: &[u8] = b"event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":7,\"cache_read_input_tokens\":70,\"cache_creation_input_tokens\":0}}}\n\n";
        let inner = futures::stream::once(async move {
            Ok::<Bytes, reqwest::Error>(Bytes::from_static(msg_start))
        })
        .chain(futures::stream::pending::<Result<Bytes, reqwest::Error>>());

        let fin = Finalizer::new(app.clone(), sid.to_string(), lineage.clone());
        let mut tee = TeeBody::new(Box::pin(inner), fin);
        let _first = tee.next().await.unwrap().unwrap(); // feed message_start
        drop(tee); // client disconnect → Drop::finalize runs synchronously

        let sessions = app.lock_sessions();
        let entry = sessions.get(sid).unwrap();
        assert_eq!(
            entry.state.lineage(&lineage).unwrap().in_flight,
            0,
            "in_flight must be decremented on mid-stream drop"
        );
        assert_eq!(entry.usage_totals.uncached_input, 7);
        assert_eq!(entry.usage_totals.cache_read, 70);
        assert_eq!(
            entry.usage_totals.output, 0,
            "partial usage: no output_tokens seen before disconnect"
        );
    }
}
