//! Anthropic Messages API adapter.
//!
//! Request: `{model, max_tokens, system, messages, tools, tool_choice, stream,
//! thinking, output_config, stop_sequences, metadata, temperature, top_p}`.
//! Content blocks: `text`, `image`, `tool_use`, `tool_result`, `thinking`.
//!
//! Response (streaming): `message_start` → (`content_block_start`,
//! `content_block_delta`*, `content_block_stop`)* → `message_delta` →
//! `message_stop`. Usage tiers arrive on `message_start.message.usage`
//! (input/cache) and `message_delta.usage` (output).

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::format::{LineBuffer, StreamParser, StreamRenderer, sse_data, u64_at};
use crate::ir::{
    ChatRequest, ImageSource, Message, Part, Reasoning, RespEvent, Role, StopReason, TokenUsage,
    Tool, ToolChoice,
};

/// `max_tokens` is required by the Messages API but optional on both OpenAI
/// surfaces, so a crossing translation must supply one. It is a ceiling, not a
/// reservation, so a generous value costs nothing; too small a value would
/// silently truncate long agentic turns (the client sees only
/// `stop_reason: max_tokens`). 32K is under every current model's output cap,
/// including Haiku's 64K.
const DEFAULT_MAX_TOKENS: u64 = 32768;

/// Top-level request fields the IR models explicitly. Anything else is kept in
/// `passthrough` so a same-format round trip loses nothing.
const KNOWN_REQUEST_FIELDS: &[&str] = &[
    "model",
    "max_tokens",
    "system",
    "messages",
    "tools",
    "tool_choice",
    "stream",
    "thinking",
    "output_config",
    "stop_sequences",
    "metadata",
    "temperature",
    "top_p",
];

