use crate::{
    correlation::ResponsesCorrelation, messages::*, signature::is_gpt_signature,
    tool_choice::normalize_for_responses,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
#[derive(Debug)]
enum ResponsesMessagePart {
    Text(String),
    Input(Value),
}

pub fn convert(
    req: &MessagesRequest,
    reasoning: Option<Value>,
    sampling: bool,
) -> Result<Value, String> {
    crate::validate_translation(req, crate::Protocol::Responses)?;
    let correlation = ResponsesCorrelation::from_request(req);
    let mut input = Vec::new();
    for msg in &req.messages {
        if msg.role.is_instruction() {
            input.push(json!({"role":msg.role,"content":msg.content}));
            continue;
        }
        append_message_items(&mut input, msg, &correlation);
    }

    let mut body = json!({
        "model": req.model,
        "input": input,
        "stream": req.stream,
        "store": false,
    });

    let requested_parallel_tool_calls = req
        .extra
        .get("parallel_tool_calls")
        .and_then(Value::as_bool)
        .or_else(|| {
            req.tool_choice
                .as_ref()
                .and_then(|choice| choice.get("disable_parallel_tool_use"))
                .and_then(Value::as_bool)
                .map(|disabled| !disabled)
        });
    if req.tools.as_ref().is_some_and(|tools| !tools.is_empty())
        || requested_parallel_tool_calls.is_some()
    {
        body["parallel_tool_calls"] = json!(requested_parallel_tool_calls.unwrap_or(true));
    }

    let mut include = Vec::new();
    if should_include_encrypted_reasoning(req) {
        include.push("reasoning.encrypted_content");
    }

    if let Some(instructions) = system_to_text(&req.system) {
        body["instructions"] = json!(instructions);
    }
    if let Some(max_tokens) = req.max_tokens {
        body["max_output_tokens"] = json!(max_tokens);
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
    let mut native_tool_choices = HashMap::new();
    if let Some(tools) = &req.tools {
        let converted_tools = tools
            .iter()
            .enumerate()
            .map(|(index, tool)| {
                let converted = if tool
                    .extra
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.starts_with("web_search"))
                {
                    convert_web_search_tool(tool, index)?
                } else {
                    convert_function_tool(tool, index, &correlation)?
                };
                if converted["type"].as_str() == Some("web_search") {
                    native_tool_choices.insert(tool.name.clone(), "web_search");
                }
                Ok(converted)
            })
            .collect::<Result<Vec<_>, String>>()?;
        body["tools"] = json!(converted_tools);
    }
    if let Some(tool_choice) = &req.tool_choice {
        body["tool_choice"] =
            normalize_responses_tool_choice(tool_choice, &native_tool_choices, &correlation);
    }
    if !native_tool_choices.is_empty() {
        include.push("web_search_call.action.sources");
        include.push("web_search_call.results");
    }
    if !include.is_empty() {
        body["include"] = json!(include);
    }
    if let Some(format) = req
        .extra
        .get("output_config")
        .and_then(|c| c.get("format"))
        .or_else(|| req.extra.get("output_format"))
        .filter(|v| !v.is_null())
    {
        if format["type"] != "json_schema" || !format["schema"].is_object() {
            return Err(String::from("unsupported output_config.format"));
        }
        let mut format = format.clone();
        if format.get("name").is_none() {
            format["name"] = json!("output");
        }
        if format.get("strict").is_none() {
            format["strict"] = json!(true);
        }
        body["text"]["format"] = format;
    }
    if let Some(reasoning) = reasoning {
        body["reasoning"] = reasoning;
    }
    Ok(body)
}

fn system_to_text(system: &Option<SystemPrompt>) -> Option<String> {
    match system {
        Some(SystemPrompt::Text(text)) if !text.is_empty() => Some(text.clone()),
        Some(SystemPrompt::Blocks(blocks)) => {
            let text = blocks
                .iter()
                .filter_map(|block| match block {
                    Content::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn should_include_encrypted_reasoning(req: &MessagesRequest) -> bool {
    if req.extra.contains_key("reasoning") {
        return true;
    }
    if req
        .extra
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(|effort| effort != "none")
    {
        return true;
    }
    if req
        .thinking
        .as_ref()
        .is_some_and(|thinking| thinking.r#type.as_deref() != Some("disabled"))
    {
        return true;
    }
    req.messages.iter().any(|message| match &message.content {
        MessageContent::Text(_) => false,
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .any(|block| matches!(block, Content::Thinking { .. })),
    })
}

fn append_message_items(input: &mut Vec<Value>, msg: &Message, correlation: &ResponsesCorrelation) {
    match &msg.content {
        MessageContent::Text(text) => {
            append_text_message_item(input, &msg.role, text);
        }
        MessageContent::Blocks(blocks) => {
            append_block_message_items(input, &msg.role, blocks, correlation);
        }
    }
}

fn append_text_message_item(input: &mut Vec<Value>, role: &Role, text: &str) {
    input.push(message_item(role, text.to_owned()));
}

fn append_block_message_items(
    input: &mut Vec<Value>,
    role: &Role,
    blocks: &[Content],
    correlation: &ResponsesCorrelation,
) {
    let mut parts = Vec::new();
    let mut index = 0;
    while index < blocks.len() {
        if let Content::ServerToolUse {
            id,
            name,
            input: args,
        } = &blocks[index]
            && name == "web_search"
        {
            flush_message_parts(input, role, &mut parts);
            let results = blocks.get(index + 1).and_then(|next| match next {
                Content::WebSearchToolResult {
                    tool_use_id,
                    content,
                } if tool_use_id == id => Some(content),
                _ => None,
            });
            append_web_search_call(input, id, args, results);
            index += 1 + usize::from(results.is_some());
            continue;
        }
        let block = &blocks[index];
        append_block_item(input, role, &mut parts, block, correlation);
        index += 1;
    }
    flush_message_parts(input, role, &mut parts);
}

fn append_block_item(
    input: &mut Vec<Value>,
    role: &Role,
    parts: &mut Vec<ResponsesMessagePart>,
    block: &Content,
    correlation: &ResponsesCorrelation,
) {
    match block {
        Content::Text { text } => parts.push(ResponsesMessagePart::Text(text.clone())),
        Content::Thinking { signature, .. } => {
            if *role == Role::Assistant
                && let Some(signature) =
                    signature.as_deref().filter(|value| is_gpt_signature(value))
            {
                flush_message_parts(input, role, parts);
                input.push(json!({
                    "type": "reasoning",
                    "summary": [],
                    "content": null,
                    "encrypted_content": signature,
                }));
            }
        }
        Content::ToolUse {
            id,
            name,
            input: args,
        }
        | Content::ServerToolUse {
            id,
            name,
            input: args,
        } => {
            flush_message_parts(input, role, parts);
            append_function_call(input, id, name, args, correlation);
        }
        Content::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => {
            flush_message_parts(input, role, parts);
            append_function_call_output(input, tool_use_id, content, *is_error, correlation);
        }
        Content::WebSearchToolResult { .. } => {}
        Content::Unknown(value) => {
            parts.push(content_part_from_unknown(value));
        }
    }
}

fn append_web_search_call(
    input: &mut Vec<Value>,
    id: &str,
    arguments: &Value,
    results: Option<&Value>,
) {
    let mut item = json!({
        "type": "web_search_call",
        "id": id,
        "status": "completed",
        "action": {
            "type": "search",
            "query": arguments.get("query").and_then(Value::as_str).unwrap_or_default(),
        }
    });
    if let Some(results) = results {
        item["results"] = results.clone();
    }
    input.push(item);
}

fn append_function_call(
    input: &mut Vec<Value>,
    id: &str,
    name: &str,
    args: &Value,
    correlation: &ResponsesCorrelation,
) {
    input.push(json!({
        "type": "function_call",
        "call_id": correlation.upstream_call_id(id),
        "name": correlation.upstream_tool_name(name),
        "arguments": serde_json::to_string(args).unwrap_or_default(),
    }));
}

fn append_function_call_output(
    input: &mut Vec<Value>,
    tool_use_id: &str,
    content: &Option<Value>,
    is_error: Option<bool>,
    correlation: &ResponsesCorrelation,
) {
    let output = tool_result_output(content, is_error);
    input.push(json!({
        "type": "function_call_output",
        "call_id": correlation.upstream_call_id(tool_use_id),
        "output": output,
    }));
}

fn flush_message_parts(input: &mut Vec<Value>, role: &Role, parts: &mut Vec<ResponsesMessagePart>) {
    if parts.is_empty() {
        return;
    }

    let has_input = parts
        .iter()
        .any(|part| matches!(part, ResponsesMessagePart::Input(_)));

    if !has_input {
        let text = parts
            .iter()
            .filter_map(|part| match part {
                ResponsesMessagePart::Text(text) => Some(text.as_str()),
                ResponsesMessagePart::Input(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        input.push(message_item(role, text));
        parts.clear();
        return;
    }

    let content = parts
        .iter()
        .filter_map(|part| match part {
            ResponsesMessagePart::Text(text) if text.is_empty() => None,
            ResponsesMessagePart::Text(text) => Some(json!({
                "type": "input_text",
                "text": text.to_owned(),
            })),
            ResponsesMessagePart::Input(value) => Some(value.clone()),
        })
        .collect::<Vec<_>>();

    if !content.is_empty() {
        input.push(message_content_item(role, content));
    }
    parts.clear();
}

fn message_item(role: &Role, text: String) -> Value {
    json!({
        "role": role,
        "content": text,
    })
}

fn message_content_item(role: &Role, content: Vec<Value>) -> Value {
    json!({
        "role": role,
        "content": content,
    })
}

pub(crate) fn supports_part(value: &Value, tool: bool) -> bool {
    content_part_from_value(value).is_some()
        || tool
            && (encrypted_tool_result_text(value).is_some()
                || value["type"] == "tool_reference" && value["tool_name"].is_string())
}

fn content_part_from_unknown(value: &Value) -> ResponsesMessagePart {
    content_part_from_value(value).expect("validated message content")
}

fn content_part_from_value(value: &Value) -> Option<ResponsesMessagePart> {
    match value.get("type").and_then(Value::as_str) {
        Some("text") => value
            .get("text")
            .and_then(Value::as_str)
            .map(|text| ResponsesMessagePart::Text(text.to_string())),
        Some("image") | Some("input_image") | Some("image_url") => {
            unknown_image_url(value).map(|url| {
                let mut image = input_image_part(url);
                if let ResponsesMessagePart::Input(ref mut v) = image
                    && let Some(detail) = value
                        .get("detail")
                        .or_else(|| value.pointer("/image_url/detail"))
                {
                    v["detail"] = detail.clone();
                }
                image
            })
        }
        Some("document") | Some("input_file") | Some("file") => {
            input_file_part(value).map(ResponsesMessagePart::Input)
        }
        _ => None,
    }
}

fn input_image_part(image_url: String) -> ResponsesMessagePart {
    ResponsesMessagePart::Input(json!({
        "type": "input_image",
        "image_url": image_url,
    }))
}

fn unknown_image_url(value: &Value) -> Option<String> {
    match value.get("type").and_then(Value::as_str) {
        Some("image") => image_source_url(value.get("source")?),
        Some("input_image") => image_url_string(value.get("image_url")?),
        Some("image_url") => image_url_string(value.get("image_url")?),
        _ => None,
    }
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
            let media_type = string_field(source, &["media_type", "mediaType"])?;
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

fn input_file_part(value: &Value) -> Option<Value> {
    match value.get("type").and_then(Value::as_str) {
        Some("input_file") => normalize_input_file_part(value),
        Some("file") => value
            .get("file")
            .and_then(normalize_input_file_part)
            .or_else(|| normalize_input_file_part(value)),
        Some("document") => {
            let source = value.get("source")?;
            let mut part = match source.get("type").and_then(Value::as_str) {
                Some("base64") => {
                    let data = source.get("data").and_then(Value::as_str)?;
                    (!data.is_empty()).then(|| {
                        json!({
                            "type": "input_file",
                            "file_data": data,
                        })
                    })?
                }
                Some("url") => {
                    let url = source.get("url").and_then(Value::as_str)?;
                    (!url.is_empty()).then(|| {
                        json!({
                            "type": "input_file",
                            "file_url": url,
                        })
                    })?
                }
                Some("file") => {
                    let file_id = string_field(source, &["file_id", "fileId", "id"])?;
                    (!file_id.is_empty()).then(|| {
                        json!({
                            "type": "input_file",
                            "file_id": file_id,
                        })
                    })?
                }
                _ => return None,
            };
            if let Some(filename) = string_field(value, &["filename", "name", "title"])
                .or_else(|| string_field(source, &["filename", "name", "title"]))
            {
                part["filename"] = json!(filename);
            }
            Some(part)
        }
        _ => None,
    }
}

fn normalize_input_file_part(value: &Value) -> Option<Value> {
    let mut part = json!({"type": "input_file"});
    let mut has_payload = false;
    for field in ["file_data", "file_id", "file_url", "filename"] {
        if let Some(text) = value.get(field).and_then(Value::as_str)
            && !text.is_empty()
        {
            part[field] = json!(text);
            if field != "filename" {
                has_payload = true;
            }
        }
    }
    has_payload.then_some(part)
}

fn string_field<'a>(value: &'a Value, fields: &[&str]) -> Option<&'a str> {
    fields
        .iter()
        .find_map(|field| value.get(*field).and_then(Value::as_str))
}

pub fn tool_result_text(content: &Option<Value>, is_error: Option<bool>) -> String {
    let text = if is_error == Some(true) {
        tool_result_error_text(content)
    } else {
        match content {
            Some(Value::String(text)) => text.clone(),
            Some(value) => value.to_string(),
            None => String::new(),
        }
    };
    if is_error == Some(true) {
        format!("ERROR: {text}")
    } else {
        text
    }
}

fn tool_result_error_text(content: &Option<Value>) -> String {
    match content {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(tool_result_error_text_item)
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::String(text)) => text.clone(),
        Some(value) => value.to_string(),
        None => String::new(),
    }
}

fn tool_result_error_text_item(value: &Value) -> Option<String> {
    match value.get("type").and_then(Value::as_str) {
        Some("text") => value
            .get("text")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        Some("image") | Some("input_image") | Some("image_url") => {
            Some("[image omitted from error tool result]".to_string())
        }
        Some("document") | Some("input_file") | Some("file") => {
            Some("[document omitted from error tool result]".to_string())
        }
        Some(_) => Some(value.to_string()),
        None => None,
    }
}

pub fn tool_result_output(content: &Option<Value>, is_error: Option<bool>) -> Value {
    let has_encrypted_content = tool_result_has_encrypted_content(content);
    let typed = content
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|p| p["type"].is_string() && p["type"] != "text")
        });
    if !typed && !has_encrypted_content && is_error == Some(true) {
        return json!(tool_result_text(content, is_error));
    }
    match content {
        Some(Value::Array(items)) => {
            if !items
                .iter()
                .all(|item| item.get("type").and_then(Value::as_str).is_some())
            {
                return json!(tool_result_text(content, is_error));
            }
            let mut parts = items
                .iter()
                .map(tool_result_content_part)
                .filter_map(responses_message_part_to_value)
                .collect::<Vec<_>>();
            if is_error == Some(true) && !has_encrypted_content {
                parts.insert(0, json!({"type":"input_text","text":"ERROR:"}));
            }
            if parts.is_empty() {
                json!("")
            } else {
                json!(parts)
            }
        }
        _ => json!(tool_result_text(content, is_error)),
    }
}

fn tool_result_content_part(value: &Value) -> ResponsesMessagePart {
    if let Some(encrypted_content) = encrypted_tool_result_text(value) {
        return ResponsesMessagePart::Input(json!({
            "type": "encrypted_content",
            "encrypted_content": encrypted_content,
        }));
    }
    if value["type"] == "tool_reference"
        && let Some(name) = value["tool_name"].as_str()
    {
        return ResponsesMessagePart::Text(format!("Tool: {name}"));
    }
    content_part_from_value(value).expect("validated tool result content")
}

fn tool_result_has_encrypted_content(content: &Option<Value>) -> bool {
    content
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| encrypted_tool_result_text(item).is_some())
        })
}

fn encrypted_tool_result_text(value: &Value) -> Option<&str> {
    (value.get("type").and_then(Value::as_str) == Some("text")
        && value
            .get("_meta")
            .and_then(|meta| meta.get("codex/encryptedContent"))
            .and_then(Value::as_bool)
            == Some(true))
    .then(|| value.get("text").and_then(Value::as_str))
    .flatten()
}

fn responses_message_part_to_value(part: ResponsesMessagePart) -> Option<Value> {
    match part {
        ResponsesMessagePart::Text(text) if text.is_empty() => None,
        ResponsesMessagePart::Text(text) => Some(json!({
            "type": "input_text",
            "text": text,
        })),
        ResponsesMessagePart::Input(value) => Some(value),
    }
}

pub(crate) fn valid_function_schema(schema: &Value) -> bool {
    schema.is_object()
        && schema.get("type").is_none_or(|kind| kind == "object")
        && schema.get("properties").is_none_or(Value::is_object)
        && schema.get("required").is_none_or(|required| {
            required
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
        })
}

pub(crate) fn validate_function_tool(tool: &Tool, index: usize) -> Result<(), String> {
    if !valid_function_schema(&tool.input_schema) {
        return Err(format!(
            "tools[{index}].input_schema must describe an object with valid properties and required fields"
        ));
    }
    if tool
        .extra
        .get("strict")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Err(format!("tools[{index}].strict must be a boolean"));
    }
    Ok(())
}

fn convert_function_tool(
    tool: &Tool,
    index: usize,
    correlation: &ResponsesCorrelation,
) -> Result<Value, String> {
    validate_function_tool(tool, index)?;
    let schema = &tool.input_schema;
    let mut value = json!({
        "type": "function",
        "name": correlation.upstream_tool_name(&tool.name),
        "parameters":schema,
    });

    if let Some(strict) = tool.extra.get("strict") {
        value["strict"] = strict.clone();
    }
    if let Some(description) = &tool.description {
        value["description"] = json!(description);
    }

    Ok(value)
}

fn convert_web_search_tool(tool: &Tool, tool_index: usize) -> Result<Value, String> {
    let mut value = json!({"type": "web_search"});
    let allowed_domains = normalize_web_search_domains(tool, tool_index, "allowed_domains")?;
    let blocked_domains = normalize_web_search_domains(tool, tool_index, "blocked_domains")?;

    if allowed_domains.is_some() && blocked_domains.is_some() {
        return Err(format!(
            "tools[{tool_index}] cannot specify both allowed_domains and blocked_domains"
        ));
    }

    if allowed_domains.is_some() || blocked_domains.is_some() {
        let mut filters = serde_json::Map::new();
        if let Some(domains) = allowed_domains {
            filters.insert("allowed_domains".to_string(), json!(domains));
        }
        if let Some(domains) = blocked_domains {
            filters.insert("blocked_domains".to_string(), json!(domains));
        }
        value["filters"] = Value::Object(filters);
    }
    if let Some(location) = tool.extra.get("user_location") {
        value["user_location"] = location.clone();
    }
    Ok(value)
}

fn normalize_web_search_domains(
    tool: &Tool,
    tool_index: usize,
    field: &str,
) -> Result<Option<Vec<String>>, String> {
    let Some(value) = tool.extra.get(field).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let domains = value
        .as_array()
        .ok_or_else(|| format!("tools[{tool_index}].{field} must be an array"))?;
    let mut normalized = Vec::with_capacity(domains.len());
    let mut seen = HashSet::with_capacity(domains.len());
    for (domain_index, domain) in domains.iter().enumerate() {
        let domain = domain.as_str().ok_or_else(|| {
            format!("tools[{tool_index}].{field}[{domain_index}] must be a string")
        })?;
        let domain = domain.trim();
        if domain.is_empty() {
            continue;
        }
        let domain = domain.to_ascii_lowercase();
        if seen.insert(domain.clone()) {
            normalized.push(domain);
        }
    }
    Ok((!normalized.is_empty()).then_some(normalized))
}

fn normalize_responses_tool_choice(
    tool_choice: &Value,
    native_tool_choices: &HashMap<String, &str>,
    correlation: &ResponsesCorrelation,
) -> Value {
    if tool_choice.get("type").and_then(Value::as_str) == Some("tool")
        && let Some(name) = tool_choice.get("name").and_then(Value::as_str)
        && let Some(native_type) = native_tool_choices.get(name)
    {
        return json!({"type": native_type});
    }
    let mut normalized = normalize_for_responses(tool_choice);
    if let Some(name) = normalized.get("name").and_then(Value::as_str) {
        normalized["name"] = json!(correlation.upstream_tool_name(name));
    }
    normalized
}
