use std::collections::HashMap;

use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};

pub fn document(body: &str) -> Result<Value, &'static str> {
    let v: Value = serde_json::from_str(body).map_err(|_| "invalid Messages JSON")?;
    if v["type"] != "message"
        || !v["content"].is_array()
        || !v["error"].is_null()
        || v["stop_reason"].as_str().is_none_or(str::is_empty)
    {
        return Err("missing final Messages document");
    }
    Ok(v)
}

/// Anthropic Messages API request.
#[derive(Debug, Clone, Serialize)]
pub struct MessagesRequest {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemPrompt>,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    #[serde(default)]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    /// Unknown/extra fields preserved and forwarded upstream.
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Deserialize)]
struct RawMessagesRequest {
    model: String,
    system: Option<SystemPrompt>,
    messages: Vec<RawMessage>,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    top_k: Option<u32>,
    stop_sequences: Option<Vec<String>>,
    #[serde(default)]
    stream: bool,
    tools: Option<Vec<Tool>>,
    tool_choice: Option<Value>,
    thinking: Option<ThinkingConfig>,
    metadata: Option<Value>,
    #[serde(flatten)]
    extra: HashMap<String, Value>,
}

#[derive(Deserialize)]
struct RawMessage {
    role: String,
    content: MessageContent,
}

impl<'de> Deserialize<'de> for MessagesRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawMessagesRequest::deserialize(deserializer)?;
        normalize_messages_request(raw).map_err(de::Error::custom)
    }
}

fn normalize_messages_request(raw: RawMessagesRequest) -> Result<MessagesRequest, String> {
    let mut system = raw.system;
    let mut messages = Vec::with_capacity(raw.messages.len());

    for (index, raw_message) in raw.messages.into_iter().enumerate() {
        match raw_message.role.as_str() {
            "user" => messages.push(Message {
                role: Role::User,
                content: raw_message.content,
            }),
            "assistant" => messages.push(Message {
                role: Role::Assistant,
                content: raw_message.content,
            }),
            "system" => {
                if let Some(inline_system) = system_prompt_from_message_content(raw_message.content)
                {
                    append_system_prompt(&mut system, inline_system);
                }
            }
            other => {
                return Err(format!(
                    "messages[{index}].role: unknown variant `{other}`, expected `user`, `assistant`, or `system`"
                ));
            }
        }
    }

    Ok(MessagesRequest {
        model: raw.model,
        system,
        messages,
        max_tokens: raw.max_tokens,
        temperature: raw.temperature,
        top_p: raw.top_p,
        top_k: raw.top_k,
        stop_sequences: raw.stop_sequences,
        stream: raw.stream,
        tools: raw.tools,
        tool_choice: raw.tool_choice,
        thinking: raw.thinking,
        metadata: raw.metadata,
        extra: raw.extra,
    })
}

fn system_prompt_from_message_content(content: MessageContent) -> Option<SystemPrompt> {
    match content {
        MessageContent::Text(text) if text.is_empty() => None,
        MessageContent::Text(text) => Some(SystemPrompt::Text(text)),
        MessageContent::Blocks(blocks) if blocks.is_empty() => None,
        MessageContent::Blocks(blocks) => Some(SystemPrompt::Blocks(blocks)),
    }
}

fn append_system_prompt(system: &mut Option<SystemPrompt>, incoming: SystemPrompt) {
    *system = Some(match (system.take(), incoming) {
        (None, incoming) => incoming,
        (Some(SystemPrompt::Text(mut existing)), SystemPrompt::Text(incoming)) => {
            if existing.is_empty() {
                SystemPrompt::Text(incoming)
            } else if incoming.is_empty() {
                SystemPrompt::Text(existing)
            } else {
                existing.push_str("\n\n");
                existing.push_str(&incoming);
                SystemPrompt::Text(existing)
            }
        }
        (Some(SystemPrompt::Text(existing)), SystemPrompt::Blocks(mut incoming)) => {
            let mut blocks = Vec::with_capacity(incoming.len() + usize::from(!existing.is_empty()));
            if !existing.is_empty() {
                blocks.push(Content::Text { text: existing });
            }
            blocks.append(&mut incoming);
            SystemPrompt::Blocks(blocks)
        }
        (Some(SystemPrompt::Blocks(mut existing)), SystemPrompt::Text(incoming)) => {
            if !incoming.is_empty() {
                existing.push(Content::Text { text: incoming });
            }
            SystemPrompt::Blocks(existing)
        }
        (Some(SystemPrompt::Blocks(mut existing)), SystemPrompt::Blocks(mut incoming)) => {
            existing.append(&mut incoming);
            SystemPrompt::Blocks(existing)
        }
    });
}

