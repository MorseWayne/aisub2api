use std::collections::HashMap;

use crate::messages::{
    Content, Message, MessageContent, MessagesRequest, Role, SystemPrompt, Tool,
};
use serde_json::{Map, Value, json};

const CHAT_FIELDS: &[&str] = &[
    "model",
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "top_p",
    "stop",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "response_format",
    "reasoning_effort",
    "verbosity",
    "service_tier",
    "metadata",
    "prompt_cache_key",
    "safety_identifier",
    "store",
    "n",
    "logprobs",
    "top_logprobs",
    "frequency_penalty",
    "presence_penalty",
    "seed",
    "user",
    "modalities",
    "audio",
    "prediction",
    "web_search_options",
    "functions",
    "function_call",
];

#[derive(Debug)]
pub struct RequestError {
    pub message: String,
    pub param: Option<String>,
}

impl RequestError {
    fn invalid(param: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            param: Some(param.into()),
        }
    }

    fn unsupported(param: impl Into<String>) -> Self {
        let param = param.into();
        Self::invalid(
            param.clone(),
            format!("unsupported OpenAI compatibility field: {param}"),
        )
    }
}
pub fn to_messages(value: Value) -> Result<(MessagesRequest, bool), RequestError> {
    let mut object = request_object(value)?;
    reject_unknown_fields(&object, CHAT_FIELDS)?;
    let format = object.remove("response_format");
    reject_chat_semantic_gaps(&object)?;

    let model = required_string(&object, "model")?;
    let messages_value = object
        .get("messages")
        .ok_or_else(|| RequestError::invalid("messages", "missing required field: messages"))?;
    let messages_array = messages_value
        .as_array()
        .ok_or_else(|| RequestError::invalid("messages", "messages must be an array"))?;
    let (system, messages) = convert_chat_messages(messages_array)?;

    let legacy_max_tokens = optional_u32(&object, "max_tokens")?;
    let max_tokens = optional_u32(&object, "max_completion_tokens")?.or(legacy_max_tokens);
    let stream = optional_bool(&object, "stream")?.unwrap_or(false);
    let include_usage = chat_include_usage(&object)?;
    let (mut tools, tool_choice) =
        convert_tools_and_choice(object.get("tools"), object.get("tool_choice"))?;
    if object.get("tool_choice").and_then(Value::as_str) == Some("none") {
        tools = None;
    }

    let mut extra = HashMap::new();
    copy_extra(
        &object,
        &mut extra,
        &[
            "reasoning_effort",
            "verbosity",
            "service_tier",
            "prompt_cache_key",
            "safety_identifier",
            "parallel_tool_calls",
        ],
    );

    if let Some(f) = format.filter(|f| !f.is_null() && f["type"] != "text") {
        if f["type"] != "json_schema" || !f["json_schema"]["schema"].is_object() {
            return Err(RequestError::unsupported("response_format"));
        }
        extra.insert(
            "output_config".into(),
            json!({"format":{"type":"json_schema","schema":f["json_schema"]["schema"]}}),
        );
    }
    let request = MessagesRequest {
        model: model.clone(),
        system,
        messages,
        max_tokens,
        temperature: optional_f32(&object, "temperature")?,
        top_p: optional_f32(&object, "top_p")?,
        top_k: None,
        stop_sequences: optional_stop(&object, "stop")?,
        stream,
        tools,
        tool_choice,
        thinking: None,
        metadata: object.get("metadata").filter(|v| !v.is_null()).cloned(),
        extra,
    };
    Ok((request, include_usage))
}

fn validate_response_tools(tools: &Value) -> Result<(), RequestError> {
    if tools.is_null() {
        return Ok(());
    }
    let tools = tools
        .as_array()
        .ok_or_else(|| RequestError::invalid("tools", "tools must be an array"))?;
    for t in tools {
        let def = t
            .as_object()
            .ok_or_else(|| RequestError::invalid("tools", "tool must be an object"))?;
        match required_string(def, "type")?.as_str() {
            "function" => {
                required_string(def, "name")?;
                optional_bool(def, "strict")?;
                if !t["parameters"].is_null()
                    && !crate::messages_to_responses::valid_function_schema(&t["parameters"])
                {
                    return Err(RequestError::invalid(
                        "tools.parameters",
                        "invalid function argument schema",
                    ));
                }
            }
            "namespace" => validate_response_tools(&t["tools"])?,
            _ => {}
        }
    }
    Ok(())
}

