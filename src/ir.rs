//! Format-neutral intermediate representation.
//!
//! Translating between N wire formats pairwise costs N² translators; going
//! through this IR costs 2N (one parse + one render per format). Each format
//! adapter implements `parse_request`/`render_request` and a streaming
//! response parser/renderer against these types.
//!
//! The IR must be rich enough to carry the union of what the supported formats
//! express, because a crossing translation is only as lossless as the IR. When
//! a field has no equivalent in the target format, the adapter drops it — that
//! loss is explicit and testable, not silent.
//!
//! Identity pairs (same ingress and egress format) never touch the IR at all:
//! the proxy forwards those bodies byte-for-byte.

use serde_json::{Map, Value};

/// A chat-completion request, independent of wire format.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    /// System/developer instructions. Multiple entries concatenate (Anthropic
    /// allows a block list; OpenAI has one system message).
    pub system: Vec<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub tool_choice: Option<ToolChoice>,
    pub max_output_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub stop: Vec<String>,
    pub stream: bool,
    pub reasoning: Option<Reasoning>,
    /// Opaque per-request metadata (Anthropic's `metadata`, carrying the
    /// session id switchboard observes on).
    pub metadata: Option<Value>,
    /// Fields the source format carried that the IR has no slot for. Kept so a
    /// round trip back to the *same* format is lossless. Renderers replay them
    /// verbatim, so [`crate::translate::request`] clears this when the formats
    /// differ — the target provider would reject fields it does not know.
    pub passthrough: Map<String, Value>,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            system: Vec::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            tool_choice: None,
            max_output_tokens: None,
            temperature: None,
            top_p: None,
            stop: Vec::new(),
            stream: false,
            reasoning: None,
            metadata: None,
            passthrough: Map::new(),
        }
    }

    /// All system text as one string, for formats with a single system slot.
    pub fn system_text(&self) -> String {
        self.system.join("\n\n")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// One conversation turn. System instructions are hoisted to
/// `ChatRequest::system`, and tool results ride as `Part::ToolResult` inside a
/// user turn, so only these two roles exist here.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Part>,
}

impl Message {
    pub fn user(content: Vec<Part>) -> Message {
        Message {
            role: Role::User,
            content,
        }
    }

    pub fn assistant(content: Vec<Part>) -> Message {
        Message {
            role: Role::Assistant,
            content,
        }
    }

    pub fn text(role: Role, text: impl Into<String>) -> Message {
        Message {
            role,
            content: vec![Part::Text(text.into())],
        }
    }
}

/// A piece of message content.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Text(String),
    Image {
        media_type: String,
        source: ImageSource,
    },
    /// The model asked to call a tool.
    ToolCall {
        id: String,
        name: String,
        input: Value,
    },
    /// The caller is returning a tool's output.
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
    /// Model reasoning. `signature` is Anthropic's opaque block signature,
    /// which must be replayed verbatim on the same model and has no OpenAI
    /// equivalent.
    Reasoning {
        text: String,
        signature: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    /// Raw base64 payload (no data: prefix).
    Base64(String),
    Url(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's input object.
    pub schema: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolChoice {
    /// Model decides (the default everywhere).
    Auto,
    /// Model must call some tool.
    Any,
    /// Model must not call tools.
    None,
    /// Model must call this specific tool.
    Named(String),
}

/// Reasoning/thinking configuration. Anthropic expresses this as `thinking` +
/// `output_config.effort`; OpenAI Responses as `reasoning.effort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reasoning {
    pub enabled: bool,
    pub effort: Option<String>,
}

// ---- Response side ---------------------------------------------------------

/// Token accounting, format-neutral. Mirrors `crate::usage::Usage` but lives
/// here so the IR doesn't depend on the observation layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub output: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    StopSequence,
    ToolUse,
    Refusal,
}

/// One step of a response, streaming or not. A non-streaming response is parsed
/// into the same event sequence, so renderers have a single input shape.
///
/// `index` is the content-block index within the response; formats that don't
/// carry one (OpenAI Chat deltas) synthesize it.
#[derive(Debug, Clone, PartialEq)]
pub enum RespEvent {
    Start {
        id: String,
        model: String,
        usage: TokenUsage,
    },
    TextDelta {
        index: usize,
        text: String,
    },
    ReasoningDelta {
        index: usize,
        text: String,
    },
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    /// Incremental JSON text for the in-progress tool call's arguments.
    ToolArgsDelta {
        index: usize,
        json: String,
    },
    BlockStop {
        index: usize,
    },
    Stop {
        reason: StopReason,
        usage: TokenUsage,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn system_text_joins_blocks() {
        let mut req = ChatRequest::new("m");
        req.system.push("first".into());
        req.system.push("second".into());
        assert_eq!(req.system_text(), "first\n\nsecond");
    }

    #[test]
    fn system_text_empty_when_no_system() {
        assert_eq!(ChatRequest::new("m").system_text(), "");
    }

    #[test]
    fn message_helpers_build_expected_shapes() {
        let m = Message::text(Role::User, "hi");
        assert_eq!(m.role, Role::User);
        assert_eq!(m.content, vec![Part::Text("hi".into())]);

        let a = Message::assistant(vec![Part::ToolCall {
            id: "t1".into(),
            name: "Read".into(),
            input: json!({"path": "/x"}),
        }]);
        assert_eq!(a.role, Role::Assistant);
    }
}