pub fn parse_request(body: &Value) -> ChatRequest {
    let mut req = ChatRequest::new(
        body.get("model")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );

    req.system = match body.get("system") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };

    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        req.messages = messages.iter().filter_map(parse_message).collect();
    }

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        req.tools = tools
            .iter()
            .filter_map(|t| {
                // Server-side tools (web_search etc.) have a `type` and no
                // input_schema; they are not translatable, so skip them here and
                // let `passthrough` carry them for same-format round trips.
                let name = t.get("name").and_then(Value::as_str)?;
                let schema = t.get("input_schema")?.clone();
                Some(Tool {
                    name: name.to_string(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    schema,
                })
            })
            .collect();
    }

    req.tool_choice =
        body.get("tool_choice")
            .and_then(|tc| match tc.get("type").and_then(Value::as_str)? {
                "auto" => Some(ToolChoice::Auto),
                "any" => Some(ToolChoice::Any),
                "none" => Some(ToolChoice::None),
                "tool" => tc
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|n| ToolChoice::Named(n.to_string())),
                _ => None,
            });

    req.max_output_tokens = body.get("max_tokens").and_then(Value::as_u64);
    req.temperature = body.get("temperature").and_then(Value::as_f64);
    req.top_p = body.get("top_p").and_then(Value::as_f64);
    req.stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    req.metadata = body.get("metadata").cloned();
    if let Some(stop) = body.get("stop_sequences").and_then(Value::as_array) {
        req.stop = stop
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }

    // thinking + output_config.effort collapse into the IR's Reasoning.
    let thinking_type = body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str);
    let effort = body
        .get("output_config")
        .and_then(|o| o.get("effort"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if thinking_type.is_some() || effort.is_some() {
        req.reasoning = Some(Reasoning {
            enabled: thinking_type != Some("disabled"),
            effort,
        });
    }

    if let Some(obj) = body.as_object() {
        for (k, v) in obj {
            if !KNOWN_REQUEST_FIELDS.contains(&k.as_str()) {
                req.passthrough.insert(k.clone(), v.clone());
            }
        }
    }

    req
}

fn parse_message(msg: &Value) -> Option<Message> {
    let role = match msg.get("role").and_then(Value::as_str)? {
        "assistant" => Role::Assistant,
        // "user" and anything unexpected (including "system", which the API
        // allows mid-conversation) land in a user turn rather than being dropped.
        _ => Role::User,
    };
    let content = match msg.get("content") {
        Some(Value::String(s)) => vec![Part::Text(s.clone())],
        Some(Value::Array(blocks)) => blocks.iter().filter_map(parse_block).collect(),
        _ => Vec::new(),
    };
    Some(Message { role, content })
}

fn parse_block(block: &Value) -> Option<Part> {
    match block.get("type").and_then(Value::as_str)? {
        "text" => Some(Part::Text(
            block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        )),
        "image" => {
            let source = block.get("source")?;
            match source.get("type").and_then(Value::as_str)? {
                "base64" => Some(Part::Image {
                    media_type: source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png")
                        .to_string(),
                    source: ImageSource::Base64(
                        source.get("data").and_then(Value::as_str)?.to_string(),
                    ),
                }),
                "url" => Some(Part::Image {
                    media_type: source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    source: ImageSource::Url(
                        source.get("url").and_then(Value::as_str)?.to_string(),
                    ),
                }),
                _ => None,
            }
        }
        "tool_use" => Some(Part::ToolCall {
            id: block.get("id").and_then(Value::as_str)?.to_string(),
            name: block.get("name").and_then(Value::as_str)?.to_string(),
            input: block.get("input").cloned().unwrap_or(json!({})),
        }),
        "tool_result" => Some(Part::ToolResult {
            id: block
                .get("tool_use_id")
                .and_then(Value::as_str)?
                .to_string(),
            content: flatten_tool_result(block.get("content")),
            is_error: block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "thinking" => Some(Part::Reasoning {
            text: block
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            signature: block
                .get("signature")
                .and_then(Value::as_str)
                .map(str::to_string),
        }),
        _ => None,
    }
}

/// A tool_result's content is a string or a block list; flatten to text since
/// that is the common denominator across formats.
fn flatten_tool_result(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

pub fn render_request(req: &ChatRequest) -> Value {
    let mut out = Map::new();
    out.insert("model".into(), json!(req.model));
    out.insert(
        "max_tokens".into(),
        json!(req.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS)),
    );

    if !req.system.is_empty() {
        out.insert("system".into(), json!(req.system_text()));
    }
    out.insert(
        "messages".into(),
        Value::Array(req.messages.iter().map(render_message).collect()),
    );
    if !req.tools.is_empty() {
        out.insert(
            "tools".into(),
            Value::Array(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "description": t.description,
                            "input_schema": t.schema,
                        })
                    })
                    .collect(),
            ),
        );
    }
    if let Some(tc) = &req.tool_choice {
        out.insert(
            "tool_choice".into(),
            match tc {
                ToolChoice::Auto => json!({"type": "auto"}),
                ToolChoice::Any => json!({"type": "any"}),
                ToolChoice::None => json!({"type": "none"}),
                ToolChoice::Named(n) => json!({"type": "tool", "name": n}),
            },
        );
    }
    if let Some(t) = req.temperature {
        out.insert("temperature".into(), json!(t));
    }
    if let Some(p) = req.top_p {
        out.insert("top_p".into(), json!(p));
    }
    if !req.stop.is_empty() {
        out.insert("stop_sequences".into(), json!(req.stop));
    }
    if req.stream {
        out.insert("stream".into(), json!(true));
    }
    if let Some(md) = &req.metadata {
        out.insert("metadata".into(), md.clone());
    }
    if let Some(r) = &req.reasoning {
        out.insert(
            "thinking".into(),
            if r.enabled {
                json!({"type": "adaptive"})
            } else {
                json!({"type": "disabled"})
            },
        );
        if let Some(effort) = &r.effort {
            out.insert("output_config".into(), json!({"effort": effort}));
        }
    }
    for (k, v) in &req.passthrough {
        out.entry(k.clone()).or_insert_with(|| v.clone());
    }
    Value::Object(out)
}