pub fn validate_native_responses_request(value: Value) -> Result<(Value, String), RequestError> {
    let mut object = request_object(value)?;
    let model = required_string(&object, "model")?;
    match object.get("input") {
        None => {
            return Err(RequestError::invalid(
                "input",
                "missing required field: input",
            ));
        }
        Some(Value::String(_)) => {}
        Some(Value::Array(items)) => {
            for (idx, item) in items.iter().enumerate() {
                if !item.is_object() {
                    return Err(RequestError::invalid(
                        format!("input[{idx}]"),
                        "expected an input item object",
                    ));
                }
                if item["type"] == "additional_tools" {
                    validate_response_tools(&item["tools"])?;
                }
            }
        }
        Some(_) => {
            return Err(RequestError::invalid(
                "input",
                "input must be a string or an array of Responses input items",
            ));
        }
    }
    if let Some(tools) = object.get("tools") {
        validate_response_tools(tools)?;
    }
    optional_bool(&object, "parallel_tool_calls")?;
    if object
        .get("reasoning")
        .is_some_and(|v| !v.is_null() && !v.is_object())
    {
        return Err(RequestError::invalid("reasoning", "expected an object"));
    }
    let stream = optional_bool(&object, "stream")?.unwrap_or(false);
    object.insert("stream".into(), Value::Bool(stream));
    for field in ["store", "background"] {
        if optional_bool(&object, field)? == Some(true) {
            return Err(RequestError::unsupported(field));
        }
    }
    object.insert("store".to_string(), Value::Bool(false));
    object.remove("background");
    reject_non_null(&object, "previous_response_id")?;
    reject_non_null(&object, "conversation")?;
    object.remove("previous_response_id");
    object.remove("conversation");
    Ok((Value::Object(object), model))
}

fn request_object(value: Value) -> Result<Map<String, Value>, RequestError> {
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(RequestError::invalid(
            "body",
            "request body must be a JSON object",
        )),
    }
}

fn reject_unknown_fields(
    object: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), RequestError> {
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(RequestError::unsupported(key));
    }
    Ok(())
}

fn reject_chat_semantic_gaps(object: &Map<String, Value>) -> Result<(), RequestError> {
    reject_true(object, "store")?;
    if let Some(n) = optional_u32(object, "n")?
        && n != 1
    {
        return Err(RequestError::invalid("n", "only n=1 is supported"));
    }
    reject_true(object, "logprobs")?;
    reject_positive_u32(object, "top_logprobs")?;
    reject_nonzero_number(object, "frequency_penalty")?;
    reject_nonzero_number(object, "presence_penalty")?;
    reject_non_null(object, "seed")?;
    reject_non_null(object, "audio")?;
    reject_non_null(object, "prediction")?;
    reject_non_null(object, "web_search_options")?;
    reject_non_null(object, "functions")?;
    reject_non_null(object, "function_call")?;

    if let Some(modalities) = object.get("modalities").filter(|v| !v.is_null()) {
        let text_only = modalities
            .as_array()
            .is_some_and(|values| values.iter().all(|value| value.as_str() == Some("text")));
        if !text_only {
            return Err(RequestError::invalid(
                "modalities",
                "only text output modality is supported",
            ));
        }
    }
    validate_parallel_tool_calls(object)?;
    Ok(())
}

fn validate_parallel_tool_calls(object: &Map<String, Value>) -> Result<(), RequestError> {
    optional_bool(object, "parallel_tool_calls")?;
    Ok(())
}

fn reject_true(object: &Map<String, Value>, key: &str) -> Result<(), RequestError> {
    if object.get(key).and_then(Value::as_bool) == Some(true) {
        return Err(RequestError::unsupported(key));
    }
    Ok(())
}

fn reject_non_null(object: &Map<String, Value>, key: &str) -> Result<(), RequestError> {
    if object.get(key).is_some_and(|value| !value.is_null()) {
        return Err(RequestError::unsupported(key));
    }
    Ok(())
}

fn reject_positive_u32(object: &Map<String, Value>, key: &str) -> Result<(), RequestError> {
    if optional_u32(object, key)?.unwrap_or(0) > 0 {
        return Err(RequestError::unsupported(key));
    }
    Ok(())
}

fn reject_nonzero_number(object: &Map<String, Value>, key: &str) -> Result<(), RequestError> {
    if let Some(value) = object.get(key).filter(|value| !value.is_null()) {
        let number = value
            .as_f64()
            .ok_or_else(|| RequestError::invalid(key, format!("{key} must be a number")))?;
        if number != 0.0 {
            return Err(RequestError::unsupported(key));
        }
    }
    Ok(())
}

fn required_string(object: &Map<String, Value>, key: &str) -> Result<String, RequestError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| RequestError::invalid(key, format!("{key} must be a non-empty string")))
}

fn optional_string(object: &Map<String, Value>, key: &str) -> Result<Option<String>, RequestError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(RequestError::invalid(
            key,
            format!("{key} must be a string"),
        )),
    }
}

fn optional_bool(object: &Map<String, Value>, key: &str) -> Result<Option<bool>, RequestError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(RequestError::invalid(
            key,
            format!("{key} must be a boolean"),
        )),
    }
}

fn optional_u32(object: &Map<String, Value>, key: &str) -> Result<Option<u32>, RequestError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| {
                RequestError::invalid(key, format!("{key} must be a non-negative 32-bit integer"))
            }),
    }
}

