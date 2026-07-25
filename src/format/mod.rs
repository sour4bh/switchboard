//! Wire-format adapters.
//!
//! Each adapter converts between one provider's request/response shape and the
//! neutral [`crate::ir`] types. Adding a format means adding one module here,
//! not N new pairwise translators.
//!
//! Every adapter exposes the same four capabilities:
//!
//! - `parse_request(&Value) -> ChatRequest` — read an incoming request
//! - `render_request(&ChatRequest) -> Value` — write a request for this upstream
//! - `StreamParser` — feed response bytes incrementally, emit [`RespEvent`]s
//! - `StreamRenderer` — turn [`RespEvent`]s into this format's SSE frames, and
//!   a non-streaming body
//!
//! [`RespEvent`]: crate::ir::RespEvent

pub mod anthropic;
pub mod openai_chat;
pub mod openai_responses;

use serde_json::Value;

use crate::config::WireFormat;
use crate::ir::{ChatRequest, RespEvent};

/// Incremental response parser: fed raw body bytes as they stream, yields IR
/// events. Implementations must tolerate chunk boundaries falling anywhere.
pub trait StreamParser {
    /// Feed the next chunk, returning any events it completed.
    fn feed(&mut self, chunk: &[u8]) -> Vec<RespEvent>;
    /// Flush at end of body (non-streaming formats parse here).
    fn finish(&mut self) -> Vec<RespEvent>;
}

/// Turns IR events into a target format's wire bytes.
pub trait StreamRenderer {
    /// SSE frames for one event (may be empty, or several).
    fn render(&mut self, event: &RespEvent) -> Vec<String>;
    /// Trailing frames after the last event (e.g. OpenAI's `data: [DONE]`).
    fn finish(&mut self) -> Vec<String>;
}

/// Parse a request body in the given format.
pub fn parse_request(format: WireFormat, body: &Value) -> ChatRequest {
    match format {
        WireFormat::Anthropic => anthropic::parse_request(body),
        WireFormat::OpenaiChat => openai_chat::parse_request(body),
        WireFormat::OpenaiResponses => openai_responses::parse_request(body),
    }
}

/// Render a request body in the given format.
pub fn render_request(format: WireFormat, req: &ChatRequest) -> Value {
    match format {
        WireFormat::Anthropic => anthropic::render_request(req),
        WireFormat::OpenaiChat => openai_chat::render_request(req),
        WireFormat::OpenaiResponses => openai_responses::render_request(req),
    }
}

/// A streaming parser for responses in the given format.
pub fn stream_parser(format: WireFormat) -> Box<dyn StreamParser + Send> {
    match format {
        WireFormat::Anthropic => Box::new(anthropic::Parser::new()),
        WireFormat::OpenaiChat => Box::new(openai_chat::Parser::new()),
        WireFormat::OpenaiResponses => Box::new(openai_responses::Parser::new()),
    }
}

/// A streaming renderer for responses in the given format. `model` is echoed
/// into frames that carry it.
pub fn stream_renderer(
    format: WireFormat,
    model: String,
    streaming: bool,
) -> Box<dyn StreamRenderer + Send> {
    match format {
        WireFormat::Anthropic => Box::new(anthropic::Renderer::new(model, streaming)),
        WireFormat::OpenaiChat => Box::new(openai_chat::Renderer::new(model, streaming)),
        WireFormat::OpenaiResponses => Box::new(openai_responses::Renderer::new(model, streaming)),
    }
}

// ---- Shared helpers for adapters -------------------------------------------

/// Split an SSE byte stream into complete lines, carrying an incomplete tail.
/// Chunk boundaries may fall anywhere, so only whole lines are surfaced.
#[derive(Default)]
pub(crate) struct LineBuffer {
    buf: Vec<u8>,
}

impl LineBuffer {
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut end = pos;
            if end > 0 && self.buf[end - 1] == b'\r' {
                end -= 1;
            }
            if let Ok(line) = std::str::from_utf8(&self.buf[..end]) {
                lines.push(line.to_string());
            }
            self.buf.drain(..=pos);
        }
        lines
    }
}

/// The JSON payload of an SSE `data:` line, if it is one and it parses.
pub(crate) fn sse_data(line: &str) -> Option<Value> {
    let rest = line.strip_prefix("data:")?.trim();
    serde_json::from_str(rest).ok()
}

pub(crate) fn u64_at(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_buffer_handles_split_and_crlf() {
        let mut lb = LineBuffer::default();
        // A line split across chunks surfaces only once complete.
        assert!(lb.push(b"par").is_empty());
        assert_eq!(lb.push(b"tial\r\nnext\n"), vec!["partial", "next"]);
        // An unterminated tail is held back rather than surfaced early.
        assert!(lb.push(b"tail").is_empty());
        assert_eq!(lb.push(b"-end\n"), vec!["tail-end"]);
    }

    #[test]
    fn sse_data_parses_only_data_lines() {
        assert_eq!(sse_data("data: {\"a\":1}").unwrap()["a"], 1);
        assert!(sse_data("event: message_start").is_none());
        assert!(sse_data("data: not-json").is_none());
        assert!(sse_data(": comment").is_none());
    }
}
