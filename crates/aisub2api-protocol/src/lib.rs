//! Protocol documents, decoders and direct projections. No network or provider dependency.
pub mod chat;
pub mod correlation;
pub mod messages;
pub mod reasoning_markers;
pub mod responses;
pub mod signature;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Write};
use std::mem::size_of;
#[derive(Debug, Clone, Serialize)]
pub struct SseEvent {
    pub event: String,
    pub data: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Messages,
    Chat,
    Responses,
}

#[derive(Debug, Clone)]
pub enum Inbound {
    /// The raw document is kept only until binding. A matching upstream can
    /// preserve extensions on known blocks that the typed view does not model.
    Messages(Box<messages::MessagesRequest>, Option<Value>),
    Chat(Value),
    Responses(Value),
}
impl Inbound {
    pub fn protocol(&self) -> Protocol {
        match self {
            Self::Messages(..) => Protocol::Messages,
            Self::Chat(_) => Protocol::Chat,
            Self::Responses(_) => Protocol::Responses,
        }
    }
    pub fn model(&self) -> &str {
        match self {
            Self::Messages(m, _) => &m.model,
            Self::Chat(v) | Self::Responses(v) => v["model"].as_str().unwrap_or_default(),
        }
    }
    pub fn stream(&self) -> bool {
        match self {
            Self::Messages(m, _) => m.stream,
            Self::Chat(v) | Self::Responses(v) => v["stream"].as_bool().unwrap_or(false),
        }
    }
}

/// Exactly one representation per frame. JSON responses are complete documents.
#[derive(Debug, Clone)]
pub enum Frame {
    Messages(SseEvent),
    Chat(SseEvent),
    Responses(SseEvent),
}
impl Frame {
    pub fn event(&self) -> &SseEvent {
        match self {
            Self::Messages(e) | Self::Chat(e) | Self::Responses(e) => e,
        }
    }
    pub fn response(&self) -> Option<&SseEvent> {
        if let Self::Responses(e) = self {
            Some(e)
        } else {
            None
        }
    }
    pub fn retained_size_bytes(&self) -> Option<u64> {
        sse_event_retained_size(self.event())
    }
}
impl From<SseEvent> for Frame {
    fn from(e: SseEvent) -> Self {
        Self::Messages(e)
    }
}
fn sse_event_retained_size(event: &SseEvent) -> Option<u64> {
    let fixed = u64::try_from(size_of::<SseEvent>()).ok()?;
    let event_name = u64::try_from(event.event.len()).ok()?;
    fixed
        .checked_add(event_name)?
        .checked_add(serialized_json_size(&event.data)?)
}

pub fn serialized_json_size(value: &Value) -> Option<u64> {
    let mut writer = CountingWriter::default();
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(writer.bytes)
}

#[derive(Default)]
struct CountingWriter {
    bytes: u64,
}