fn optional_f32(object: &Map<String, Value>, key: &str) -> Result<Option<f32>, RequestError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(|value| Some(value as f32))
            .ok_or_else(|| RequestError::invalid(key, format!("{key} must be a finite number"))),
    }
}

fn optional_stop(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, RequestError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(stop)) => Ok(Some(vec![stop.clone()])),
        Some(Value::Array(stops)) => stops
            .iter()
            .map(|stop| {
                stop.as_str()
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| RequestError::invalid(key, "stop must contain only strings"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(RequestError::invalid(
            key,
            "stop must be a string or an array of strings",
        )),
    }
}

fn chat_include_usage(object: &Map<String, Value>) -> Result<bool, RequestError> {
    match object.get("stream_options") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Object(options)) => {
            reject_unknown_fields(options, &["include_usage", "include_obfuscation"])?;
            match options.get("include_usage") {
                None | Some(Value::Null) => Ok(false),
                Some(Value::Bool(value)) => Ok(*value),
                Some(_) => Err(RequestError::invalid(
                    "stream_options.include_usage",
                    "stream_options.include_usage must be a boolean",
                )),
            }
        }
        Some(_) => Err(RequestError::invalid(
            "stream_options",
            "stream_options must be an object",
        )),
    }
}

fn copy_extra(object: &Map<String, Value>, extra: &mut HashMap<String, Value>, keys: &[&str]) {
    for key in keys {
        if let Some(value) = object.get(*key).filter(|value| !value.is_null()) {
            extra.insert((*key).to_string(), value.clone());
        }
    }
}

fn convert_chat_messages(
    messages: &[Value],
) -> Result<(Option<SystemPrompt>, Vec<Message>), RequestError> {
    let mut system_parts = Vec::new();
    let mut converted = Vec::new();

    for (index, message) in messages.iter().enumerate() {
        let path = format!("messages[{index}]");
        let object = message
            .as_object()
            .ok_or_else(|| RequestError::invalid(&path, format!("{path} must be an object")))?;
        let role = object.get("role").and_then(Value::as_str).ok_or_else(|| {
            RequestError::invalid(format!("{path}.role"), "message role must be a string")
        })?;

        if object.get("refusal").is_some_and(|v| !v.is_null()) {
            return Err(RequestError::unsupported(format!("{path}.refusal")));
        }
        match role {
            "system" | "developer" => {
                let text = text_only_content(
                    object.get("content").unwrap_or(&Value::Null),
                    &format!("{path}.content"),
                )?;
                if !text.is_empty() {
                    if converted.is_empty() {
                        system_parts.push(text);
                    } else {
                        converted.push(Message {
                            role: if role == "developer" {
                                Role::Developer
                            } else {
                                Role::System
                            },
                            content: MessageContent::Text(text),
                        });
                    }
                }
            }
            "user" => converted.push(Message {
                role: Role::User,
                content: MessageContent::Blocks(chat_content_blocks(
                    object.get("content").unwrap_or(&Value::Null),
                    &format!("{path}.content"),
                    false,
                )?),
            }),
            "assistant" => {
                let mut blocks = Vec::new();
                if let Some(reasoning) = object.get("reasoning_content").and_then(Value::as_str)
                    && !reasoning.is_empty()
                {
                    blocks.push(Content::Thinking {
                        thinking: reasoning.to_string(),
                        signature: None,
                    });
                }
                blocks.extend(chat_content_blocks(
                    object.get("content").unwrap_or(&Value::Null),
                    &format!("{path}.content"),
                    true,
                )?);
                if let Some(tool_calls) = object.get("tool_calls").filter(|value| !value.is_null())
                {
                    blocks.extend(chat_tool_calls(tool_calls, &format!("{path}.tool_calls"))?);
                }
                converted.push(Message {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(blocks),
                });
            }
            "tool" => {
                let tool_call_id = object
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        RequestError::invalid(
                            format!("{path}.tool_call_id"),
                            "tool messages require tool_call_id",
                        )
                    })?;
                let content = tool_result_content(
                    object.get("content").unwrap_or(&Value::Null),
                    &format!("{path}.content"),
                )?;
                converted.push(Message {
                    role: Role::User,
                    content: MessageContent::Blocks(vec![Content::ToolResult {
                        tool_use_id: tool_call_id.to_string(),
                        content,
                        is_error: None,
                    }]),
                });
            }
            _ => {
                return Err(RequestError::invalid(
                    format!("{path}.role"),
                    format!("unsupported message role: {role}"),
                ));
            }
        }
    }

    let system = (!system_parts.is_empty()).then(|| SystemPrompt::Text(system_parts.join("\n\n")));
    Ok((system, converted))
}