/// System prompt: either a plain string or an array of content blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SystemPrompt {
    Text(String),
    Blocks(Vec<Content>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: MessageContent,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    System,
    Developer,
}

impl Role {
    pub fn is_instruction(&self) -> bool {
        matches!(self, Self::System | Self::Developer)
    }
}

impl MessagesRequest {
    /// Preserve the established top-level-only representation on upstreams
    /// speaking Anthropic Messages. OpenAI transports keep these turns in place.
    pub fn lift_instructions_for_messages_api(&mut self) {
        if !self.messages.iter().any(|m| m.role.is_instruction()) {
            return;
        }
        self.messages = std::mem::take(&mut self.messages)
            .into_iter()
            .filter_map(|message| {
                if !message.role.is_instruction() {
                    return Some(message);
                }
                if let Some(prompt) = system_prompt_from_message_content(message.content) {
                    append_system_prompt(&mut self.system, prompt);
                }
                None
            })
            .collect();
    }
}

/// Message content: either a single text string or an array of content blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<Content>),
}

#[derive(Debug, Clone)]
pub enum Content {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: Option<Value>,
        is_error: Option<bool>,
    },
    ServerToolUse {
        id: String,
        name: String,
        input: Value,
    },
    WebSearchToolResult {
        tool_use_id: String,
        content: Value,
    },
    Unknown(Value),
}

impl Serialize for Content {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Content::Text { text } => json!({
                "type": "text",
                "text": text,
            })
            .serialize(serializer),
            Content::Thinking {
                thinking,
                signature,
            } => {
                let mut value = json!({
                    "type": "thinking",
                    "thinking": thinking,
                });
                if let Some(signature) = signature {
                    value["signature"] = json!(signature);
                }
                value.serialize(serializer)
            }
            Content::ToolUse { id, name, input } => json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": input,
            })
            .serialize(serializer),
            Content::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let mut value = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                });
                if let Some(content) = content {
                    value["content"] = content.clone();
                }
                if let Some(is_error) = is_error {
                    value["is_error"] = json!(is_error);
                }
                value.serialize(serializer)
            }
            Content::ServerToolUse { id, name, input } => json!({
                "type": "server_tool_use",
                "id": id,
                "name": name,
                "input": input,
            })
            .serialize(serializer),
            Content::WebSearchToolResult {
                tool_use_id,
                content,
            } => json!({
                "type": "web_search_tool_result",
                "tool_use_id": tool_use_id,
                "content": content,
            })
            .serialize(serializer),
            Content::Unknown(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        deserialize_content(value).map_err(de::Error::custom)
    }
}

#[derive(Deserialize)]
struct TextContent {
    text: String,
}

#[derive(Deserialize)]
struct ThinkingContent {
    thinking: String,
    signature: Option<String>,
}

#[derive(Deserialize)]
struct ToolUseContent {
    id: String,
    name: String,
    input: Value,
}

#[derive(Deserialize)]
struct ToolResultContent {
    tool_use_id: String,
    content: Option<Value>,
    is_error: Option<bool>,
}

#[derive(Deserialize)]
struct WebSearchToolResultContent {
    tool_use_id: String,
    #[serde(default)]
    content: Value,
}

