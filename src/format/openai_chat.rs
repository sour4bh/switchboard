//! OpenAI Chat Completions adapter (`/v1/chat/completions`).
//!
//! Request: `{model, messages, tools, tool_choice, stream, max_tokens |
//! max_completion_tokens, temperature, top_p, stop, stream_options}`. Roles are
//! system/user/assistant/tool; assistant turns carry `tool_calls`, and a tool
//! result is its own `role: "tool"` message keyed by `tool_call_id`.
//!
//! Response (streaming): `data: {choices:[{delta:{...}, finish_reason}]}` chunks
//! terminated by `data: [DONE]`. Usage only appears when the request asked for
//! it via `stream_options.include_usage`, so this adapter always sets that on
//! render — switchboard's whole point is seeing usage.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::format::{LineBuffer, StreamParser, StreamRenderer, sse_data, u64_at};
use crate::ir::{
    ChatRequest, ImageSource, Message, Part, Reasoning, RespEvent, Role, StopReason, TokenUsage,
    Tool, ToolChoice,
};

const KNOWN_REQUEST_FIELDS: &[&str] = &[
    "model",
    "messages",
    "tools",
    "tool_choice",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "top_p",
    "stop",
    "reasoning_effort",
];

pub fn parse_request(body: &Value) -> ChatRequest {
    let mut req = ChatRequest::new(
        body.get("model")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );

    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            match role {
                // System/developer messages are hoisted out of the turn list.
                "system" | "developer" => {
                    let text = content_text(msg.get("content"));
                    if !text.is_empty() {
                        req.system.push(text);
                    }
                }
                // A tool result is its own message here but a content part in the
                // IR; attach it to the preceding user turn when there is one, so
                // consecutive results group like Anthropic expects.
                "tool" => {
                    let part = Part::ToolResult {
                        id: msg
                            .get("tool_call_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        content: content_text(msg.get("content")),
                        is_error: false,
                    };
                    match req.messages.last_mut() {
                        Some(last) if last.role == Role::User => last.content.push(part),
                        _ => req.messages.push(Message::user(vec![part])),
                    }
                }
                "assistant" => {
                    let mut content = parse_content_parts(msg.get("content"));
                    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                        for call in calls {
                            let Some(f) = call.get("function") else {
                                continue;
                            };
                            let args = f.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                            content.push(Part::ToolCall {
                                id: call
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                name: f
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                // arguments is a JSON *string*; parse to the IR's Value.
                                input: serde_json::from_str(args).unwrap_or(json!({})),
                            });
                        }
                    }
                    req.messages.push(Message::assistant(content));
                }
                _ => req
                    .messages
                    .push(Message::user(parse_content_parts(msg.get("content")))),
            }
        }
    }

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        req.tools = tools
            .iter()
            .filter_map(|t| {
                let f = t.get("function")?;
                Some(Tool {
                    name: f.get("name").and_then(Value::as_str)?.to_string(),
                    description: f
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    schema: f
                        .get("parameters")
                        .cloned()
                        .unwrap_or(json!({"type": "object"})),
                })
            })
            .collect();
    }

    req.tool_choice = body.get("tool_choice").and_then(|tc| match tc {
        Value::String(s) => match s.as_str() {
            "auto" => Some(ToolChoice::Auto),
            "required" => Some(ToolChoice::Any),
            "none" => Some(ToolChoice::None),
            _ => None,
        },
        Value::Object(_) => tc
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .map(|n| ToolChoice::Named(n.to_string())),
        _ => None,
    });

    // max_completion_tokens is the current field; max_tokens is the legacy alias.
    req.max_output_tokens = body
        .get("max_completion_tokens")
        .and_then(Value::as_u64)
        .or_else(|| body.get("max_tokens").and_then(Value::as_u64));
    req.temperature = body.get("temperature").and_then(Value::as_f64);
    req.top_p = body.get("top_p").and_then(Value::as_f64);
    req.stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    req.stop = match body.get("stop") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    if let Some(effort) = body.get("reasoning_effort").and_then(Value::as_str) {
        req.reasoning = Some(Reasoning {
            enabled: true,
            effort: Some(effort.to_string()),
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

/// Flatten a `content` field (string or part list) to plain text.
fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn parse_content_parts(content: Option<&Value>) -> Vec<Part> {
    match content {
        Some(Value::String(s)) if !s.is_empty() => vec![Part::Text(s.clone())],
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str)? {
                "text" => Some(Part::Text(
                    p.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                )),
                "image_url" => {
                    let url = p.get("image_url")?.get("url").and_then(Value::as_str)?;
                    Some(parse_image_url(url))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// OpenAI carries images as a URL, with base64 payloads inlined as a data URI.
fn parse_image_url(url: &str) -> Part {
    if let Some(rest) = url.strip_prefix("data:")
        && let Some((meta, data)) = rest.split_once(',')
    {
        let media_type = meta.trim_end_matches(";base64").to_string();
        return Part::Image {
            media_type,
            source: ImageSource::Base64(data.to_string()),
        };
    }
    Part::Image {
        media_type: String::new(),
        source: ImageSource::Url(url.to_string()),
    }
}

fn render_image_url(media_type: &str, source: &ImageSource) -> String {
    match source {
        ImageSource::Base64(data) => format!("data:{media_type};base64,{data}"),
        ImageSource::Url(url) => url.clone(),
    }
}

pub fn render_request(req: &ChatRequest) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    if !req.system.is_empty() {
        messages.push(json!({"role": "system", "content": req.system_text()}));
    }

    for msg in &req.messages {
        match msg.role {
            Role::Assistant => {
                let mut text = String::new();
                let mut tool_calls: Vec<Value> = Vec::new();
                for part in &msg.content {
                    match part {
                        Part::Text(t) => text.push_str(t),
                        Part::ToolCall { id, name, input } => tool_calls.push(json!({
                            "id": id,
                            "type": "function",
                            // arguments must be a JSON string on the wire.
                            "function": {"name": name, "arguments": input.to_string()},
                        })),
                        // Reasoning has no assistant-side representation in Chat
                        // Completions; images/tool results never appear here.
                        _ => {}
                    }
                }
                let mut m = Map::new();
                m.insert("role".into(), json!("assistant"));
                // A plain string, never an array of parts. Assistant `content` is
                // `string | null` in Chat Completions, and OpenAI-compatible
                // servers reject the array form — which is what an Anthropic
                // client's multi-block assistant turns would otherwise become.
                m.insert(
                    "content".into(),
                    if text.is_empty() {
                        Value::Null
                    } else {
                        json!(text)
                    },
                );
                if !tool_calls.is_empty() {
                    m.insert("tool_calls".into(), Value::Array(tool_calls));
                }
                messages.push(Value::Object(m));
            }
            Role::User => {
                // Tool results must become their own `role: "tool"` messages, so a
                // mixed user turn splits: results first (they answer the previous
                // assistant turn), then any new user content.
                let mut parts: Vec<Value> = Vec::new();
                let mut results: Vec<Value> = Vec::new();
                let mut has_image = false;
                for part in &msg.content {
                    match part {
                        Part::Text(t) => parts.push(json!({"type": "text", "text": t})),
                        Part::Image { media_type, source } => {
                            has_image = true;
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": {"url": render_image_url(media_type, source)},
                            }));
                        }
                        Part::ToolResult { id, content, .. } => results.push(json!({
                            "role": "tool",
                            "tool_call_id": id,
                            "content": content,
                        })),
                        _ => {}
                    }
                }
                messages.extend(results);
                if !parts.is_empty() {
                    // Text-only turns go as a plain string; the array form is only
                    // needed to carry an image, and the stricter OpenAI-compatible
                    // servers accept a string where they may refuse parts.
                    let content = if has_image {
                        Value::Array(parts)
                    } else {
                        json!(
                            parts
                                .iter()
                                .filter_map(|p| p.get("text").and_then(Value::as_str))
                                .collect::<String>()
                        )
                    };
                    messages.push(json!({"role": "user", "content": content}));
                }
            }
        }
    }

    let mut out = Map::new();
    out.insert("model".into(), json!(req.model));
    out.insert("messages".into(), Value::Array(messages));
    if !req.tools.is_empty() {
        out.insert(
            "tools".into(),
            Value::Array(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.schema,
                            },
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
                ToolChoice::Auto => json!("auto"),
                ToolChoice::Any => json!("required"),
                ToolChoice::None => json!("none"),
                ToolChoice::Named(n) => json!({"type": "function", "function": {"name": n}}),
            },
        );
    }
    if let Some(m) = req.max_output_tokens {
        out.insert("max_completion_tokens".into(), json!(m));
    }
    if let Some(t) = req.temperature {
        out.insert("temperature".into(), json!(t));
    }
    if let Some(p) = req.top_p {
        out.insert("top_p".into(), json!(p));
    }
    if !req.stop.is_empty() {
        out.insert("stop".into(), json!(req.stop));
    }
    if req.stream {
        out.insert("stream".into(), json!(true));
        // Without this the upstream omits usage entirely and switchboard would
        // observe nothing for the turn.
        out.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(r) = &req.reasoning
        && let Some(effort) = &r.effort
    {
        out.insert("reasoning_effort".into(), json!(effort));
    }
    for (k, v) in &req.passthrough {
        out.entry(k.clone()).or_insert_with(|| v.clone());
    }
    Value::Object(out)
}

// ---- Response parsing ------------------------------------------------------

const TEXT_INDEX: usize = 0;

/// Chat Completions numbers tool calls with their own `index` inside
/// `delta.tool_calls`, independent of any content-block index. The IR wants one
/// flat index space, so text takes index 0 and tool call *n* takes *n + 1*.
fn tool_index(openai_index: usize) -> usize {
    openai_index + 1
}

/// Streaming (and non-streaming) Chat Completions response parser.
pub struct Parser {
    lines: LineBuffer,
    json_buf: Vec<u8>,
    mode: Option<Mode>,
    started: bool,
    usage: TokenUsage,
    stop: Option<StopReason>,
    /// Indices already opened, so BlockStop is emitted exactly once each.
    open: Vec<usize>,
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
            started: false,
            usage: TokenUsage::default(),
            stop: None,
            open: Vec::new(),
        }
    }

    fn absorb_usage(&mut self, chunk: &Value) {
        if let Some(u) = chunk.get("usage").filter(|u| !u.is_null()) {
            // prompt_tokens INCLUDES cached tokens; the IR's `input` is the
            // uncached remainder, matching Anthropic's split.
            let cached = u
                .get("prompt_tokens_details")
                .map(|d| u64_at(d, "cached_tokens"))
                .unwrap_or(0);
            self.usage.cache_read = cached;
            self.usage.input = u64_at(u, "prompt_tokens").saturating_sub(cached);
            self.usage.output = u64_at(u, "completion_tokens");
        }
    }

    fn absorb_chunk(&mut self, chunk: &Value) -> Vec<RespEvent> {
        let mut out = Vec::new();
        self.absorb_usage(chunk);

        if !self.started {
            self.started = true;
            out.push(RespEvent::Start {
                id: chunk
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                model: chunk
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                usage: self.usage,
            });
        }

        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return out;
        };

        if let Some(delta) = choice.get("delta") {
            if let Some(text) = delta
                .get("content")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                self.mark_open(TEXT_INDEX);
                out.push(RespEvent::TextDelta {
                    index: TEXT_INDEX,
                    text: text.to_string(),
                });
            }
            // Some OpenAI-compatible upstreams expose reasoning text here.
            for key in ["reasoning_content", "reasoning"] {
                if let Some(text) = delta
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    out.push(RespEvent::ReasoningDelta {
                        index: TEXT_INDEX,
                        text: text.to_string(),
                    });
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let idx = tool_index(u64_at(call, "index") as usize);
                    let f = call.get("function");
                    // A name marks the start of a new call; subsequent deltas for
                    // the same index carry only argument fragments.
                    if !self.open.contains(&idx)
                        && let Some(name) = f.and_then(|f| f.get("name")).and_then(Value::as_str)
                    {
                        self.mark_open(idx);
                        out.push(RespEvent::ToolCallStart {
                            index: idx,
                            id: call
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            name: name.to_string(),
                        });
                    }
                    if let Some(args) = f
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                        .filter(|a| !a.is_empty())
                    {
                        out.push(RespEvent::ToolArgsDelta {
                            index: idx,
                            json: args.to_string(),
                        });
                    }
                }
            }
        }

        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.stop = Some(parse_finish_reason(reason));
        }
        out
    }

    fn mark_open(&mut self, index: usize) {
        if !self.open.contains(&index) {
            self.open.push(index);
        }
    }

    /// Close every opened block, then emit Stop. Called at end of body because
    /// Chat Completions has no per-block stop event.
    fn drain_end(&mut self) -> Vec<RespEvent> {
        let mut out = Vec::new();
        let mut open = std::mem::take(&mut self.open);
        open.sort_unstable();
        for index in open {
            out.push(RespEvent::BlockStop { index });
        }
        if self.started {
            out.push(RespEvent::Stop {
                reason: self.stop.unwrap_or(StopReason::EndTurn),
                usage: self.usage,
            });
        }
        out
    }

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
                    // `data: [DONE]` is the terminator, not JSON.
                    if line.trim() == "data: [DONE]" {
                        continue;
                    }
                    if let Some(chunk) = sse_data(&line) {
                        out.extend(self.absorb_chunk(&chunk));
                    }
                }
                out
            }
            None => Vec::new(),
        }
    }
}