fn chat_content_blocks(
    value: &Value,
    path: &str,
    assistant: bool,
) -> Result<Vec<Content>, RequestError> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => Ok(vec![Content::Text { text: text.clone() }]),
        Value::Array(parts) => parts
            .iter()
            .enumerate()
            .map(|(index, part)| {
                let part_path = format!("{path}[{index}]");
                let object = part.as_object().ok_or_else(|| {
                    RequestError::invalid(&part_path, "content part must be an object")
                })?;
                match object.get("type").and_then(Value::as_str) {
                    Some("text") | Some("input_text") | Some("output_text") => Ok(Content::Text {
                        text: object
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    }),
                    Some("refusal") if assistant => Ok(Content::Text {
                        text: object
                            .get("refusal")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    }),
                    Some("image_url") if !assistant => {
                        if object
                            .get("image_url")
                            .and_then(|v| v.get("detail"))
                            .is_some_and(|v| !v.is_null() && v != "auto")
                        {
                            return Err(RequestError::unsupported(format!(
                                "{part_path}.image_url.detail"
                            )));
                        }
                        let url = image_url_value(object.get("image_url"), &part_path)?;
                        Ok(image_content(url))
                    }
                    Some(kind) => Err(RequestError::invalid(
                        format!("{part_path}.type"),
                        format!("unsupported content part type: {kind}"),
                    )),
                    None => Err(RequestError::invalid(
                        format!("{part_path}.type"),
                        "content part type is required",
                    )),
                }
            })
            .collect(),
        _ => Err(RequestError::invalid(
            path,
            "content must be a string, array, or null",
        )),
    }
}

fn chat_tool_calls(value: &Value, path: &str) -> Result<Vec<Content>, RequestError> {
    let calls = value
        .as_array()
        .ok_or_else(|| RequestError::invalid(path, "tool_calls must be an array"))?;
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| {
            let call_path = format!("{path}[{index}]");
            let object = call
                .as_object()
                .ok_or_else(|| RequestError::invalid(&call_path, "tool call must be an object"))?;
            if object.get("type").and_then(Value::as_str) != Some("function") {
                return Err(RequestError::invalid(
                    format!("{call_path}.type"),
                    "only function tool calls are supported",
                ));
            }
            let id = object
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    RequestError::invalid(format!("{call_path}.id"), "tool call id is required")
                })?;
            let function = object
                .get("function")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    RequestError::invalid(
                        format!("{call_path}.function"),
                        "tool call function must be an object",
                    )
                })?;
            let name = required_string(function, "name")?;
            let arguments = function
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let input = serde_json::from_str(arguments).map_err(|error| {
                RequestError::invalid(
                    format!("{call_path}.function.arguments"),
                    format!("tool call arguments must be valid JSON: {error}"),
                )
            })?;
            Ok(Content::ToolUse {
                id: id.to_string(),
                name,
                input,
            })
        })
        .collect()
}

fn text_only_content(value: &Value, path: &str) -> Result<String, RequestError> {
    match value {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text.clone()),
        Value::Array(parts) => {
            let mut text = String::new();
            for (index, part) in parts.iter().enumerate() {
                let part_path = format!("{path}[{index}]");
                let object = part.as_object().ok_or_else(|| {
                    RequestError::invalid(&part_path, "content part must be an object")
                })?;
                match object.get("type").and_then(Value::as_str) {
                    Some("text") | Some("input_text") | Some("output_text") => {
                        text.push_str(
                            object
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                        );
                    }
                    Some(kind) => {
                        return Err(RequestError::invalid(
                            format!("{part_path}.type"),
                            format!("system content does not support {kind}"),
                        ));
                    }
                    None => {
                        return Err(RequestError::invalid(
                            format!("{part_path}.type"),
                            "content part type is required",
                        ));
                    }
                }
            }
            Ok(text)
        }
        _ => Err(RequestError::invalid(
            path,
            "content must be a string, array, or null",
        )),
    }
}

fn tool_result_content(value: &Value, path: &str) -> Result<Option<Value>, RequestError> {
    match value {
        Value::Null => Ok(None),
        Value::String(_) => Ok(Some(value.clone())),
        Value::Array(parts) => {
            let mut normalized = Vec::new();
            for (index, part) in parts.iter().enumerate() {
                let object = part.as_object().ok_or_else(|| {
                    RequestError::invalid(
                        format!("{path}[{index}]"),
                        "tool result content part must be an object",
                    )
                })?;
                match object.get("type").and_then(Value::as_str) {
                    Some("text") => normalized.push(json!({
                        "type": "text",
                        "text": object.get("text").and_then(Value::as_str).unwrap_or_default(),
                    })),
                    Some(kind) => {
                        return Err(RequestError::invalid(
                            format!("{path}[{index}].type"),
                            format!("unsupported tool result content type: {kind}"),
                        ));
                    }
                    None => {
                        return Err(RequestError::invalid(
                            format!("{path}[{index}].type"),
                            "tool result content part type is required",
                        ));
                    }
                }
            }
            Ok(Some(Value::Array(normalized)))
        }
        _ => Err(RequestError::invalid(
            path,
            "tool result content must be a string, array, or null",
        )),
    }
}