fn deserialize_content(value: Value) -> Result<Content, String> {
    let Some(content_type) = value.get("type").and_then(Value::as_str) else {
        return Ok(Content::Unknown(value));
    };

    match content_type {
        "text" => serde_json::from_value::<TextContent>(value)
            .map(|content| Content::Text { text: content.text })
            .map_err(|err| format!("invalid text content block: {err}")),
        "thinking" => serde_json::from_value::<ThinkingContent>(value)
            .map(|content| Content::Thinking {
                thinking: content.thinking,
                signature: content.signature,
            })
            .map_err(|err| format!("invalid thinking content block: {err}")),
        "tool_use" => serde_json::from_value::<ToolUseContent>(value)
            .map(|content| Content::ToolUse {
                id: content.id,
                name: content.name,
                input: content.input,
            })
            .map_err(|err| format!("invalid tool_use content block: {err}")),
        "tool_result" => serde_json::from_value::<ToolResultContent>(value)
            .map(|content| Content::ToolResult {
                tool_use_id: content.tool_use_id,
                content: content.content,
                is_error: content.is_error,
            })
            .map_err(|err| format!("invalid tool_result content block: {err}")),
        "server_tool_use" => serde_json::from_value::<ToolUseContent>(value)
            .map(|content| Content::ServerToolUse {
                id: content.id,
                name: content.name,
                input: content.input,
            })
            .map_err(|err| format!("invalid server_tool_use content block: {err}")),
        "web_search_tool_result" => serde_json::from_value::<WebSearchToolResultContent>(value)
            .map(|content| Content::WebSearchToolResult {
                tool_use_id: content.tool_use_id,
                content: content.content,
            })
            .map_err(|err| format!("invalid web_search_tool_result content block: {err}")),
        _ => Ok(Content::Unknown(value)),
    }
}

#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
    /// Provider-native tool attributes that are not part of a function tool.
    ///
    /// Anthropic server tools (for example `web_search_20250305`) carry their
    /// configuration next to `name`. Keeping those fields losslessly is
    /// required for translating them to another provider's native tool shape.
    pub extra: Map<String, Value>,
}

impl Serialize for Tool {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut object = self.extra.clone();
        object.insert("name".to_string(), json!(self.name));
        if let Some(description) = &self.description {
            object.insert("description".to_string(), json!(description));
        }
        let native_tool = object
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|tool_type| tool_type != "function");
        if !native_tool {
            object.insert("input_schema".to_string(), self.input_schema.clone());
        }
        Value::Object(object).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Tool {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        deserialize_tool(value).map_err(de::Error::custom)
    }
}

fn deserialize_tool(value: Value) -> Result<Tool, String> {
    let Value::Object(mut object) = value else {
        return Err("tool must be an object".to_string());
    };

    let function = object.remove("function");
    let mut function = match function {
        Some(Value::Object(function)) => function,
        Some(_) => return Err("tool.function must be an object".to_string()),
        None => serde_json::Map::new(),
    };

    let name = take_string(&mut function, "name")
        .or_else(|| take_string(&mut object, "name"))
        .ok_or_else(|| "missing field `name`".to_string())?;
    let description = take_string(&mut function, "description")
        .or_else(|| take_string(&mut object, "description"));
    let input_schema = function
        .remove("input_schema")
        .or_else(|| function.remove("parameters"))
        .or_else(|| object.remove("input_schema"))
        .or_else(|| object.remove("parameters"))
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));

    // The OpenAI `{type:function,function:{...}}` wrapper is normalized into
    // the common fields above. Preserve every other provider-native field.
    if object.get("type").and_then(Value::as_str) == Some("function") {
        object.remove("type");
    }
    for (key, value) in function {
        object.entry(key).or_insert(value);
    }

    Ok(Tool {
        name,
        description,
        input_schema,
        extra: object,
    })
}