impl Default for Parser {
    fn default() -> Parser {
        Parser::new()
    }
}

fn parse_finish_reason(s: &str) -> StopReason {
    match s {
        "length" => StopReason::MaxTokens,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "content_filter" => StopReason::Refusal,
        // "stop" covers both a natural end and a stop-sequence hit; Chat
        // Completions does not distinguish them.
        _ => StopReason::EndTurn,
    }
}

fn render_finish_reason(r: StopReason) -> &'static str {
    match r {
        StopReason::MaxTokens => "length",
        StopReason::ToolUse => "tool_calls",
        StopReason::Refusal => "content_filter",
        StopReason::EndTurn | StopReason::StopSequence => "stop",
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
        if self.mode == Some(Mode::Json) {
            let Ok(body) = serde_json::from_slice::<Value>(&self.json_buf) else {
                return Vec::new();
            };
            return parse_completion_body(&body);
        }
        self.drain_end()
    }
}

/// Convert a complete non-streaming Chat Completion into the IR event sequence.
pub fn parse_completion_body(body: &Value) -> Vec<RespEvent> {
    let mut acc = Parser::new();
    acc.absorb_usage(body);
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
        usage: acc.usage,
    }];

    if let Some(choice) = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
    {
        if let Some(message) = choice.get("message") {
            if let Some(text) = message
                .get("content")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                out.push(RespEvent::TextDelta {
                    index: TEXT_INDEX,
                    text: text.to_string(),
                });
                out.push(RespEvent::BlockStop { index: TEXT_INDEX });
            }
            if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                for (i, call) in calls.iter().enumerate() {
                    let idx = tool_index(i);
                    let f = call.get("function");
                    out.push(RespEvent::ToolCallStart {
                        index: idx,
                        id: call
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: f
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                    out.push(RespEvent::ToolArgsDelta {
                        index: idx,
                        json: f
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str)
                            .unwrap_or("{}")
                            .to_string(),
                    });
                    out.push(RespEvent::BlockStop { index: idx });
                }
            }
        }
        acc.stop = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(parse_finish_reason);
    }

    out.push(RespEvent::Stop {
        reason: acc.stop.unwrap_or(StopReason::EndTurn),
        usage: acc.usage,
    });
    out
}