fn image_url_value(value: Option<&Value>, path: &str) -> Result<String, RequestError> {
    match value {
        Some(Value::String(url)) if !url.is_empty() => Ok(url.clone()),
        Some(Value::Object(image)) => image
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                RequestError::invalid(format!("{path}.image_url"), "image URL is required")
            }),
        _ => Err(RequestError::invalid(
            format!("{path}.image_url"),
            "image_url must be a non-empty string or object with url",
        )),
    }
}

fn image_content(url: String) -> Content {
    if let Some(data_url) = url.strip_prefix("data:")
        && let Some((media_and_encoding, data)) = data_url.split_once(',')
        && let Some(media_type) = media_and_encoding.strip_suffix(";base64")
    {
        return Content::Unknown(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": data,
            }
        }));
    }
    Content::Unknown(json!({
        "type": "image",
        "source": {
            "type": "url",
            "url": url,
        }
    }))
}

fn convert_tools_and_choice(
    tools: Option<&Value>,
    choice: Option<&Value>,
) -> Result<(Option<Vec<Tool>>, Option<Value>), RequestError> {
    let tools = convert_tools(tools)?;
    let choice = convert_tool_choice(choice)?;
    Ok((tools, choice))
}

fn convert_tools(value: Option<&Value>) -> Result<Option<Vec<Tool>>, RequestError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let values = value
        .as_array()
        .ok_or_else(|| RequestError::invalid("tools", "tools must be an array"))?;
    let tools = values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let path = format!("tools[{index}]");
            let object = value
                .as_object()
                .ok_or_else(|| RequestError::invalid(&path, "tool must be an object"))?;
            if object.get("type").and_then(Value::as_str) != Some("function") {
                return Err(RequestError::invalid(
                    format!("{path}.type"),
                    "only function tools are supported",
                ));
            }
            let function = object
                .get("function")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    RequestError::invalid(
                        format!("{path}.function"),
                        "function tool definition is required",
                    )
                })?;
            Ok(Tool {
                name: required_string(function, "name")?,
                description: optional_string(function, "description")?,
                input_schema: function
                    .get("parameters")
                    .or_else(|| function.get("input_schema"))
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                extra: function
                    .get("strict")
                    .map(|v| Map::from_iter([("strict".to_string(), v.clone())]))
                    .unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((!tools.is_empty()).then_some(tools))
}

fn convert_tool_choice(value: Option<&Value>) -> Result<Option<Value>, RequestError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    if let Some(choice) = value.as_str() {
        return match choice {
            "none" => Ok(None),
            "auto" => Ok(Some(json!({"type": "auto"}))),
            "required" | "any" => Ok(Some(json!({"type": "any"}))),
            _ => Err(RequestError::invalid(
                "tool_choice",
                format!("unsupported tool_choice: {choice}"),
            )),
        };
    }

    let object = value.as_object().ok_or_else(|| {
        RequestError::invalid("tool_choice", "tool_choice must be a string or object")
    })?;
    if object.get("type").and_then(Value::as_str) != Some("function") {
        return Err(RequestError::invalid(
            "tool_choice.type",
            "only named function tool_choice objects are supported",
        ));
    }
    let function = object
        .get("function")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RequestError::invalid(
                "tool_choice.function",
                "tool_choice.function must be an object",
            )
        })?;
    Ok(Some(json!({
        "type": "tool",
        "name": required_string(function, "name")?,
    })))
}

/// Validate the public envelope before selecting an endpoint. Provider extensions
/// are preserved on native routes. Cross-protocol mappings validate their own set.
pub fn inspect(input: &Value) -> Result<(&str, bool), RequestError> {
    let object = input
        .as_object()
        .ok_or_else(|| RequestError::invalid("body", "expected an object"))?;
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RequestError::invalid("model", "model is required"))?;
    if !object.get("messages").is_some_and(Value::is_array) {
        return Err(RequestError::invalid(
            "messages",
            "messages must be an array",
        ));
    }
    optional_bool(object, "stream")?;
    validate_parallel_tool_calls(object)?;
    if optional_u32(object, "n")? == Some(0) {
        return Err(RequestError::invalid("n", "n must be positive"));
    }
    optional_u32(object, "max_tokens")?;
    optional_u32(object, "max_completion_tokens")?;
    Ok((model, chat_include_usage(object)?))
}