impl Write for CountingWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let length = u64::try_from(buffer.len()).map_err(|_| io::Error::other("size overflow"))?;
        self.bytes = self
            .bytes
            .checked_add(length)
            .ok_or_else(|| io::Error::other("size overflow"))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsageMetadata {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

impl ProviderUsageMetadata {
    /// Observe the wire before projection, including late usage-only chunks.
    pub fn observe(&mut self, frame: &Frame) {
        let d = &frame.event().data;
        match frame {
            Frame::Messages(_) => {
                self.observe_messages(&d["message"]["usage"]);
                self.observe_messages(&d["usage"]);
            }
            Frame::Responses(_) => {
                let u = &d["response"]["usage"];
                if u.is_object() {
                    self.merge(&responses::provider_usage_from_responses_usage(u))
                }
            }
            Frame::Chat(_) => {
                if let Some(u) = d.get("usage").filter(|u| u.is_object()) {
                    let mut u = u.clone();
                    u["input_tokens"] = u["prompt_tokens"].clone();
                    u["output_tokens"] = u["completion_tokens"].clone();
                    u["input_tokens_details"] = u["prompt_tokens_details"].clone();
                    u["output_tokens_details"] = u["completion_tokens_details"].clone();
                    self.merge(&responses::provider_usage_from_responses_usage(&u));
                }
            }
        }
    }
    pub fn observe_messages(&mut self, u: &Value) {
        self.merge(&Self {
            input_tokens: u["input_tokens"].as_u64().unwrap_or_default(),
            output_tokens: u["output_tokens"].as_u64().unwrap_or_default(),
            reasoning_output_tokens: u["reasoning_output_tokens"]
                .as_u64()
                .or_else(|| u["reasoning_tokens"].as_u64())
                .unwrap_or_default(),
            cache_creation_input_tokens: u["cache_creation_input_tokens"]
                .as_u64()
                .unwrap_or_default(),
            cache_read_input_tokens: u["cache_read_input_tokens"].as_u64().unwrap_or_default(),
        })
    }
    fn merge(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.max(other.input_tokens);
        self.output_tokens = self.output_tokens.max(other.output_tokens);
        self.reasoning_output_tokens = self
            .reasoning_output_tokens
            .max(other.reasoning_output_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .max(other.cache_creation_input_tokens);
        self.cache_read_input_tokens = self
            .cache_read_input_tokens
            .max(other.cache_read_input_tokens);
    }
}

pub mod aggregate;
pub mod chat_text;
pub mod chat_to_messages;
pub mod chat_tools;
pub mod document;
pub mod lifecycle;
pub mod messages_to_chat;
pub mod messages_to_responses;
pub mod output;
pub mod tool_choice;

/// Reject semantics that cannot cross this specific wire boundary. Native
/// requests retain their original provider extensions without this narrowing.
pub fn validate_translation(
    request: &messages::MessagesRequest,
    target: Protocol,
) -> Result<(), String> {
    use messages::{Content, MessageContent, SystemPrompt};
    if target == Protocol::Messages {
        return Ok(());
    }
    let responses = target == Protocol::Responses;
    if let Some(SystemPrompt::Blocks(parts)) = &request.system
        && parts.iter().any(|p| !matches!(p, Content::Text { .. }))
    {
        return Err("only text system blocks can be translated".into());
    }
    let disabled = request
        .tool_choice
        .as_ref()
        .and_then(|v| v["disable_parallel_tool_use"].as_bool());
    if disabled.is_some()
        && disabled
            == request
                .extra
                .get("parallel_tool_calls")
                .and_then(Value::as_bool)
    {
        return Err("conflicting parallel tool constraints".into());
    }
    for (i, t) in request.tools.iter().flatten().enumerate() {
        match t.extra.get("type").and_then(Value::as_str) {
            Some(k) if responses && (k == "web_search" || k.starts_with("web_search_")) => {}
            None | Some("custom" | "function") => {
                messages_to_responses::validate_function_tool(t, i)?
            }
            _ => {
                return Err(format!(
                    "tools[{i}].type has no equivalent on the selected endpoint"
                ));
            }
        }
    }
    for (i, m) in request.messages.iter().enumerate() {
        let MessageContent::Blocks(parts) = &m.content else {
            continue;
        };
        for (j, p) in parts.iter().enumerate() {
            let supported = match p {
                Content::Unknown(v) if responses => messages_to_responses::supports_part(v, false),
                Content::Unknown(v) => {
                    messages_to_chat::chat_content_part_from_unknown(v).is_some()
                }
                Content::ServerToolUse { name, .. } => responses && name == "web_search",
                Content::WebSearchToolResult { tool_use_id, .. } => {
                    responses
                        && j > 0
                        && matches!(&parts[j-1],Content::ServerToolUse{id,name,..} if id==tool_use_id && name=="web_search")
                }
                Content::ToolResult {
                    content: Some(Value::Array(items)),
                    ..
                } => {
                    items.iter().all(|v| v.get("type").is_none())
                        || items.iter().all(|v| {
                            if !responses {
                                v["type"] == "text" && v["text"].is_string()
                            } else {
                                messages_to_responses::supports_part(v, true)
                            }
                        })
                }
                Content::ToolUse { input, .. } => input.is_object(),
                _ => true,
            };
            if !supported {
                return Err(format!(
                    "messages[{i}].content[{j}] cannot be represented by the selected endpoint"
                ));
            }
        }
    }
    Ok(())
}