// ---- Response rendering ----------------------------------------------------

pub struct Renderer {
    model: String,
    streaming: bool,
    id: String,
    /// IR index → (openai tool index, id, name, accumulated args).
    tools: BTreeMap<usize, (usize, String, String, String)>,
    text: String,
    reasoning: String,
    stop: Option<StopReason>,
    usage: TokenUsage,
}

impl Renderer {
    pub fn new(model: String, streaming: bool) -> Renderer {
        Renderer {
            model,
            streaming,
            id: String::new(),
            tools: BTreeMap::new(),
            text: String::new(),
            reasoning: String::new(),
            stop: None,
            usage: TokenUsage::default(),
        }
    }

    fn id_or_default(&self) -> String {
        if self.id.is_empty() {
            "chatcmpl-switchboard".to_string()
        } else {
            self.id.clone()
        }
    }

    fn chunk(&self, delta: Value, finish: Option<&str>) -> String {
        let body = json!({
            "id": self.id_or_default(),
            "object": "chat.completion.chunk",
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": match finish {
                    Some(f) => json!(f),
                    None => Value::Null,
                },
            }],
        });
        format!("data: {body}\n\n")
    }

    fn usage_json(usage: &TokenUsage) -> Value {
        let prompt = usage.input + usage.cache_read + usage.cache_creation;
        json!({
            "prompt_tokens": prompt,
            "completion_tokens": usage.output,
            "total_tokens": prompt + usage.output,
            "prompt_tokens_details": {"cached_tokens": usage.cache_read},
        })
    }

    /// The accumulated non-streaming Chat Completion body.
    pub fn completion_body(&self) -> Value {
        let mut message = Map::new();
        message.insert("role".into(), json!("assistant"));
        message.insert(
            "content".into(),
            if self.text.is_empty() {
                Value::Null
            } else {
                json!(self.text)
            },
        );
        if !self.reasoning.is_empty() {
            message.insert("reasoning_content".into(), json!(self.reasoning));
        }
        if !self.tools.is_empty() {
            message.insert(
                "tool_calls".into(),
                Value::Array(
                    self.tools
                        .values()
                        .map(|(_, id, name, args)| {
                            json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": if args.is_empty() { "{}" } else { args },
                                },
                            })
                        })
                        .collect(),
                ),
            );
        }
        json!({
            "id": self.id_or_default(),
            "object": "chat.completion",
            "model": self.model,
            "choices": [{
                "index": 0,
                "message": Value::Object(message),
                "finish_reason": render_finish_reason(self.stop.unwrap_or(StopReason::EndTurn)),
            }],
            "usage": Self::usage_json(&self.usage),
        })
    }
}

