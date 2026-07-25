use serde::Serialize;
use serde_json::Value;

/// Token accounting for one upstream response. Fields mirror the Anthropic usage
/// object (uncached input, cache read, cache creation, output).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub uncached_input: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub output: u64,
}

/// Above this many buffered JSON bytes we stop accumulating and give up parsing
/// usage for a non-streaming response — the stream to the client is never affected.
const JSON_CAP: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Undetermined,
    Sse,
    Json,
}

/// Incremental usage parser fed the response body chunk-by-chunk as it streams to
/// the client. Handles the two response shapes the Messages API emits:
///
/// - **SSE** (streaming): line-buffered. `input`/`cache_*` come from the
///   `message_start` event's `message.usage`; `output_tokens` from the
///   `message_delta` event's top-level `usage`. Last write wins.
/// - **JSON** (non-streaming): the whole body is one Message object, buffered
///   (up to `JSON_CAP`) and parsed at `finish()`.
///
/// Mode is decided from the first non-whitespace byte: `{` or `[` ⇒ JSON, else SSE
/// (an SSE stream always opens with `event:`/`data:`). Malformed `data:` lines and
/// non-data lines are skipped, never fatal — the parser must never disturb the tee.
pub struct UsageParser {
    mode: Mode,
    line: Vec<u8>,
    json: Vec<u8>,
    acc: Usage,
    saw_usage: bool,
    overflow: bool,
}

impl Default for UsageParser {
    fn default() -> Self {
        UsageParser {
            mode: Mode::Undetermined,
            line: Vec::new(),
            json: Vec::new(),
            acc: Usage::default(),
            saw_usage: false,
            overflow: false,
        }
    }
}

impl UsageParser {
    pub fn new() -> UsageParser {
        UsageParser::default()
    }

    /// Feed the next raw body chunk. Never allocates unboundedly (JSON is capped)
    /// and never fails.
    pub fn feed(&mut self, chunk: &[u8]) {
        if self.mode != Mode::Undetermined {
            self.feed_decided(chunk);
            return;
        }
        // Decide on the first non-whitespace byte; discard leading whitespace.
        // All-whitespace so far leaves the mode undetermined.
        if let Some(i) = chunk.iter().position(|b| !b.is_ascii_whitespace()) {
            self.mode = match chunk[i] {
                b'{' | b'[' => Mode::Json,
                _ => Mode::Sse,
            };
            self.feed_decided(&chunk[i..]);
        }
    }

    fn feed_decided(&mut self, data: &[u8]) {
        match self.mode {
            Mode::Sse => self.feed_sse(data),
            Mode::Json => self.feed_json(data),
            Mode::Undetermined => unreachable!(),
        }
    }

    fn feed_json(&mut self, data: &[u8]) {
        if self.overflow {
            return;
        }
        if self.json.len() + data.len() > JSON_CAP {
            self.overflow = true;
            self.json.clear();
            return;
        }
        self.json.extend_from_slice(data);
    }

    fn feed_sse(&mut self, data: &[u8]) {
        self.line.extend_from_slice(data);
        while let Some(pos) = self.line.iter().position(|&b| b == b'\n') {
            let mut end = pos;
            // Strip a trailing CR (CRLF line endings).
            if end > 0 && self.line[end - 1] == b'\r' {
                end -= 1;
            }
            let line: Vec<u8> = self.line[..end].to_vec();
            self.line.drain(..=pos);
            self.process_sse_line(&line);
        }
    }

    fn process_sse_line(&mut self, line: &[u8]) {
        let Some(rest) = line.strip_prefix(b"data:") else {
            return; // event:, id:, comments, blank lines — ignored
        };
        let trimmed = trim_ascii(rest);
        let Ok(value) = serde_json::from_slice::<Value>(trimmed) else {
            return; // partial/garbage data line — skip, never fatal
        };
        self.absorb_event(&value);
    }

    /// Apply one parsed SSE event (or the final JSON body) to the accumulator,
    /// exactly as thermos does: message.usage supplies input/cache tiers,
    /// top-level usage supplies output_tokens.
    fn absorb_event(&mut self, value: &Value) {
        if let Some(u) = value.get("message").and_then(|m| m.get("usage")) {
            self.acc.uncached_input = u64_field(u, "input_tokens");
            self.acc.cache_read = u64_field(u, "cache_read_input_tokens");
            self.acc.cache_creation = u64_field(u, "cache_creation_input_tokens");
            self.saw_usage = true;
        }
        if let Some(o) = value
            .get("usage")
            .and_then(|u| u.get("output_tokens"))
            .and_then(Value::as_u64)
        {
            self.acc.output = o;
            self.saw_usage = true;
        }
    }

    /// Finalize and return the accumulated usage, or None if the response carried
    /// no usage (empty stream, error body, non-usage JSON, or an oversized body).
    pub fn finish(self) -> Option<Usage> {
        match self.mode {
            Mode::Sse => self.saw_usage.then_some(self.acc),
            Mode::Json => {
                if self.overflow {
                    return None;
                }
                let value: Value = serde_json::from_slice(&self.json).ok()?;
                // Only report usage when the body actually has a usage object.
                value.get("usage")?;
                Some(parse_usage_json(&value))
            }
            Mode::Undetermined => None,
        }
    }
}