fn render_message(msg: &Message) -> Value {
    let role = match msg.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let blocks: Vec<Value> = msg
        .content
        .iter()
        .map(|part| match part {
            Part::Text(t) => json!({"type": "text", "text": t}),
            Part::Image { media_type, source } => match source {
                ImageSource::Base64(data) => json!({
                    "type": "image",
                    "source": {"type": "base64", "media_type": media_type, "data": data},
                }),
                ImageSource::Url(url) => json!({
                    "type": "image",
                    "source": {"type": "url", "url": url},
                }),
            },
            Part::ToolCall { id, name, input } => {
                json!({"type": "tool_use", "id": id, "name": name, "input": input})
            }
            Part::ToolResult {
                id,
                content,
                is_error,
            } => json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": content,
                "is_error": is_error,
            }),
            Part::Reasoning { text, signature } => {
                let mut b = json!({"type": "thinking", "thinking": text});
                if let Some(sig) = signature {
                    b["signature"] = json!(sig);
                }
                b
            }
        })
        .collect();
    json!({"role": role, "content": blocks})
}

// ---- Response parsing ------------------------------------------------------

/// Incremental parser for an Anthropic response body — SSE or a single JSON
/// Message, decided from the first non-whitespace byte.
pub struct Parser {
    lines: LineBuffer,
    json_buf: Vec<u8>,
    mode: Option<Mode>,
    usage: TokenUsage,
}

#[derive(PartialEq)]
enum Mode {
    Sse,
    Json,
}

impl Parser {
    pub fn new() -> Parser {
        Parser {
            lines: LineBuffer::default(),
            json_buf: Vec::new(),
            mode: None,
            usage: TokenUsage::default(),
        }
    }

    fn absorb_sse(&mut self, event: &Value) -> Vec<RespEvent> {
        let mut out = Vec::new();
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                let msg = event.get("message");
                if let Some(u) = msg.and_then(|m| m.get("usage")) {
                    self.usage.input = u64_at(u, "input_tokens");
                    self.usage.cache_read = u64_at(u, "cache_read_input_tokens");
                    self.usage.cache_creation = u64_at(u, "cache_creation_input_tokens");
                }
                out.push(RespEvent::Start {
                    id: msg
                        .and_then(|m| m.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    model: msg
                        .and_then(|m| m.get("model"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    usage: self.usage,
                });
            }
            "content_block_start" => {
                let index = u64_at(event, "index") as usize;
                if let Some(block) = event.get("content_block")
                    && block.get("type").and_then(Value::as_str) == Some("tool_use")
                {
                    out.push(RespEvent::ToolCallStart {
                        index,
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                }
                // A text/thinking block_start carries an empty initial value;
                // its content arrives as deltas.
            }
            "content_block_delta" => {
                let index = u64_at(event, "index") as usize;
                if let Some(delta) = event.get("delta") {
                    match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text_delta" => out.push(RespEvent::TextDelta {
                            index,
                            text: delta
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        }),
                        "thinking_delta" => out.push(RespEvent::ReasoningDelta {
                            index,
                            text: delta
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        }),
                        "input_json_delta" => out.push(RespEvent::ToolArgsDelta {
                            index,
                            json: delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        }),
                        _ => {}
                    }
                }
            }
            "content_block_stop" => out.push(RespEvent::BlockStop {
                index: u64_at(event, "index") as usize,
            }),
            "message_delta" => {
                if let Some(u) = event.get("usage") {
                    // message_delta carries output_tokens; input tiers may repeat.
                    let output = u64_at(u, "output_tokens");
                    if output > 0 {
                        self.usage.output = output;
                    }
                }
                let reason = event
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                    .map(parse_stop_reason)
                    .unwrap_or(StopReason::EndTurn);
                out.push(RespEvent::Stop {
                    reason,
                    usage: self.usage,
                });
            }
            // message_stop adds nothing beyond message_delta; ping is a keepalive.
            _ => {}
        }
        out
    }
}

impl Default for Parser {
    fn default() -> Parser {
        Parser::new()
    }
}

fn parse_stop_reason(s: &str) -> StopReason {
    match s {
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "tool_use" => StopReason::ToolUse,
        "refusal" => StopReason::Refusal,
        _ => StopReason::EndTurn,
    }
}