impl StreamRenderer for Renderer {
    fn render(&mut self, event: &RespEvent) -> Vec<String> {
        match event {
            RespEvent::Start { id, usage, .. } => {
                self.id = id.clone();
                self.usage = *usage;
                if !self.streaming {
                    return Vec::new();
                }
                vec![self.chunk(json!({"role": "assistant", "content": ""}), None)]
            }
            RespEvent::TextDelta { text, .. } => {
                self.text.push_str(text);
                if self.streaming {
                    vec![self.chunk(json!({"content": text}), None)]
                } else {
                    Vec::new()
                }
            }
            RespEvent::ReasoningDelta { text, .. } => {
                self.reasoning.push_str(text);
                if self.streaming {
                    vec![self.chunk(json!({"reasoning_content": text}), None)]
                } else {
                    Vec::new()
                }
            }
            RespEvent::ToolCallStart { index, id, name } => {
                let openai_index = self.tools.len();
                self.tools.insert(
                    *index,
                    (openai_index, id.clone(), name.clone(), String::new()),
                );
                if !self.streaming {
                    return Vec::new();
                }
                vec![self.chunk(
                    json!({"tool_calls": [{
                        "index": openai_index,
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": ""},
                    }]}),
                    None,
                )]
            }
            RespEvent::ToolArgsDelta { index, json: j } => {
                let Some((openai_index, _, _, args)) = self.tools.get_mut(index) else {
                    return Vec::new();
                };
                args.push_str(j);
                let openai_index = *openai_index;
                if self.streaming {
                    vec![self.chunk(
                        json!({"tool_calls": [{
                            "index": openai_index,
                            "function": {"arguments": j},
                        }]}),
                        None,
                    )]
                } else {
                    Vec::new()
                }
            }
            // Chat Completions has no per-block stop event.
            RespEvent::BlockStop { .. } => Vec::new(),
            RespEvent::Stop { reason, usage } => {
                self.stop = Some(*reason);
                self.usage = *usage;
                if !self.streaming {
                    return Vec::new();
                }
                vec![
                    self.chunk(json!({}), Some(render_finish_reason(*reason))),
                    // A final usage-only chunk, as include_usage produces.
                    format!(
                        "data: {}\n\n",
                        json!({
                            "id": self.id_or_default(),
                            "object": "chat.completion.chunk",
                            "model": self.model,
                            "choices": [],
                            "usage": Self::usage_json(usage),
                        })
                    ),
                ]
            }
        }
    }