/// Extract usage from a non-streaming JSON Message body. Missing fields default to 0.
pub fn parse_usage_json(body: &Value) -> Usage {
    match body.get("usage") {
        Some(u) => Usage {
            uncached_input: u64_field(u, "input_tokens"),
            cache_read: u64_field(u, "cache_read_input_tokens"),
            cache_creation: u64_field(u, "cache_creation_input_tokens"),
            output: u64_field(u, "output_tokens"),
        },
        None => Usage::default(),
    }
}

fn u64_field(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn trim_ascii(mut b: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = b {
        if first.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = b {
        if last.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSE: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":5,\"output_tokens\":1}}}\n\
\n\
event: ping\n\
data: {\"type\":\"ping\"}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"hi\"}}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\
\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\
\n";

    fn expected() -> Usage {
        Usage {
            uncached_input: 10,
            cache_read: 100,
            cache_creation: 5,
            output: 42,
        }
    }

    fn feed_in_chunks(bytes: &[u8], size: usize) -> Option<Usage> {
        let mut p = UsageParser::new();
        for chunk in bytes.chunks(size.max(1)) {
            p.feed(chunk);
        }
        p.finish()
    }

    #[test]
    fn sse_whole_body() {
        assert_eq!(feed_in_chunks(SSE.as_bytes(), SSE.len()), Some(expected()));
    }

    #[test]
    fn sse_one_byte_chunks() {
        assert_eq!(feed_in_chunks(SSE.as_bytes(), 1), Some(expected()));
    }

    #[test]
    fn sse_hostile_split_sizes() {
        // Every split size from 2..40 must yield the same result — this exercises
        // boundaries falling mid-`data:`, mid-JSON, and mid-CRLF.
        for size in 2..40 {
            assert_eq!(
                feed_in_chunks(SSE.as_bytes(), size),
                Some(expected()),
                "chunk size {size} produced wrong usage"
            );
        }
    }

    #[test]
    fn sse_crlf_line_endings() {
        let crlf = SSE.replace('\n', "\r\n");
        assert_eq!(feed_in_chunks(crlf.as_bytes(), 3), Some(expected()));
    }

    #[test]
    fn sse_with_leading_whitespace() {
        let padded = format!("\n\n  {SSE}");
        assert_eq!(feed_in_chunks(padded.as_bytes(), 7), Some(expected()));
    }

    #[test]
    fn sse_garbage_and_partial_data_lines_are_skipped() {
        let noisy = "event: junk\n\
data: not-json-at-all\n\
data: {\"message\":{\"usage\":{\"input_tokens\":3,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n\
: this is a comment\n\
data: {\"usage\":{\"output_tokens\":7}}\n\n";
        let got = feed_in_chunks(noisy.as_bytes(), 5).unwrap();
        assert_eq!(got.uncached_input, 3);
        assert_eq!(got.output, 7);
    }

    #[test]
    fn sse_without_any_usage_returns_none() {
        let none = "event: ping\ndata: {\"type\":\"ping\"}\n\n";
        assert_eq!(feed_in_chunks(none.as_bytes(), 4), None);
    }

    #[test]
    fn json_non_streaming_body() {
        let body = r#"{"id":"m","type":"message","usage":{"input_tokens":8,"cache_read_input_tokens":50,"cache_creation_input_tokens":2,"output_tokens":11}}"#;
        assert_eq!(
            feed_in_chunks(body.as_bytes(), 6),
            Some(Usage {
                uncached_input: 8,
                cache_read: 50,
                cache_creation: 2,
                output: 11,
            })
        );
    }

    #[test]
    fn json_without_usage_returns_none() {
        let body = r#"{"type":"error","error":{"message":"boom"}}"#;
        assert_eq!(feed_in_chunks(body.as_bytes(), 3), None);
    }

    #[test]
    fn json_leading_whitespace_still_detected_as_json() {
        let body = "   \n  {\"usage\":{\"output_tokens\":9}}";
        let got = feed_in_chunks(body.as_bytes(), 2).unwrap();
        assert_eq!(got.output, 9);
    }

    #[test]
    fn oversized_json_gives_up_returns_none() {
        let mut p = UsageParser::new();
        p.feed(b"{");
        // Push past the cap in one shot.
        let big = vec![b' '; JSON_CAP + 10];
        p.feed(&big);
        p.feed(br#""usage":{"output_tokens":1}}"#);
        assert_eq!(p.finish(), None);
    }

    #[test]
    fn parse_usage_json_direct() {
        let v: Value = serde_json::from_str(
            r#"{"usage":{"input_tokens":1,"cache_read_input_tokens":2,"cache_creation_input_tokens":3,"output_tokens":4}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_usage_json(&v),
            Usage {
                uncached_input: 1,
                cache_read: 2,
                cache_creation: 3,
                output: 4
            }
        );
    }
}