fn render_stop_reason(r: StopReason) -> &'static str {
    match r {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::StopSequence => "stop_sequence",
        StopReason::ToolUse => "tool_use",
        StopReason::Refusal => "refusal",
    }
}

impl StreamParser for Parser {
    fn feed(&mut self, chunk: &[u8]) -> Vec<RespEvent> {
        if self.mode.is_none() {
            match chunk.iter().position(|b| !b.is_ascii_whitespace()) {
                Some(i) => {
                    self.mode = Some(if matches!(chunk[i], b'{' | b'[') {
                        Mode::Json
                    } else {
                        Mode::Sse
                    });
                    return self.feed_decided(&chunk[i..]);
                }
                None => return Vec::new(),
            }
        }
        self.feed_decided(chunk)
    }

    fn finish(&mut self) -> Vec<RespEvent> {
        if self.mode != Some(Mode::Json) {
            return Vec::new();
        }
        let Ok(body) = serde_json::from_slice::<Value>(&self.json_buf) else {
            return Vec::new();
        };
        parse_message_body(&body)
    }
}

impl Parser {
    fn feed_decided(&mut self, chunk: &[u8]) -> Vec<RespEvent> {
        match self.mode {
            Some(Mode::Json) => {
                self.json_buf.extend_from_slice(chunk);
                Vec::new()
            }
            Some(Mode::Sse) => {
                let lines = self.lines.push(chunk);
                let mut out = Vec::new();
                for line in lines {
                    if let Some(event) = sse_data(&line) {
                        out.extend(self.absorb_sse(&event));
                    }
                }
                out
            }
            None => Vec::new(),
        }
    }
}

/// Convert a complete non-streaming Message body into the same event sequence a
/// stream would have produced, so renderers have one input shape.
pub fn parse_message_body(body: &Value) -> Vec<RespEvent> {
    let mut usage = TokenUsage::default();
    if let Some(u) = body.get("usage") {
        usage.input = u64_at(u, "input_tokens");
        usage.cache_read = u64_at(u, "cache_read_input_tokens");
        usage.cache_creation = u64_at(u, "cache_creation_input_tokens");
        usage.output = u64_at(u, "output_tokens");
    }
    let mut out = vec![RespEvent::Start {
        id: body
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        usage,
    }];
    if let Some(blocks) = body.get("content").and_then(Value::as_array) {
        for (index, block) in blocks.iter().enumerate() {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => out.push(RespEvent::TextDelta {
                    index,
                    text: block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                }),
                "thinking" => out.push(RespEvent::ReasoningDelta {
                    index,
                    text: block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                }),
                "tool_use" => {
                    out.push(RespEvent::ToolCallStart {
                        index,
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                    out.push(RespEvent::ToolArgsDelta {
                        index,
                        json: block
                            .get("input")
                            .map(|i| i.to_string())
                            .unwrap_or_else(|| "{}".to_string()),
                    });
                }
                _ => continue,
            }
            out.push(RespEvent::BlockStop { index });
        }
    }
    let reason = body
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(parse_stop_reason)
        .unwrap_or(StopReason::EndTurn);
    out.push(RespEvent::Stop { reason, usage });
    out
}

// ---- Response rendering ----------------------------------------------------

/// Renders IR events as Anthropic SSE frames, or accumulates a single JSON
/// Message body when `streaming` is false.
pub struct Renderer {
    model: String,
    streaming: bool,
    started: bool,
    /// Blocks accumulated by index, for the non-streaming body and to know each
    /// open block's kind when rendering `content_block_start`.
    blocks: BTreeMap<usize, Block>,
    id: String,
    stop: Option<StopReason>,
    usage: TokenUsage,
}

enum Block {
    Text(String),
    Reasoning(String),
    ToolCall {
        id: String,
        name: String,
        args: String,
    },
}

impl Renderer {
    pub fn new(model: String, streaming: bool) -> Renderer {
        Renderer {
            model,
            streaming,
            started: false,
            blocks: BTreeMap::new(),
            id: String::new(),
            stop: None,
            usage: TokenUsage::default(),
        }
    }

    fn frame(event: &str, data: Value) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    /// Open a block on first delta for that index, emitting content_block_start.
    fn ensure_block(&mut self, index: usize, block: Block) -> Vec<String> {
        if self.blocks.contains_key(&index) {
            return Vec::new();
        }
        let start = match &block {
            Block::Text(_) => json!({"type": "text", "text": ""}),
            Block::Reasoning(_) => json!({"type": "thinking", "thinking": ""}),
            Block::ToolCall { id, name, .. } => {
                json!({"type": "tool_use", "id": id, "name": name, "input": {}})
            }
        };
        self.blocks.insert(index, block);
        if !self.streaming {
            return Vec::new();
        }
        vec![Self::frame(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": start}),
        )]
    }

    /// The accumulated non-streaming Message body.
    pub fn message_body(&self) -> Value {
        let content: Vec<Value> = self
            .blocks
            .values()
            .map(|b| match b {
                Block::Text(t) => json!({"type": "text", "text": t}),
                Block::Reasoning(t) => json!({"type": "thinking", "thinking": t}),
                Block::ToolCall { id, name, args } => json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": serde_json::from_str::<Value>(args).unwrap_or(json!({})),
                }),
            })
            .collect();
        json!({
            "id": if self.id.is_empty() { "msg_switchboard" } else { &self.id },
            "type": "message",
            "role": "assistant",
            "model": self.model,
            "content": content,
            "stop_reason": render_stop_reason(self.stop.unwrap_or(StopReason::EndTurn)),
            "stop_sequence": Value::Null,
            "usage": {
                "input_tokens": self.usage.input,
                "cache_read_input_tokens": self.usage.cache_read,
                "cache_creation_input_tokens": self.usage.cache_creation,
                "output_tokens": self.usage.output,
            },
        })
    }
}

