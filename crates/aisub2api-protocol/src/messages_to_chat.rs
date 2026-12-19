use crate::{messages::*, tool_choice::normalize_for_chat_completions};
use serde_json::{Value, json};
/// Convert an Anthropic MessagesRequest to an OpenAI ChatCompletion request body.
pub fn convert(req: &MessagesRequest, sampling: bool) -> Value {
    let mut messages: Vec<Value> = Vec::new();

    if let Some(ref system) = req.system {
        let text = match system {
            SystemPrompt::Text(s) => s.clone(),
            SystemPrompt::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    Content::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        };
        messages.push(json!({"role": "system", "content": text}));
    }

    for msg in &req.messages {
        let role = &msg.role;

        match &msg.content {
            MessageContent::Text(text) => {
                messages.push(json!({"role": role, "content": text}));
            }
            MessageContent::Blocks(blocks) => {
                let mut parts: Vec<Value> = Vec::new();
                let mut reasoning_parts: Vec<String> = Vec::new();
                let mut tool_calls: Vec<Value> = Vec::new();
                for block in blocks {
                    match block {
                        Content::Text { text } => {
                            parts.push(json!({"type": "text", "text": text}));
                        }
                        Content::Thinking { thinking, .. } => {
                            reasoning_parts.push(thinking.clone());
                        }
                        Content::ToolUse { id, name, input }
                        | Content::ServerToolUse { id, name, input } => {
                            tool_calls.push(json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": serde_json::to_string(input).unwrap_or_default()
                                }
                            }));
                        }
                        Content::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                        } => {
                            let text = match content {
                                Some(Value::String(s)) => s.clone(),
                                Some(Value::Array(a)) if a.iter().all(|v| v["type"] == "text") => a
                                    .iter()
                                    .filter_map(|v| v["text"].as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                                Some(v) => v.to_string(),
                                None => String::new(),
                            };
                            let content_str = if *is_error == Some(true) {
                                format!("ERROR: {text}")
                            } else {
                                text
                            };
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_use_id,
                                "content": content_str
                            }));
                        }
                        Content::Unknown(value) => {
                            if let Some(part) = chat_content_part_from_unknown(value) {
                                parts.push(part);
                            }
                        }
                        Content::WebSearchToolResult { .. } => {}
                    }
                }

                if !reasoning_parts.is_empty() || !parts.is_empty() || !tool_calls.is_empty() {
                    let mut msg = json!({"role": role});
                    if !reasoning_parts.is_empty() {
                        msg["reasoning_content"] = json!(reasoning_parts.join("\n"));
                    }
                    if !parts.is_empty() {
                        msg["content"] = json!(parts);
                    }
                    if !tool_calls.is_empty() {
                        msg["tool_calls"] = json!(tool_calls);
                    }
                    messages.push(msg);
                }
            }
        }
    }

    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": req.stream,
    });

    if let Some(max_tokens) = req.max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if sampling {
        if let Some(temperature) = req.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(top_p) = req.top_p {
            body["top_p"] = json!(top_p);
        }
    }
    if let Some(stop) = &req.stop_sequences {
        body["stop"] = json!(stop);
    }

    if let Some(tools) = &req.tools {
        let openai_tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                let mut function = json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema
                    }
                });
                if let Some(strict) = t.extra.get("strict") {
                    function["function"]["strict"] = strict.clone();
                }
                function
            })
            .collect();
        body["tools"] = json!(openai_tools);
    }

    if let Some(tc) = &req.tool_choice {
        body["tool_choice"] = normalize_for_chat_completions(tc);
    }
    if let Some(parallel_tool_calls) = req
        .extra
        .get("parallel_tool_calls")
        .and_then(Value::as_bool)
    {
        body["parallel_tool_calls"] = json!(parallel_tool_calls);
    }

    if let Some(disabled) = req
        .tool_choice
        .as_ref()
        .and_then(|v| v["disable_parallel_tool_use"].as_bool())
    {
        body["parallel_tool_calls"] = json!(!disabled);
    }
    if let Some(e) = req.extra.get("reasoning_effort") {
        body["reasoning_effort"] = e.clone();
    }
    if let Some(thinking) = &req.thinking {
        let mut thinking_value = serde_json::Map::new();
        if let Some(ref t) = thinking.r#type {
            thinking_value.insert("type".to_string(), json!(t));
        }
        if let Some(bt) = thinking.budget_tokens {
            thinking_value.insert("budget_tokens".to_string(), json!(bt));
        }
        body["thinking"] = json!(thinking_value);
    }

    if let Some(fmt) = req
        .extra
        .get("output_config")
        .and_then(|c| c.get("format"))
        .or_else(|| req.extra.get("output_format"))
    {
        let mut schema = fmt.clone();
        if let Some(o) = schema.as_object_mut() {
            o.remove("type");
            o.entry("name").or_insert_with(|| json!("output"));
            o.entry("strict").or_insert_with(|| json!(true));
            body["response_format"] = json!({"type":"json_schema","json_schema":schema});
        }
    }
    body
}

pub(crate) fn chat_content_part_from_unknown(value: &Value) -> Option<Value> {
    let image_url = match value.get("type").and_then(Value::as_str) {
        Some("image") => image_source_url(value.get("source")?),
        Some("input_image") | Some("image_url") => image_url_string(value.get("image_url")?),
        _ => None,
    }?;
    let mut part = json!({"type":"image_url","image_url":{"url":image_url}});
    if let Some(detail) = value
        .get("detail")
        .or_else(|| value.pointer("/image_url/detail"))
    {
        part["image_url"]["detail"] = detail.clone();
    }
    Some(part)
}

fn image_url_string(value: &Value) -> Option<String> {
    match value {
        Value::String(url) => Some(url.clone()),
        Value::Object(image_url) => image_url
            .get("url")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        _ => None,
    }
}

fn image_source_url(source: &Value) -> Option<String> {
    match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let media_type = source.get("media_type").and_then(Value::as_str)?;
            let data = source.get("data").and_then(Value::as_str)?;
            (!media_type.is_empty() && !data.is_empty())
                .then(|| format!("data:{media_type};base64,{data}"))
        }
        Some("url") => source
            .get("url")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        _ => None,
    }
}
