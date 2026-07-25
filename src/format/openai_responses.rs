//! OpenAI Responses API adapter (`/v1/responses`) — Codex CLI's native surface.
//!
//! Request: `{model, input, instructions, tools, tool_choice, stream,
//! max_output_tokens, temperature, top_p, reasoning}`. `input` is a string or a
//! list of typed items: `message` (with `input_text`/`input_image` content),
//! `function_call`, `function_call_output`, `reasoning`.
//!
//! Response: `output` is a list of items — `message` (with `output_text`),
//! `function_call`, `reasoning`. Streaming uses *typed* SSE events
//! (`response.created`, `response.output_item.added`,
//! `response.output_text.delta`, `response.function_call_arguments.delta`,
//! `response.output_item.done`, `response.completed`), with usage on
//! `response.completed`.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::format::{LineBuffer, StreamParser, StreamRenderer, sse_data, u64_at};
use crate::ir::{
    ChatRequest, ImageSource, Message, Part, Reasoning, RespEvent, Role, StopReason, TokenUsage,
    Tool, ToolChoice,
};

const KNOWN_REQUEST_FIELDS: &[&str] = &[
    "model",
    "input",
    "instructions",
    "tools",
    "tool_choice",
    "stream",
    "max_output_tokens",
    "temperature",
    "top_p",
    "reasoning",
];