impl StreamRenderer for Renderer {
    fn render(&mut self, event: &RespEvent) -> Vec<String> {
        match event {
            RespEvent::Start { id, usage, .. } => {
                self.id = id.clone();
                self.usage = *usage;
                self.started = true;
                if !self.streaming {
                    return Vec::new();
                }
                vec![Self::frame(
                    "message_start",
                    json!({
                        "type": "message_start",
                        "message": {
                            "id": if id.is_empty() { "msg_switchboard" } else { id },
                            "type": "message",
                            "role": "assistant",
                            "model": self.model,
                            "content": [],
                            "stop_reason": Value::Null,
                            "usage": {
                                "input_tokens": usage.input,
                                "cache_read_input_tokens": usage.cache_read,
                                "cache_creation_input_tokens": usage.cache_creation,
                                "output_tokens": usage.output,
                            },
                        },
                    }),
                )]
            }
            RespEvent::TextDelta { index, text } => {
                let mut out = self.ensure_block(*index, Block::Text(String::new()));
                if let Some(Block::Text(buf)) = self.blocks.get_mut(index) {
                    buf.push_str(text);
                }
                if self.streaming {
                    out.push(Self::frame(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": {"type": "text_delta", "text": text},
                        }),
                    ));
                }
                out
            }
            RespEvent::ReasoningDelta { index, text } => {
                let mut out = self.ensure_block(*index, Block::Reasoning(String::new()));
                if let Some(Block::Reasoning(buf)) = self.blocks.get_mut(index) {
                    buf.push_str(text);
                }
                if self.streaming {
                    out.push(Self::frame(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": {"type": "thinking_delta", "thinking": text},
                        }),
                    ));
                }
                out
            }
            RespEvent::ToolCallStart { index, id, name } => self.ensure_block(
                *index,
                Block::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    args: String::new(),
                },
            ),
            RespEvent::ToolArgsDelta { index, json: j } => {
                if let Some(Block::ToolCall { args, .. }) = self.blocks.get_mut(index) {
                    args.push_str(j);
                }
                if self.streaming {
                    vec![Self::frame(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": {"type": "input_json_delta", "partial_json": j},
                        }),
                    )]
                } else {
                    Vec::new()
                }
            }
            RespEvent::BlockStop { index } => {
                if self.streaming {
                    vec![Self::frame(
                        "content_block_stop",
                        json!({"type": "content_block_stop", "index": index}),
                    )]
                } else {
                    Vec::new()
                }
            }
            RespEvent::Stop { reason, usage } => {
                self.stop = Some(*reason);
                self.usage = *usage;
                if !self.streaming {
                    return Vec::new();
                }
                vec![
                    Self::frame(
                        "message_delta",
                        json!({
                            "type": "message_delta",
                            "delta": {"stop_reason": render_stop_reason(*reason), "stop_sequence": Value::Null},
                            "usage": {"output_tokens": usage.output},
                        }),
                    ),
                    Self::frame("message_stop", json!({"type": "message_stop"})),
                ]
            }
        }
    }

    fn finish(&mut self) -> Vec<String> {
        if self.streaming {
            Vec::new()
        } else {
            vec![self.message_body().to_string()]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(parser: &mut Parser, body: &str, chunk: usize) -> Vec<RespEvent> {
        let mut out = Vec::new();
        for c in body.as_bytes().chunks(chunk.max(1)) {
            out.extend(parser.feed(c));
        }
        out.extend(parser.finish());
        out
    }

    #[test]
    fn request_round_trip_preserves_everything() {
        let body = json!({
            "model": "claude-sonnet-5",
            "max_tokens": 4096,
            "system": "be terse",
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "look at this"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "sig1"},
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {"path": "/x"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "file body", "is_error": false},
                ]},
            ],
            "tools": [{"name": "Read", "description": "read a file", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "auto"},
            "stop_sequences": ["STOP"],
            "temperature": 0.5,
            "stream": true,
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "metadata": {"user_id": "{\"session_id\":\"s1\"}"},
        });
        let req = parse_request(&body);
        assert_eq!(req.model, "claude-sonnet-5");
        assert_eq!(req.system, vec!["be terse"]);
        assert_eq!(req.messages.len(), 3);
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tool_choice, Some(ToolChoice::Auto));
        assert_eq!(req.stop, vec!["STOP"]);
        assert_eq!(req.max_output_tokens, Some(4096));
        assert!(req.stream);
        assert_eq!(
            req.reasoning,
            Some(Reasoning {
                enabled: true,
                effort: Some("high".into())
            })
        );

        // Re-render and re-parse: the IR must be stable.
        let rendered = render_request(&req);
        assert_eq!(parse_request(&rendered), req);
        // Signature survives (Anthropic requires replaying it verbatim).
        assert_eq!(
            rendered["messages"][1]["content"][0]["signature"],
            json!("sig1")
        );
    }

    #[test]
    fn system_block_list_flattens_and_unknown_fields_survive() {
        let body = json!({
            "model": "m",
            "system": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}],
            "messages": [],
            "container": "ctr_123",
        });
        let req = parse_request(&body);
        assert_eq!(req.system, vec!["a", "b"]);
        assert_eq!(req.system_text(), "a\n\nb");
        assert_eq!(req.passthrough.get("container").unwrap(), &json!("ctr_123"));
        // Round trip keeps the unmodeled field.
        assert_eq!(render_request(&req)["container"], json!("ctr_123"));
    }

    #[test]
    fn thinking_disabled_maps_to_reasoning_off() {
        let req = parse_request(&json!({"model": "m", "thinking": {"type": "disabled"}}));
        assert_eq!(
            req.reasoning,
            Some(Reasoning {
                enabled: false,
                effort: None
            })
        );
        assert_eq!(render_request(&req)["thinking"]["type"], json!("disabled"));
    }

    const SSE: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":5}}}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"p\\\":1}\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\",\"index\":1}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":42}}\n\