    fn finish(&mut self) -> Vec<String> {
        if self.streaming {
            vec!["data: [DONE]\n\n".to_string()]
        } else {
            vec![self.completion_body().to_string()]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(body: &str, chunk: usize) -> Vec<RespEvent> {
        let mut p = Parser::new();
        let mut out = Vec::new();
        for c in body.as_bytes().chunks(chunk.max(1)) {
            out.extend(p.feed(c));
        }
        out.extend(p.finish());
        out
    }

    #[test]
    fn request_round_trip_preserves_ir() {
        let body = json!({
            "model": "gpt-5",
            "messages": [
                {"role": "system", "content": "be terse"},
                {"role": "user", "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                ]},
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function",
                     "function": {"name": "Read", "arguments": "{\"path\":\"/x\"}"}},
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "file body"},
            ],
            "tools": [{"type": "function", "function": {
                "name": "Read", "description": "read", "parameters": {"type": "object"}}}],
            "tool_choice": "auto",
            "max_completion_tokens": 1024,
            "temperature": 0.3,
            "stop": ["STOP"],
            "stream": true,
        });
        let req = parse_request(&body);
        assert_eq!(req.system, vec!["be terse"]);
        // user turn, assistant tool call, then the tool result as a user turn
        assert_eq!(req.messages.len(), 3);
        assert_eq!(
            req.messages[0].content[1],
            Part::Image {
                media_type: "image/png".into(),
                source: ImageSource::Base64("AAAA".into())
            }
        );
        assert_eq!(
            req.messages[1].content[0],
            Part::ToolCall {
                id: "call_1".into(),
                name: "Read".into(),
                input: json!({"path": "/x"})
            }
        );
        assert_eq!(
            req.messages[2].content[0],
            Part::ToolResult {
                id: "call_1".into(),
                content: "file body".into(),
                is_error: false
            }
        );
        assert_eq!(req.max_output_tokens, Some(1024));
        assert_eq!(req.tool_choice, Some(ToolChoice::Auto));

        // Round trip through render must land on the same IR.
        assert_eq!(parse_request(&render_request(&req)), req);
    }

    #[test]
    fn render_sets_include_usage_when_streaming() {
        let mut req = ChatRequest::new("gpt-5");
        req.stream = true;
        let out = render_request(&req);
        assert_eq!(out["stream_options"]["include_usage"], json!(true));
    }

    #[test]
    fn legacy_max_tokens_is_accepted() {
        let req = parse_request(&json!({"model": "m", "max_tokens": 555}));
        assert_eq!(req.max_output_tokens, Some(555));
    }

    #[test]
    fn tool_choice_variants_round_trip() {
        for (wire, ir) in [
            (json!("auto"), ToolChoice::Auto),
            (json!("required"), ToolChoice::Any),
            (json!("none"), ToolChoice::None),
            (
                json!({"type": "function", "function": {"name": "Read"}}),
                ToolChoice::Named("Read".into()),
            ),
        ] {
            let req = parse_request(&json!({"model": "m", "tool_choice": wire}));
            assert_eq!(req.tool_choice, Some(ir.clone()));
            assert_eq!(parse_request(&render_request(&req)).tool_choice, Some(ir));
        }
    }

    const SSE: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"Read\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"p\\\":1}\"}}]},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\
\n\
data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-5\",\"choices\":[],\"usage\":{\"prompt_tokens\":110,\"completion_tokens\":42,\"total_tokens\":152,\"prompt_tokens_details\":{\"cached_tokens\":100}}}\n\
\n\
data: [DONE]\n\n";

    #[test]
    fn sse_parses_text_tool_and_usage() {
        let events = parse_all(SSE, SSE.len());
        assert!(matches!(&events[0], RespEvent::Start { id, model, .. }
            if id == "chatcmpl-1" && model == "gpt-5"));
        assert!(events.contains(&RespEvent::TextDelta {
            index: 0,
            text: "Hi".into()
        }));
        assert!(events.contains(&RespEvent::ToolCallStart {
            index: 1,
            id: "call_1".into(),
            name: "Read".into()
        }));
        assert!(events.contains(&RespEvent::ToolArgsDelta {
            index: 1,
            json: "{\"p\":1}".into()
        }));
        // prompt_tokens (110) minus cached (100) is the uncached input.
        assert_eq!(
            events.last().unwrap(),
            &RespEvent::Stop {
                reason: StopReason::ToolUse,
                usage: TokenUsage {
                    input: 10,
                    cache_read: 100,
                    cache_creation: 0,
                    output: 42
                },
            }
        );
        // Every opened block is closed before Stop.
        assert!(events.contains(&RespEvent::BlockStop { index: 0 }));
        assert!(events.contains(&RespEvent::BlockStop { index: 1 }));
    }

    #[test]
    fn sse_parse_is_chunk_boundary_independent() {
        let reference = parse_all(SSE, SSE.len());
        for size in [1, 2, 3, 7, 29, 128] {
            assert_eq!(parse_all(SSE, size), reference, "chunk size {size}");
        }
    }

    #[test]
    fn render_then_parse_sse_is_identity_on_events() {
        let events = parse_all(SSE, 16);
        let mut r = Renderer::new("gpt-5".into(), true);
        let mut wire = String::new();
        for e in &events {
            wire.push_str(&r.render(e).join(""));
        }
        wire.push_str(&r.finish().join(""));
        assert_eq!(parse_all(&wire, 9), events);
    }

    #[test]
    fn non_streaming_body_round_trips() {
        let events = parse_all(SSE, 16);
        let mut r = Renderer::new("gpt-5".into(), false);
        for e in &events {
            assert!(r.render(e).is_empty());
        }
        let body: Value = serde_json::from_str(&r.finish()[0]).unwrap();
        assert_eq!(body["object"], "chat.completion");
        assert_eq!(body["choices"][0]["message"]["content"], "Hi");
        assert_eq!(
            body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"p\":1}"
        );
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(body["usage"]["prompt_tokens"], 110);
        assert_eq!(body["usage"]["prompt_tokens_details"]["cached_tokens"], 100);

        // Re-parsing that body must recover the same *content*, though not the
        // identical event sequence: a stream cannot know usage at Start (it
        // arrives last) nor when a text block ends (Chat Completions has no
        // per-block stop event), so those differ legitimately.
        assert_eq!(
            semantics(&parse_all(&body.to_string(), 32)),
            semantics(&events)
        );
    }

    /// The parts of an event sequence that must survive any streaming/
    /// non-streaming or cross-format trip: concatenated text, reasoning, tool
    /// calls with their full arguments, stop reason, and final usage.
    #[derive(Debug, PartialEq)]
    struct Semantics {
        text: String,
        reasoning: String,
        tools: Vec<(String, String, String)>,
        stop: Option<StopReason>,
        usage: TokenUsage,
    }

    fn semantics(events: &[RespEvent]) -> Semantics {
        let mut s = Semantics {
            text: String::new(),
            reasoning: String::new(),
            tools: Vec::new(),
            stop: None,
            usage: TokenUsage::default(),
        };
        let mut by_index: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
        for e in events {
            match e {
                RespEvent::TextDelta { text, .. } => s.text.push_str(text),
                RespEvent::ReasoningDelta { text, .. } => s.reasoning.push_str(text),
                RespEvent::ToolCallStart { index, id, name } => {
                    by_index.insert(*index, (id.clone(), name.clone(), String::new()));
                }
                RespEvent::ToolArgsDelta { index, json } => {
                    if let Some(t) = by_index.get_mut(index) {
                        t.2.push_str(json);
                    }
                }
                RespEvent::Stop { reason, usage } => {
                    s.stop = Some(*reason);
                    s.usage = *usage;
                }
                _ => {}
            }
        }
        s.tools = by_index.into_values().collect();
        s
    }

    #[test]
    fn finish_reasons_map_both_ways() {
        for (wire, ir) in [
            ("stop", StopReason::EndTurn),
            ("length", StopReason::MaxTokens),
            ("tool_calls", StopReason::ToolUse),
            ("content_filter", StopReason::Refusal),
        ] {
            assert_eq!(parse_finish_reason(wire), ir);
            assert_eq!(render_finish_reason(ir), wire);
        }
        // StopSequence has no distinct wire value; it degrades to "stop".
        assert_eq!(render_finish_reason(StopReason::StopSequence), "stop");
    }

    #[test]
    fn tool_results_render_before_new_user_content() {
        // A single IR user turn holding a result + text must emit the tool message
        // first, or the upstream sees a tool reply with no preceding call.
        let mut req = ChatRequest::new("m");
        req.messages.push(Message::assistant(vec![Part::ToolCall {
            id: "c1".into(),
            name: "Read".into(),
            input: json!({}),
        }]));
        req.messages.push(Message::user(vec![
            Part::ToolResult {
                id: "c1".into(),
                content: "out".into(),
                is_error: false,
            },
            Part::Text("and now this".into()),
        ]));
        let out = render_request(&req);
        let roles: Vec<&str> = out["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["assistant", "tool", "user"]);
    }

    #[test]
    fn text_content_renders_as_a_string_not_an_array_of_parts() {
        // Chat Completions types assistant `content` as `string | null`, and
        // OpenAI-compatible servers (NIM) reject the array-of-parts form. An
        // Anthropic client's multi-block turns must therefore be flattened.
        let mut req = ChatRequest::new("m");
        req.messages.push(Message::user(vec![
            Part::Text("hello ".into()),
            Part::Text("world".into()),
        ]));
        req.messages.push(Message::assistant(vec![
            Part::Text("one ".into()),
            Part::Text("two".into()),
        ]));
        let out = render_request(&req);
        assert_eq!(out["messages"][0]["content"], json!("hello world"));
        assert_eq!(out["messages"][1]["content"], json!("one two"));
    }

    #[test]
    fn an_assistant_turn_of_only_tool_calls_sends_null_content() {
        // Not an empty string: OpenAI expects `null` when the turn carries no
        // text, and some servers reject `""` alongside tool_calls.
        let mut req = ChatRequest::new("m");
        req.messages.push(Message::assistant(vec![Part::ToolCall {
            id: "c1".into(),
            name: "Read".into(),
            input: json!({"path": "/x"}),
        }]));
        let out = render_request(&req);
        assert_eq!(out["messages"][0]["content"], Value::Null);
        assert_eq!(
            out["messages"][0]["tool_calls"][0]["function"]["name"],
            "Read"
        );
    }

    #[test]
    fn an_image_still_forces_the_parts_array() {
        // The array form is legal for user content and is the only way to carry
        // an image, so flattening must not apply there.
        let mut req = ChatRequest::new("m");
        req.messages.push(Message::user(vec![
            Part::Text("look".into()),
            Part::Image {
                media_type: "image/png".into(),
                source: ImageSource::Base64("AAAA".into()),
            },
        ]));
        let out = render_request(&req);
        let content = &out["messages"][0]["content"];
        assert!(content.is_array(), "image turn must keep content parts");
        assert_eq!(content[0]["text"], "look");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }
}