fn input_content(value: &Value, assistant: bool) -> Result<Value, RequestError> {
    if value.is_string() {
        return Ok(value.clone());
    }
    let parts = value.as_array().ok_or_else(|| {
        RequestError::invalid("messages.content", "expected text or a content array")
    })?;
    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        out.push(match p["type"].as_str(){
            Some("text")=>json!({"type":if assistant{"output_text"}else{"input_text"},"text":p["text"].as_str().ok_or_else(||RequestError::invalid("messages.content.text","expected text"))?}),
            Some("image_url") if !assistant=>{
                let image=&p["image_url"];
                let mut item=json!({"type":"input_image","image_url":image_url_value(Some(image),"messages.content.image_url")?});
                if let Some(detail)=image.get("detail"){item["detail"]=detail.clone()}
                item
            }
            Some("file") if !assistant && p["file"].is_object()=>{let mut item=p["file"].clone(); item["type"]=json!("input_file");item}
            Some("refusal") if assistant=>p.clone(),
            _=>return Err(RequestError::unsupported("messages.content.type")),
        });
    }
    Ok(Value::Array(out))
}

fn flatten_tool(tool: &Value, choice: bool) -> Result<Value, RequestError> {
    let kind = tool["type"]
        .as_str()
        .filter(|k| matches!(*k, "function" | "custom"))
        .ok_or_else(|| RequestError::unsupported("tools.type"))?;
    let mut def = tool[kind]
        .as_object()
        .cloned()
        .ok_or_else(|| RequestError::invalid("tools", "missing tool definition"))?;
    required_string(&def, "name")?;
    def.insert("type".into(), json!(kind));
    if kind == "function" && !choice {
        optional_bool(&def, "strict")?;
        if def.get("strict").is_none_or(Value::is_null) {
            def.insert("strict".into(), json!(false));
        }
    }
    Ok(Value::Object(def))
}