\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";

    #[test]
    fn sse_parses_to_expected_events() {
        let events = parse_all(&mut Parser::new(), SSE, SSE.len());
        assert_eq!(
            events[0],
            RespEvent::Start {
                id: "msg_1".into(),
                model: "claude-sonnet-5".into(),
                usage: TokenUsage {
                    input: 10,
                    cache_read: 100,
                    cache_creation: 5,
                    output: 0
                },
            }
        );
        assert!(events.contains(&RespEvent::TextDelta {
            index: 0,
            text: "Hi".into()
        }));
        assert!(events.contains(&RespEvent::ToolCallStart {
            index: 1,
            id: "t1".into(),
            name: "Read".into()
        }));
        assert!(events.contains(&RespEvent::ToolArgsDelta {
            index: 1,
            json: "{\"p\":1}".into()
        }));
        assert_eq!(
            events.last().unwrap(),
            &RespEvent::Stop {
                reason: StopReason::ToolUse,
                usage: TokenUsage {
                    input: 10,
                    cache_read: 100,
                    cache_creation: 5,
                    output: 42
                },
            }
        );
    }

    #[test]
    fn sse_parse_is_chunk_boundary_independent() {
        let reference = parse_all(&mut Parser::new(), SSE, SSE.len());
        for size in [1, 2, 3, 7, 13, 64] {
            assert_eq!(
                parse_all(&mut Parser::new(), SSE, size),
                reference,
                "chunk size {size} changed the parse"
            );
        }
    }

    #[test]
    fn non_streaming_body_parses_to_same_event_shape() {
        let body = r#"{"id":"msg_2","model":"m","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":4}}"#;
        let events = parse_all(&mut Parser::new(), body, 5);
        assert!(matches!(events[0], RespEvent::Start { .. }));
        assert_eq!(
            events[1],
            RespEvent::TextDelta {
                index: 0,
                text: "hello".into()
            }
        );
        assert_eq!(events[2], RespEvent::BlockStop { index: 0 });
        assert!(matches!(
            events[3],
            RespEvent::Stop {
                reason: StopReason::EndTurn,
                ..
            }
        ));
    }

    #[test]
    fn render_then_parse_sse_is_identity_on_events() {
        let events = parse_all(&mut Parser::new(), SSE, 8);
        let mut renderer = Renderer::new("claude-sonnet-5".into(), true);
        let mut wire = String::new();
        for e in &events {
            for frame in renderer.render(e) {
                wire.push_str(&frame);
            }
        }
        wire.push_str(&renderer.finish().join(""));
        assert_eq!(parse_all(&mut Parser::new(), &wire, 11), events);
    }

    #[test]
    fn non_streaming_render_produces_a_message_body() {
        let events = parse_all(&mut Parser::new(), SSE, 8);
        let mut renderer = Renderer::new("claude-sonnet-5".into(), false);
        for e in &events {
            assert!(
                renderer.render(e).is_empty(),
                "non-streaming emits no frames"
            );
        }
        let body: Value = serde_json::from_str(&renderer.finish()[0]).unwrap();
        assert_eq!(body["type"], "message");
        assert_eq!(body["content"][0]["text"], "Hi");
        assert_eq!(body["content"][1]["type"], "tool_use");
        assert_eq!(body["content"][1]["input"], json!({"p": 1}));
        assert_eq!(body["stop_reason"], "tool_use");
        assert_eq!(body["usage"]["output_tokens"], 42);
        assert_eq!(body["usage"]["cache_read_input_tokens"], 100);
    }

    #[test]
    fn tool_result_block_list_flattens_to_text() {
        let req = parse_request(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t", "content": [
                    {"type": "text", "text": "a"}, {"type": "text", "text": "b"},
                ]},
            ]}],
        }));
        assert_eq!(
            req.messages[0].content[0],
            Part::ToolResult {
                id: "t".into(),
                content: "ab".into(),
                is_error: false
            }
        );
    }

    #[test]
    fn missing_max_tokens_gets_a_default_on_render() {
        // OpenAI requests may omit it; the Messages API requires it.
        let req = ChatRequest::new("m");
        assert_eq!(
            render_request(&req)["max_tokens"],
            json!(DEFAULT_MAX_TOKENS)
        );
    }
}