fn take_string(object: &mut serde_json::Map<String, Value>, key: &str) -> Option<String> {
    object
        .remove(key)
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThinkingConfig {
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub budget_tokens: Option<u32>,
    /// Native Anthropic thinking presentation requested by the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_messages_request_roundtrip() {
        let req = MessagesRequest {
            model: "claude-sonnet-4-20250514".to_string(),
            system: Some(SystemPrompt::Text("You are helpful.".to_string())),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Hello".to_string()),
            }],
            max_tokens: Some(1024),
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: None,
            thinking: None,
            metadata: None,
            extra: HashMap::new(),
        };

        let json = serde_json::to_string(&req).unwrap();
        let parsed: MessagesRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.model, "claude-sonnet-4-20250514");
        assert!(parsed.stream);
    }

    #[test]
    fn messages_request_normalizes_inline_system_message() {
        let parsed: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-opus-4-8",
            "system": "Base instructions.",
            "messages": [
                {"role": "user", "content": "Hi"},
                {"role": "system", "content": "Use strict typing from now on."},
                {"role": "assistant", "content": "Understood."}
            ]
        }))
        .unwrap();

        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[0].role, Role::User);
        assert_eq!(parsed.messages[1].role, Role::Assistant);
        assert!(matches!(
            parsed.system,
            Some(SystemPrompt::Text(text))
                if text == "Base instructions.\n\nUse strict typing from now on."
        ));
    }

    #[test]
    fn messages_request_normalizes_inline_system_blocks() {
        let parsed: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-opus-4-8",
            "system": "Base instructions.",
            "messages": [
                {"role": "user", "content": "Hi"},
                {"role": "system", "content": [
                    {"type": "text", "text": "Use strict typing from now on."}
                ]}
            ]
        }))
        .unwrap();

        let Some(SystemPrompt::Blocks(blocks)) = parsed.system else {
            panic!("expected merged system blocks");
        };
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[0], Content::Text { text } if text == "Base instructions."));
        assert!(
            matches!(&blocks[1], Content::Text { text } if text == "Use strict typing from now on.")
        );
    }

    #[test]
    fn messages_request_rejects_unknown_message_role() {
        let err = serde_json::from_value::<MessagesRequest>(json!({
            "model": "claude-sonnet-4-20250514",
            "messages": [{"role": "developer", "content": "Hi"}]
        }))
        .unwrap_err();

        assert!(err.to_string().contains("unknown variant `developer`"));
    }

    #[test]
    fn content_preserves_unknown_block_roundtrip() {
        let raw = json!({
            "type": "mcp_tool_use",
            "id": "mcp_1",
            "name": "fetch_context",
            "input": {"uri": "repo://context"},
            "server_name": "gitnexus"
        });

        let content: Content = serde_json::from_value(raw.clone()).unwrap();
        let Content::Unknown(preserved) = &content else {
            panic!("expected unknown content block");
        };
        assert_eq!(preserved, &raw);
        assert_eq!(serde_json::to_value(content).unwrap(), raw);
    }

    #[test]
    fn tool_deserializes_anthropic_shape() {
        let tool: Tool = serde_json::from_value(json!({
            "name": "read_file",
            "description": "Read a file",
            "input_schema": {
                "type": "object",
                "properties": {"path": {"type": "string"}}
            }
        }))
        .unwrap();

        assert_eq!(tool.name, "read_file");
        assert_eq!(tool.description.as_deref(), Some("Read a file"));
        assert_eq!(tool.input_schema["properties"]["path"]["type"], "string");
    }

    #[test]
    fn tool_deserializes_openai_responses_shape() {
        let tool: Tool = serde_json::from_value(json!({
            "type": "function",
            "name": "read_file",
            "description": "Read a file",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string"}}
            }
        }))
        .unwrap();

        assert_eq!(tool.name, "read_file");
        assert_eq!(tool.description.as_deref(), Some("Read a file"));
        assert_eq!(tool.input_schema["properties"]["path"]["type"], "string");
    }

    #[test]
    fn tool_deserializes_openai_chat_shape() {
        let tool: Tool = serde_json::from_value(json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}}
                }
            }
        }))
        .unwrap();

        assert_eq!(tool.name, "read_file");
        assert_eq!(tool.description.as_deref(), Some("Read a file"));
        assert_eq!(tool.input_schema["properties"]["path"]["type"], "string");
    }

    #[test]
    fn tool_defaults_missing_schema_to_empty_object() {
        let tool: Tool = serde_json::from_value(json!({
            "type": "function",
            "name": "now"
        }))
        .unwrap();

        assert_eq!(tool.name, "now");
        assert_eq!(
            tool.input_schema,
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn native_web_search_tool_round_trips_without_function_schema() {
        let input = json!({
            "type": "web_search_20250305",
            "name": "web_search",
            "max_uses": 5,
            "allowed_domains": ["example.com"],
            "blocked_domains": ["bad.example"],
            "user_location": {"type": "approximate", "country": "CN"}
        });
        let tool: Tool = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(tool).unwrap();

        assert_eq!(output, input);
        assert!(output.get("input_schema").is_none());
    }

    #[test]
    fn thinking_display_survives_messages_request_round_trip() {
        let request: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": {"type": "adaptive", "display": "updates"}
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&request).unwrap()["thinking"]["display"],
            "updates"
        );
        let thinking: ThinkingConfig = serde_json::from_value(json!({"type": "adaptive"})).unwrap();
        assert!(
            serde_json::to_value(thinking)
                .unwrap()
                .get("display")
                .is_none()
        );
    }
}