pub fn parse_request(body: &Value) -> ChatRequest {
    let mut req = ChatRequest::new(
        body.get("model")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );

    if let Some(instr) = body.get("instructions").and_then(Value::as_str)
        && !instr.is_empty()
    {
        req.system.push(instr.to_string());
    }

    match body.get("input") {
        Some(Value::String(s)) => req.messages.push(Message::text(Role::User, s.clone())),
        Some(Value::Array(items)) => {
            for item in items {
                absorb_input_item(&mut req, item);
            }
        }
        _ => {}
    }

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        req.tools = tools
            .iter()
            .filter_map(|t| {
                // Responses puts function fields at the top level of the tool,
                // not nested under `function` as Chat Completions does.
                if t.get("type").and_then(Value::as_str) != Some("function") {
                    return None;
                }
                Some(Tool {
                    name: t.get("name").and_then(Value::as_str)?.to_string(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    schema: t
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
            .get("name")
            .and_then(Value::as_str)
            .map(|n| ToolChoice::Named(n.to_string())),
        _ => None,
    });

    req.max_output_tokens = body.get("max_output_tokens").and_then(Value::as_u64);
    req.temperature = body.get("temperature").and_then(Value::as_f64);
    req.top_p = body.get("top_p").and_then(Value::as_f64);
    req.stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if let Some(r) = body.get("reasoning") {
        req.reasoning = Some(Reasoning {
            enabled: true,
            effort: r.get("effort").and_then(Value::as_str).map(str::to_string),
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

fn absorb_input_item(req: &mut ChatRequest, item: &Value) {
    match item
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message")
    {
        "message" => {
            let role = match item.get("role").and_then(Value::as_str) {
                Some("assistant") => Role::Assistant,
                // A system/developer item is instructions, not a turn.
                Some("system") | Some("developer") => {
                    let text = item_text(item.get("content"));
                    if !text.is_empty() {
                        req.system.push(text);
                    }
                    return;
                }
                _ => Role::User,
            };
            let content = parse_item_content(item.get("content"));
            req.messages.push(Message { role, content });
        }
        "function_call" => {
            let part = Part::ToolCall {
                // call_id is the cross-item correlation key; `id` is the item's
                // own identity, which the IR does not model.
                id: item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                input: item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .and_then(|a| serde_json::from_str(a).ok())
                    .unwrap_or(json!({})),
            };
            match req.messages.last_mut() {
                Some(last) if last.role == Role::Assistant => last.content.push(part),
                _ => req.messages.push(Message::assistant(vec![part])),
            }
        }
        "function_call_output" => {
            let part = Part::ToolResult {
                id: item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                content: match item.get("output") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                },
                is_error: false,
            };
            match req.messages.last_mut() {
                Some(last) if last.role == Role::User => last.content.push(part),
                _ => req.messages.push(Message::user(vec![part])),
            }
        }
        "reasoning" => {
            // Reasoning summary text, when present.
            let text = item
                .get("summary")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            let part = Part::Reasoning {
                text,
                signature: None,
            };
            match req.messages.last_mut() {
                Some(last) if last.role == Role::Assistant => last.content.push(part),
                _ => req.messages.push(Message::assistant(vec![part])),
            }
        }
        _ => {}
    }
}

fn item_text(content: Option<&Value>) -> String {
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

fn parse_item_content(content: Option<&Value>) -> Vec<Part> {
    match content {
        Some(Value::String(s)) if !s.is_empty() => vec![Part::Text(s.clone())],
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str)? {
                "input_text" | "output_text" | "text" => Some(Part::Text(
                    p.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                )),
                "input_image" => {
                    let url = p.get("image_url").and_then(Value::as_str)?;
                    Some(parse_image_url(url))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_image_url(url: &str) -> Part {
    if let Some(rest) = url.strip_prefix("data:")
        && let Some((meta, data)) = rest.split_once(',')
    {
        return Part::Image {
            media_type: meta.trim_end_matches(";base64").to_string(),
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
    let mut input: Vec<Value> = Vec::new();

    for msg in &req.messages {
        // Content parts of a turn become one `message` item; tool calls and
        // results are siblings of it, not nested inside.
        let mut parts: Vec<Value> = Vec::new();
        let mut siblings: Vec<Value> = Vec::new();
        let text_type = match msg.role {
            Role::User => "input_text",
            Role::Assistant => "output_text",
        };
        for part in &msg.content {
            match part {
                Part::Text(t) => parts.push(json!({"type": text_type, "text": t})),
                Part::Image { media_type, source } => parts.push(json!({
                    "type": "input_image",
                    "image_url": render_image_url(media_type, source),
                })),
                Part::ToolCall { id, name, input } => siblings.push(json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": input.to_string(),
                })),
                Part::ToolResult { id, content, .. } => siblings.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": content,
                })),
                Part::Reasoning { text, .. } => {
                    if !text.is_empty() {
                        siblings.push(json!({
                            "type": "reasoning",
                            "summary": [{"type": "summary_text", "text": text}],
                        }));
                    }
                }
            }
        }
        // Tool results/calls precede fresh message content for the same reason as
        // in Chat Completions: they answer the previous turn.
        input.extend(siblings);
        if !parts.is_empty() {
            let role = match msg.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            input.push(json!({"type": "message", "role": role, "content": parts}));
        }
    }

    let mut out = Map::new();
    out.insert("model".into(), json!(req.model));
    if !req.system.is_empty() {
        out.insert("instructions".into(), json!(req.system_text()));
    }
    out.insert("input".into(), Value::Array(input));
    if !req.tools.is_empty() {
        out.insert(
            "tools".into(),
            Value::Array(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.schema,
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
                ToolChoice::Named(n) => json!({"type": "function", "name": n}),
            },
        );
    }
    if let Some(m) = req.max_output_tokens {
        out.insert("max_output_tokens".into(), json!(m));
    }
    if let Some(t) = req.temperature {
        out.insert("temperature".into(), json!(t));
    }
    if let Some(p) = req.top_p {
        out.insert("top_p".into(), json!(p));
    }
    if req.stream {
        out.insert("stream".into(), json!(true));
    }
    if let Some(r) = &req.reasoning
        && r.enabled
    {
        let mut reasoning = Map::new();
        if let Some(effort) = &r.effort {
            reasoning.insert("effort".into(), json!(effort));
        }
        out.insert("reasoning".into(), Value::Object(reasoning));
    }
    // `stop` has no Responses equivalent and is dropped here (documented loss).
    for (k, v) in &req.passthrough {
        out.entry(k.clone()).or_insert_with(|| v.clone());
    }
    Value::Object(out)
}

// ---- Response parsing ------------------------------------------------------

/// Streaming (and non-streaming) Responses parser. Output-item indices map
/// straight onto the IR's index space.
pub struct Parser {
    lines: LineBuffer,
    json_buf: Vec<u8>,
    mode: Option<Mode>,
    started: bool,
    usage: TokenUsage,
    id: String,
    model: String,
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
            id: String::new(),
            model: String::new(),
        }
    }

    fn absorb_usage(&mut self, response: &Value) {
        if let Some(u) = response.get("usage").filter(|u| !u.is_null()) {
            let cached = u
                .get("input_tokens_details")
                .map(|d| u64_at(d, "cached_tokens"))
                .unwrap_or(0);
            self.usage.cache_read = cached;
            self.usage.input = u64_at(u, "input_tokens").saturating_sub(cached);
            self.usage.output = u64_at(u, "output_tokens");
        }
    }

    fn absorb_event(&mut self, event: &Value) -> Vec<RespEvent> {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let mut out = Vec::new();
        match kind {
            "response.created" | "response.in_progress" => {
                if let Some(resp) = event.get("response") {
                    self.id = resp
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    self.model = resp
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    self.absorb_usage(resp);
                }
                if !self.started {
                    self.started = true;
                    out.push(RespEvent::Start {
                        id: self.id.clone(),
                        model: self.model.clone(),
                        usage: self.usage,
                    });
                }
            }
            "response.output_item.added" => {
                let index = u64_at(event, "output_index") as usize;
                if let Some(item) = event.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    out.push(RespEvent::ToolCallStart {
                        index,
                        id: item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                }
            }
            "response.output_text.delta" => out.push(RespEvent::TextDelta {
                index: u64_at(event, "output_index") as usize,
                text: event
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            }),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                out.push(RespEvent::ReasoningDelta {
                    index: u64_at(event, "output_index") as usize,
                    text: event
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                })
            }
            "response.function_call_arguments.delta" => out.push(RespEvent::ToolArgsDelta {
                index: u64_at(event, "output_index") as usize,
                json: event
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            }),
            "response.output_item.done" => out.push(RespEvent::BlockStop {
                index: u64_at(event, "output_index") as usize,
            }),
            "response.completed" | "response.incomplete" | "response.failed" => {
                if let Some(resp) = event.get("response") {
                    self.absorb_usage(resp);
                    if self.model.is_empty() {
                        self.model = resp
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                    }
                }
                let reason = match kind {
                    "response.incomplete" => event
                        .get("response")
                        .and_then(|r| r.get("incomplete_details"))
                        .and_then(|d| d.get("reason"))
                        .and_then(Value::as_str)
                        .map(|r| {
                            if r == "max_output_tokens" {
                                StopReason::MaxTokens
                            } else {
                                StopReason::Refusal
                            }
                        })
                        .unwrap_or(StopReason::MaxTokens),
                    "response.failed" => StopReason::Refusal,
                    _ => stop_reason_for(event.get("response")),
                };
                out.push(RespEvent::Stop {
                    reason,
                    usage: self.usage,
                });
            }
            _ => {}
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
                    if let Some(event) = sse_data(&line) {
                        out.extend(self.absorb_event(&event));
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

/// A completed response ends with tool_use when its output holds a function
/// call, else a normal end of turn.
fn stop_reason_for(response: Option<&Value>) -> StopReason {
    let has_call = response
        .and_then(|r| r.get("output"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .any(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
        })
        .unwrap_or(false);
    if has_call {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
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
        parse_response_body(&body)
    }
}

/// Convert a complete non-streaming Response body into IR events.
pub fn parse_response_body(body: &Value) -> Vec<RespEvent> {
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

    if let Some(items) = body.get("output").and_then(Value::as_array) {
        for (index, item) in items.iter().enumerate() {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "message" => {
                    let text = item_text(item.get("content"));
                    if !text.is_empty() {
                        out.push(RespEvent::TextDelta { index, text });
                    }
                }
                "function_call" => {
                    out.push(RespEvent::ToolCallStart {
                        index,
                        id: item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                    out.push(RespEvent::ToolArgsDelta {
                        index,
                        json: item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}")
                            .to_string(),
                    });
                }
                "reasoning" => {
                    let text = item
                        .get("summary")
                        .and_then(Value::as_array)
                        .map(|parts| {
                            parts
                                .iter()
                                .filter_map(|p| p.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("")
                        })
                        .unwrap_or_default();
                    if !text.is_empty() {
                        out.push(RespEvent::ReasoningDelta { index, text });
                    }
                }
                _ => continue,
            }
            out.push(RespEvent::BlockStop { index });
        }
    }

    out.push(RespEvent::Stop {
        reason: stop_reason_for(Some(body)),
        usage: acc.usage,
    });
    out
}

// ---- Response rendering ----------------------------------------------------

pub struct Renderer {
    model: String,
    streaming: bool,
    id: String,
    items: BTreeMap<usize, Item>,
    stop: Option<StopReason>,
    usage: TokenUsage,
    seq: u64,
}

enum Item {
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
            id: String::new(),
            items: BTreeMap::new(),
            stop: None,
            usage: TokenUsage::default(),
            seq: 0,
        }
    }

    fn id_or_default(&self) -> String {
        if self.id.is_empty() {
            "resp_switchboard".to_string()
        } else {
            self.id.clone()
        }
    }

    fn frame(&mut self, kind: &str, mut data: Value) -> String {
        self.seq += 1;
        data["type"] = json!(kind);
        data["sequence_number"] = json!(self.seq);
        format!("event: {kind}\ndata: {data}\n\n")
    }

    fn usage_json(usage: &TokenUsage) -> Value {
        let input = usage.input + usage.cache_read + usage.cache_creation;
        json!({
            "input_tokens": input,
            "input_tokens_details": {"cached_tokens": usage.cache_read},
            "output_tokens": usage.output,
            "total_tokens": input + usage.output,
        })
    }

    fn output_items(&self) -> Vec<Value> {
        self.items
            .values()
            .map(|item| match item {
                Item::Text(t) => json!({
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": t}],
                }),
                Item::Reasoning(t) => json!({
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": t}],
                }),
                Item::ToolCall { id, name, args } => json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": if args.is_empty() { "{}" } else { args },
                    "status": "completed",
                }),
            })
            .collect()
    }

    /// The accumulated non-streaming Response body.
    pub fn response_body(&self) -> Value {
        let incomplete = self.stop == Some(StopReason::MaxTokens);
        json!({
            "id": self.id_or_default(),
            "object": "response",
            "model": self.model,
            "status": if incomplete { "incomplete" } else { "completed" },
            "incomplete_details": if incomplete {
                json!({"reason": "max_output_tokens"})
            } else {
                Value::Null
            },
            "output": self.output_items(),
            "usage": Self::usage_json(&self.usage),
        })
    }

    /// Open an output item on first delta, emitting `output_item.added`.
    fn ensure_item(&mut self, index: usize, item: Item) -> Vec<String> {
        if self.items.contains_key(&index) {
            return Vec::new();
        }
        let added = match &item {
            Item::Text(_) => json!({
                "type": "message", "role": "assistant", "status": "in_progress", "content": [],
            }),
            Item::Reasoning(_) => json!({"type": "reasoning", "summary": []}),
            Item::ToolCall { id, name, .. } => json!({
                "type": "function_call", "call_id": id, "name": name,
                "arguments": "", "status": "in_progress",
            }),
        };
        self.items.insert(index, item);
        if !self.streaming {
            return Vec::new();
        }
        vec![self.frame(
            "response.output_item.added",
            json!({"output_index": index, "item": added}),
        )]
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
                let body = json!({
                    "response": {
                        "id": self.id_or_default(),
                        "object": "response",
                        "model": self.model,
                        "status": "in_progress",
                        "output": [],
                    },
                });
                vec![self.frame("response.created", body)]
            }
            RespEvent::TextDelta { index, text } => {
                let mut out = self.ensure_item(*index, Item::Text(String::new()));
                if let Some(Item::Text(buf)) = self.items.get_mut(index) {
                    buf.push_str(text);
                }
                if self.streaming {
                    let frame = self.frame(
                        "response.output_text.delta",
                        json!({"output_index": index, "content_index": 0, "delta": text}),
                    );
                    out.push(frame);
                }
                out
            }
            RespEvent::ReasoningDelta { index, text } => {
                let mut out = self.ensure_item(*index, Item::Reasoning(String::new()));
                if let Some(Item::Reasoning(buf)) = self.items.get_mut(index) {
                    buf.push_str(text);
                }
                if self.streaming {
                    let frame = self.frame(
                        "response.reasoning_summary_text.delta",
                        json!({"output_index": index, "summary_index": 0, "delta": text}),
                    );
                    out.push(frame);
                }
                out
            }
            RespEvent::ToolCallStart { index, id, name } => self.ensure_item(
                *index,
                Item::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    args: String::new(),
                },
            ),
            RespEvent::ToolArgsDelta { index, json: j } => {
                if let Some(Item::ToolCall { args, .. }) = self.items.get_mut(index) {
                    args.push_str(j);
                }
                if self.streaming {
                    vec![self.frame(
                        "response.function_call_arguments.delta",
                        json!({"output_index": index, "delta": j}),
                    )]
                } else {
                    Vec::new()
                }
            }
            RespEvent::BlockStop { index } => {
                if !self.streaming {
                    return Vec::new();
                }
                // output_item.done carries the finished item, so build it from
                // what has accumulated at this index.
                let item = self
                    .items
                    .get(index)
                    .map(|item| match item {
                        Item::Text(t) => json!({
                            "type": "message", "role": "assistant", "status": "completed",
                            "content": [{"type": "output_text", "text": t}],
                        }),
                        Item::Reasoning(t) => json!({
                            "type": "reasoning",
                            "summary": [{"type": "summary_text", "text": t}],
                        }),
                        Item::ToolCall { id, name, args } => json!({
                            "type": "function_call", "call_id": id, "name": name,
                            "arguments": if args.is_empty() { "{}" } else { args },
                            "status": "completed",
                        }),
                    })
                    .unwrap_or(Value::Null);
                vec![self.frame(
                    "response.output_item.done",
                    json!({"output_index": index, "item": item}),
                )]
            }
            RespEvent::Stop { reason, usage } => {
                self.stop = Some(*reason);
                self.usage = *usage;
                if !self.streaming {
                    return Vec::new();
                }
                let incomplete = *reason == StopReason::MaxTokens;
                let body = json!({"response": self.response_body()});
                let kind = if incomplete {
                    "response.incomplete"
                } else {
                    "response.completed"
                };
                vec![self.frame(kind, body)]
            }
        }
    }

    fn finish(&mut self) -> Vec<String> {
        if self.streaming {
            Vec::new()
        } else {
            vec![self.response_body().to_string()]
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
            "instructions": "be terse",
            "input": [
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "look"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
                ]},
                {"type": "function_call", "call_id": "call_1", "name": "Read",
                 "arguments": "{\"path\":\"/x\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "file body"},
            ],
            "tools": [{"type": "function", "name": "Read", "description": "read",
                       "parameters": {"type": "object"}}],
            "tool_choice": "auto",
            "max_output_tokens": 2048,
            "stream": true,
            "reasoning": {"effort": "high"},
        });
        let req = parse_request(&body);
        assert_eq!(req.system, vec!["be terse"]);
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
        assert_eq!(req.max_output_tokens, Some(2048));
        assert_eq!(
            req.reasoning,
            Some(Reasoning {
                enabled: true,
                effort: Some("high".into())
            })
        );
        assert_eq!(parse_request(&render_request(&req)), req);
    }

    #[test]
    fn bare_string_input_becomes_a_user_turn() {
        let req = parse_request(&json!({"model": "m", "input": "hello"}));
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].content, vec![Part::Text("hello".into())]);
    }

    #[test]
    fn system_role_input_item_hoists_to_instructions() {
        let req = parse_request(&json!({
            "model": "m",
            "input": [{"type": "message", "role": "system", "content": "sys text"}],
        }));
        assert_eq!(req.system, vec!["sys text"]);
        assert!(req.messages.is_empty());
        assert_eq!(render_request(&req)["instructions"], json!("sys text"));
    }

    const SSE: &str = "event: response.created\n\
data: {\"type\":\"response.created\",\"sequence_number\":1,\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"status\":\"in_progress\",\"output\":[]}}\n\
\n\
event: response.output_item.added\n\
data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\
\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Hi\"}\n\
\n\
event: response.output_item.done\n\
data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\"}}\n\
\n\
event: response.output_item.added\n\
data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"Read\",\"arguments\":\"\"}}\n\
\n\
event: response.function_call_arguments.delta\n\
data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\\\"p\\\":1}\"}\n\
\n\
event: response.output_item.done\n\
data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\"}}\n\
\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"status\":\"completed\",\"output\":[{\"type\":\"message\"},{\"type\":\"function_call\"}],\"usage\":{\"input_tokens\":110,\"input_tokens_details\":{\"cached_tokens\":100},\"output_tokens\":42,\"total_tokens\":152}}}\n\n";

    #[test]
    fn sse_parses_typed_events() {
        let events = parse_all(SSE, SSE.len());
        assert_eq!(
            events[0],
            RespEvent::Start {
                id: "resp_1".into(),
                model: "gpt-5".into(),
                usage: TokenUsage::default(),
            }
        );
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
        assert!(events.contains(&RespEvent::BlockStop { index: 0 }));
        // input_tokens (110) includes cached (100); the IR splits them.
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
    }

    #[test]
    fn sse_parse_is_chunk_boundary_independent() {
        let reference = parse_all(SSE, SSE.len());
        for size in [1, 2, 3, 11, 37, 256] {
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
        assert_eq!(parse_all(&wire, 13), events);
    }

    #[test]
    fn non_streaming_body_renders_and_reparses() {
        let events = parse_all(SSE, 16);
        let mut r = Renderer::new("gpt-5".into(), false);
        for e in &events {
            assert!(r.render(e).is_empty());
        }
        let body: Value = serde_json::from_str(&r.finish()[0]).unwrap();
        assert_eq!(body["object"], "response");
        assert_eq!(body["status"], "completed");
        assert_eq!(body["output"][0]["content"][0]["text"], "Hi");
        assert_eq!(body["output"][1]["type"], "function_call");
        assert_eq!(body["output"][1]["arguments"], "{\"p\":1}");
        assert_eq!(body["usage"]["input_tokens"], 110);
        assert_eq!(body["usage"]["input_tokens_details"]["cached_tokens"], 100);

        // Re-parsing recovers the same content and final usage.
        let reparsed = parse_all(&body.to_string(), 32);
        assert!(reparsed.contains(&RespEvent::TextDelta {
            index: 0,
            text: "Hi".into()
        }));
        assert_eq!(reparsed.last().unwrap(), events.last().unwrap());
    }

    #[test]
    fn incomplete_response_maps_to_max_tokens() {
        let sse = "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r\",\"model\":\"m\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n";
        let events = parse_all(sse, 7);
        assert!(matches!(
            events.last().unwrap(),
            RespEvent::Stop {
                reason: StopReason::MaxTokens,
                ..
            }
        ));
    }

    #[test]
    fn tool_results_render_before_new_user_content() {
        let mut req = ChatRequest::new("m");
        req.messages.push(Message::user(vec![
            Part::ToolResult {
                id: "c1".into(),
                content: "out".into(),
                is_error: false,
            },
            Part::Text("next".into()),
        ]));
        let out = render_request(&req);
        let types: Vec<&str> = out["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["function_call_output", "message"]);
    }
}