/// Chat -> Responses directly. Message order, call IDs and argument strings never
/// pass through a tool-specific model or a JSON parse/stringify round trip.
pub fn to_responses(value: Value) -> Result<Value, RequestError> {
    inspect(&value)?;
    let mut obj = request_object(value)?;
    reject_unknown_fields(&obj, CHAT_FIELDS)?;
    let fmt = obj.remove("response_format");
    reject_chat_semantic_gaps(&obj)?;
    let mut input = Vec::new();
    let mut custom = std::collections::HashSet::new();
    let messages = obj
        .remove("messages")
        .ok_or_else(|| RequestError::invalid("messages", "missing messages"))?;
    for message in messages
        .as_array()
        .ok_or_else(|| RequestError::invalid("messages", "expected array"))?
    {
        let role = message["role"].as_str().unwrap_or("");
        let fields = message
            .as_object()
            .ok_or_else(|| RequestError::invalid("messages", "expected message object"))?;
        if let Some(key) = fields.keys().find(|k| {
            !matches!(
                k.as_str(),
                "role" | "content" | "tool_call_id" | "tool_calls" | "name"
            ) && !message[*k].is_null()
        }) {
            return Err(RequestError::unsupported(format!("messages.{key}")));
        }
        if role == "tool" {
            let call_id = message["tool_call_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    RequestError::invalid("messages.tool_call_id", "tool_call_id is required")
                })?;
            input.push(json!({"type":if custom.contains(call_id){"custom_tool_call_output"}else{"function_call_output"},"call_id":call_id,"output":input_content(&message["content"],false)?}));
            continue;
        }
        if !matches!(role, "user" | "assistant" | "developer" | "system") {
            return Err(RequestError::unsupported("messages.role"));
        }
        if message.get("name").is_some_and(|v| !v.is_null()) {
            return Err(RequestError::unsupported("messages.name"));
        }
        if !message["content"].is_null() {
            input.push(json!({"role":role,"content":input_content(&message["content"],role=="assistant")?}));
        } else if role != "assistant" || !message["tool_calls"].is_array() {
            return Err(RequestError::invalid(
                "messages.content",
                "content is required",
            ));
        }
        if let Some(calls) = message.get("tool_calls").filter(|v| !v.is_null()) {
            if role != "assistant" {
                return Err(RequestError::unsupported("messages.tool_calls"));
            }
            for call in calls.as_array().ok_or_else(|| {
                RequestError::invalid("messages.tool_calls", "expected tool_calls array")
            })? {
                let id = call["id"]
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| {
                        RequestError::invalid("messages.tool_calls.id", "call ID is required")
                    })?;
                let kind = call["type"].as_str().unwrap_or("");
                let (item_type, key) = match kind {
                    "function" => ("function_call", "arguments"),
                    "custom" => {
                        custom.insert(id.to_owned());
                        ("custom_tool_call", "input")
                    }
                    _ => return Err(RequestError::unsupported("messages.tool_calls.type")),
                };
                let name = call[kind]["name"].as_str().ok_or_else(|| {
                    RequestError::invalid("messages.tool_calls.name", "tool name is required")
                })?;
                let data = call[kind][key].as_str().ok_or_else(|| {
                    RequestError::invalid("messages.tool_calls", "tool input must be a string")
                })?;
                input.push(json!({"type":item_type,"call_id":id,"name":name,(key):data}));
            }
        }
    }
    let mut body = json!({"model":obj["model"],"input":input,"stream":obj.get("stream").and_then(Value::as_bool).unwrap_or(false),"store":false});
    for k in [
        "temperature",
        "top_p",
        "parallel_tool_calls",
        "metadata",
        "prompt_cache_key",
        "service_tier",
        "safety_identifier",
        "user",
    ] {
        if let Some(v) = obj.remove(k).filter(|v| !v.is_null()) {
            body[k] = v
        }
    }
    if let Some(limit) = obj
        .remove("max_completion_tokens")
        .filter(|v| !v.is_null())
        .or_else(|| obj.remove("max_tokens"))
        .filter(|v| !v.is_null())
    {
        body["max_output_tokens"] = limit
    }
    if let Some(e) = obj.remove("reasoning_effort").filter(|v| !v.is_null()) {
        body["reasoning"] = json!({"effort":e});
    }
    if let Some(v) = obj.remove("verbosity").filter(|v| !v.is_null()) {
        body["text"]["verbosity"] = v
    }
    if let Some(f) = fmt.filter(|v| !v.is_null()) {
        body["text"]["format"] = match f["type"].as_str() {
            Some("text" | "json_object") => f,
            Some("json_schema") => {
                let mut schema = f["json_schema"].clone();
                if !schema["schema"].is_object() || !schema["name"].is_string() {
                    return Err(RequestError::invalid(
                        "response_format.json_schema",
                        "name and schema required",
                    ));
                }
                schema["type"] = json!("json_schema");
                schema
            }
            _ => return Err(RequestError::unsupported("response_format")),
        };
    }
    if let Some(tools) = obj.get("tools").filter(|v| !v.is_null()) {
        body["tools"] = Value::Array(
            tools
                .as_array()
                .ok_or_else(|| RequestError::invalid("tools", "tools must be an array"))?
                .iter()
                .map(|tool| flatten_tool(tool, false))
                .collect::<Result<_, _>>()?,
        );
    }
    if let Some(v) = obj.remove("tool_choice").filter(|v| !v.is_null()) {
        body["tool_choice"] = match v.as_str() {
            Some("auto" | "none" | "required") => v,
            None => flatten_tool(&v, true)?,
            _ => return Err(RequestError::unsupported("tool_choice")),
        }
    }
    reject_non_null(&obj, "stop")?;
    validate_response_tools(&body["tools"])?;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat_request_with_token_limits(
        max_tokens: Option<u32>,
        max_completion_tokens: Option<u32>,
    ) -> Value {
        let mut request = json!({
            "model": "gpt-test",
            "messages": [{"role": "user", "content": "hello"}]
        });
        let object = request.as_object_mut().unwrap();
        if let Some(value) = max_tokens {
            object.insert("max_tokens".to_string(), json!(value));
        }
        if let Some(value) = max_completion_tokens {
            object.insert("max_completion_tokens".to_string(), json!(value));
        }
        request
    }

    #[test]
    fn reconciles_chat_completion_token_limit_aliases() {
        for (legacy, current, expected) in [
            (Some(4096), None, 4096),
            (None, Some(1200), 1200),
            (Some(16384), Some(16384), 16384),
            (Some(4096), Some(1200), 1200),
            (Some(4096), Some(8192), 8192),
        ] {
            let (request, _) =
                to_messages(chat_request_with_token_limits(legacy, current)).unwrap();
            assert_eq!(request.max_tokens, Some(expected));
        }

        for key in ["max_tokens", "max_completion_tokens"] {
            let mut input = chat_request_with_token_limits(Some(4096), Some(1200));
            input[key] = json!(-1);
            let error = to_messages(input).unwrap_err();
            assert_eq!(error.param.as_deref(), Some(key));
        }
    }

    #[test]
    fn converts_chat_messages_tools_and_usage_option() {
        let (request, protocol) = to_messages(json!({
            "model": "gpt-test",
            "messages": [
                {"role": "developer", "content": "Be concise"},
                {"role": "user", "content": "weather?"},
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "weather", "arguments": "{\"city\":\"Paris\"}"}
                    }]
                },
                {"role": "tool", "tool_call_id": "call_1", "content": "sunny"}
            ],
            "stream": true,
            "stream_options": {"include_usage": true},
            "tools": [{
                "type": "function",
                "function": {
                    "name": "weather",
                    "parameters": {"type": "object"}
                }
            }]
        }))
        .unwrap();

        assert_eq!(request.messages.len(), 3);
        assert!(matches!(request.system, Some(SystemPrompt::Text(_))));
        assert!(request.tools.is_some());
        assert!(protocol);
    }

    #[test]
    fn chat_instructions_retain_their_turn_until_a_messages_only_boundary() {
        let (mut request, _) = to_messages(json!({"model":"m","messages":[
            {"role":"system","content":"base"},{"role":"user","content":"first"},
            {"role":"developer","content":"later"},{"role":"user","content":"second"},
            {"role":"system","content":"last"}
        ]}))
        .unwrap();
        assert_eq!(serde_json::to_value(&request.system).unwrap(), "base");
        assert_eq!(request.messages[1].role, Role::Developer);
        assert_eq!(request.messages[3].role, Role::System);
        request.lift_instructions_for_messages_api();
        assert_eq!(request.messages.len(), 2);
        assert_eq!(
            serde_json::to_value(&request.system).unwrap(),
            "base\n\nlater\n\nlast"
        );
    }

    #[test]
    fn rejects_malformed_items_and_known_function_fields() {
        for args in [
            json!({"model":"m","input":[null]}),
            json!({"model":"m","input":"test","tools":[{"type":"function","name":"lookup","parameters":"bad"}]}),
            json!({"model":"m","input":[{"type":"additional_tools","tools":[{"type":"function","name":"lookup","parameters":{"type":"integer"}}]}]}),
        ] {
            assert!(validate_native_responses_request(args).is_err())
        }
    }
    #[test]
    fn native_responses_preserves_codex_items_and_unknown_fields() {
        let request = json!({
            "model": "gpt-test",
            "stream": true,
            "future_option": {"enabled": true},
            "input": [
                {
                    "id": "at_stable",
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": [{"type": "function", "name": "weather"}]
                },
                {
                    "type": "configuration_update",
                    "reasoning": {"effort": "high"}
                },
                {
                    "type": "function_call_output",
                    "name": "notifications",
                    "namespace": "slack",
                    "output": "Alice mentioned you"
                },
                {"type": "compaction_trigger"}
            ]
        });
        let (validated, model) = validate_native_responses_request(request.clone()).unwrap();

        assert_eq!(model, "gpt-test");
        assert_eq!(validated["input"], request["input"]);
        assert_eq!(validated["future_option"], request["future_option"]);
        assert_eq!(validated["store"], false);
        assert!(validated.get("background").is_none());
    }

    #[test]
    fn native_responses_defaults_to_buffered_output() {
        for stream in [None, Some(json!(false)), Some(Value::Null)] {
            let mut request = json!({"model": "gpt-test", "input": "hello"});
            if let Some(stream) = stream {
                request["stream"] = stream;
            }
            let (body, _) = validate_native_responses_request(request).unwrap();
            assert_eq!(body["stream"], false);
        }
    }

    #[test]
    fn native_responses_accepts_only_standard_input_shapes() {
        for input in [json!(null), json!({"role": "user"}), json!(42)] {
            let error = validate_native_responses_request(json!({
                "model": "gpt-test",
                "input": input,
                "stream": true
            }))
            .unwrap_err();
            assert_eq!(error.param.as_deref(), Some("input"));
            assert!(error.message.contains("string or an array"));
        }

        for input in [
            json!("hello"),
            json!([{"role": "user", "content": "hello"}]),
        ] {
            validate_native_responses_request(json!({
                "model": "gpt-test",
                "input": input,
                "stream": true
            }))
            .unwrap();
        }
    }

    #[test]
    fn rejects_stateful_responses_fields() {
        let error = validate_native_responses_request(json!({
            "model": "gpt-test",
            "input": "hello",
            "stream": true,
            "previous_response_id": "resp_old"
        }))
        .unwrap_err();
        assert_eq!(error.param.as_deref(), Some("previous_response_id"));
    }

    #[test]
    fn accepts_parallel_tool_calls_false_for_openai_compatibility_requests() {
        let (chat_request, _) = to_messages(json!({
            "model": "gpt-test",
            "messages": [{"role": "user", "content": "hello"}],
            "parallel_tool_calls": false
        }))
        .unwrap();
        assert_eq!(
            chat_request.extra.get("parallel_tool_calls"),
            Some(&json!(false))
        );

        let (responses_request, _) = validate_native_responses_request(json!({
            "model": "gpt-test",
            "input": "hello",
            "stream": true,
            "parallel_tool_calls": false
        }))
        .unwrap();
        assert_eq!(
            responses_request.get("parallel_tool_calls"),
            Some(&json!(false))
        );
    }

    #[test]
    fn rejects_non_boolean_parallel_tool_calls() {
        let error = to_messages(json!({
            "model": "gpt-test",
            "messages": [{"role": "user", "content": "hello"}],
            "parallel_tool_calls": "false"
        }))
        .unwrap_err();

        assert_eq!(error.param.as_deref(), Some("parallel_tool_calls"));
        assert_eq!(error.message, "parallel_tool_calls must be a boolean");
    }

    #[test]
    fn normalizes_data_url_images() {
        let (request, _) = to_messages(json!({
            "model": "gpt-test",
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "image_url",
                    "image_url": {"url": "data:image/png;base64,AAAA"}
                }]
            }]
        }))
        .unwrap();
        let MessageContent::Blocks(blocks) = &request.messages[0].content else {
            panic!("expected blocks");
        };
        let Content::Unknown(image) = &blocks[0] else {
            panic!("expected image");
        };
        assert_eq!(image["source"]["media_type"], "image/png");
    }
}
