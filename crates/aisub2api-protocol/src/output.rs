//! Protocol encoding and aggregation shared by HTTP streaming and buffered consumers.
use crate::{Frame as ProviderEvent, SseEvent, chat_text::ChatText, chat_tools::ChatTools};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
#[derive(Debug, Clone)]
pub struct ChatCompletionsOptions {
    pub model: String,
    pub include_usage: bool,
}

#[derive(Debug, Clone)]
pub struct ResponsesOptions {
    pub model: String,
    pub response_fields: Map<String, Value>,
}

pub fn format_anthropic_event(event: &SseEvent) -> Vec<u8> {
    let data = serde_json::to_string(&event.data).unwrap_or_default();
    if event.event.is_empty() {
        format!("data: {data}\n\n").into_bytes()
    } else {
        format!("event: {}\ndata: {data}\n\n", event.event).into_bytes()
    }
}

fn data_frame(value: &Value) -> Vec<u8> {
    format!(
        "data: {}\n\n",
        serde_json::to_string(value).unwrap_or_default()
    )
    .into_bytes()
}

fn responses_frame(event: &str, value: &Value) -> Vec<u8> {
    format!(
        "event: {event}\ndata: {}\n\n",
        serde_json::to_string(value).unwrap_or_default()
    )
    .into_bytes()
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    known: bool,
    input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    cached_tokens: u64,
}

impl Usage {
    fn merge(&mut self, value: &Value) {
        self.known |= value["input_tokens"].is_u64() || value["output_tokens"].is_u64();
        let cache_creation = value["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        let cached = value["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .or_else(|| value["cache_read_input_tokens"].as_u64())
            .unwrap_or(0);
        let input = value["input_tokens"].as_u64().unwrap_or(0);
        let input = if value.get("input_tokens_details").is_some() {
            input
        } else {
            input.saturating_add(cache_creation).saturating_add(cached)
        };
        self.input_tokens = self.input_tokens.max(input);
        self.output_tokens = self
            .output_tokens
            .max(value["output_tokens"].as_u64().unwrap_or(0));
        self.reasoning_tokens = self.reasoning_tokens.max(
            value["output_tokens_details"]["reasoning_tokens"]
                .as_u64()
                .or_else(|| value["reasoning_output_tokens"].as_u64())
                .unwrap_or(0),
        );
        self.cached_tokens = self.cached_tokens.max(cached);
    }

    fn total_input(self) -> u64 {
        self.input_tokens
    }

    fn chat_json(self) -> Value {
        if !self.known {
            return Value::Null;
        }
        json!({
            "prompt_tokens": self.total_input(),
            "completion_tokens": self.output_tokens,
            "total_tokens": self.total_input().saturating_add(self.output_tokens),
            "prompt_tokens_details": {
                "cached_tokens": self.cached_tokens,
            },
            "completion_tokens_details": {
                "reasoning_tokens": self.reasoning_tokens,
            }
        })
    }
}

fn usage_from_message(message: &Value) -> Usage {
    let mut usage = Usage::default();
    usage.merge(&message["usage"]);
    usage
}

fn stop_reason(message: &Value) -> &str {
    message["stop_reason"].as_str().unwrap_or("end_turn")
}

fn chat_finish_reason(reason: &str, has_client_calls: bool) -> &str {
    match reason {
        "tool_use" if has_client_calls => "tool_calls",
        "tool_use" => "stop",
        "max_tokens" => "length",
        "refusal" => "content_filter",
        "end_turn" | "stop_sequence" => "stop",
        other => other,
    }
}

pub fn native_chat_completion_response(
    events: &[ProviderEvent],
    options: &ChatCompletionsOptions,
) -> Result<Option<Value>, &'static str> {
    let Some((terminal_kind, response)) = events.iter().rev().find_map(|event| {
        let event = event.response()?;
        let kind = event.data["type"].as_str()?;
        matches!(
            kind,
            "response.completed" | "response.incomplete" | "response.failed"
        )
        .then_some((kind, &event.data["response"]))
    }) else {
        return Ok(None);
    };
    if terminal_kind == "response.failed" || response["status"] == "failed" {
        return Err("upstream response failed");
    }
    let mut parts = ChatText::default();
    let mut tools = ChatTools::default();
    for event in events.iter().filter_map(ProviderEvent::response) {
        parts.observe(&event.data, |_, _| {});
        if parts.conflict {
            return Err("conflicting upstream text snapshot");
        }
        tools.observe(&event.data, |_| {})?;
    }
    let (text, refusal, annotations) = parts.into_message();
    let reasoning = reasoning_text(response);
    let tool_calls = tools.into_calls();
    let mut assistant = json!({
        "role": "assistant",
        "content": if text.is_empty() && (!tool_calls.is_empty() || !refusal.is_empty()) {
            Value::Null
        } else {
            Value::String(text)
        },
    });
    if !annotations.is_empty() {
        assistant["annotations"] = Value::Array(annotations);
    }
    if !refusal.is_empty() {
        assistant["refusal"] = Value::String(refusal);
    }
    if !reasoning.is_empty() {
        assistant["reasoning_content"] = Value::String(reasoning);
    }
    if !tool_calls.is_empty() {
        assistant["tool_calls"] = Value::Array(tool_calls);
    }
    let finish_reason =
        native_chat_finish_reason(terminal_kind, response, !assistant["tool_calls"].is_null());
    let mut usage = Usage::default();
    usage.merge(&response["usage"]);
    Ok(Some(json!({
        "id": format!("chatcmpl-{}", compact_uuid()),
        "object": "chat.completion",
        "created": unix_timestamp(),
        "model": options.model,
        "choices": [{
            "index": 0,
            "message": assistant,
            "logprobs": null,
            "finish_reason": finish_reason,
        }],
        "usage": usage.chat_json(),
        "system_fingerprint": null,
    })))
}

fn reasoning_text(response: &Value) -> String {
    response["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["type"] == "reasoning")
        .flat_map(|i| [&i["summary"], &i["content"]])
        .flat_map(|s| s.as_array().into_iter().flatten())
        .filter_map(|p| p["text"].as_str())
        .collect()
}

fn native_chat_finish_reason(kind: &str, response: &Value, client_tool: bool) -> &'static str {
    match response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
    {
        Some("content_filter" | "content_policy_violation") => "content_filter",
        Some("max_tokens" | "max_output_tokens") => "length",
        _ if kind == "response.incomplete" || response["status"] == "incomplete" => "length",
        _ if client_tool => "tool_calls",
        _ => "stop",
    }
}

pub fn chat_completion_response(options: &ChatCompletionsOptions, message: &Value) -> Value {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();

    for block in message["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => text.push_str(block["text"].as_str().unwrap_or_default()),
            Some("thinking") => reasoning.push_str(block["thinking"].as_str().unwrap_or_default()),
            Some("tool_use") => {
                tool_calls.push(json!({
                    "id": block["id"].as_str().unwrap_or_default(),
                    "type": "function",
                    "function": {
                        "name": block["name"].as_str().unwrap_or_default(),
                        "arguments": serde_json::to_string(&block["input"])
                            .unwrap_or_else(|_| "{}".to_string()),
                    }
                }));
            }
            _ => {}
        }
    }

    let mut assistant = json!({
        "role": "assistant",
        "content": if text.is_empty() && !tool_calls.is_empty() {
            Value::Null
        } else {
            Value::String(text)
        },
    });
    if !reasoning.is_empty() {
        assistant["reasoning_content"] = Value::String(reasoning);
    }
    if !tool_calls.is_empty() {
        assistant["tool_calls"] = Value::Array(tool_calls);
    }

    json!({
        "id": chat_completion_id(message),
        "object": "chat.completion",
        "created": unix_timestamp(),
        "model": options.model,
        "choices": [{
            "index": 0,
            "message": assistant,
            "logprobs": null,
            "finish_reason": chat_finish_reason(stop_reason(message),assistant["tool_calls"].is_array()),
        }],
        "usage": usage_from_message(message).chat_json(),
        "system_fingerprint": null,
    })
}

fn chat_completion_id(message: &Value) -> String {
    message["id"]
        .as_str()
        .filter(|id| id.starts_with("chatcmpl-"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("chatcmpl-{}", compact_uuid()))
}

fn compact_uuid() -> String {
    Uuid::new_v4().simple().to_string()
}

pub struct ChatStreamEncoder {
    failed: bool,
    direct: bool,
    options: ChatCompletionsOptions,
    id: String,
    created: u64,
    started: bool,
    finish_sent: bool,
    done: bool,
    finish_reason: String,
    usage: Usage,
    tool_indices: HashMap<u32, u32>,
    native_tools: ChatTools,
    native_text: ChatText,
    reasoning: String,
    next_tool_index: u32,
}

impl ChatStreamEncoder {
    pub fn failed(&self) -> bool {
        self.failed
    }
    pub fn forward(&mut self, e: &SseEvent) -> Vec<Vec<u8>> {
        let mut data = e.data.clone();
        data["model"] = json!(self.options.model);
        self.direct = true;
        if let Some(id) = data["id"].as_str() {
            self.id = id.to_owned();
        }
        if let Some(created) = data["created"].as_u64() {
            self.created = created;
        }
        vec![data_frame(&data)]
    }

    pub fn new(options: ChatCompletionsOptions) -> Self {
        Self {
            options,
            failed: false,
            direct: false,
            id: format!("chatcmpl-{}", compact_uuid()),
            created: unix_timestamp(),
            started: false,
            finish_sent: false,
            done: false,
            finish_reason: "stop".to_string(),
            usage: Usage::default(),
            tool_indices: HashMap::new(),
            native_tools: ChatTools::default(),
            native_text: ChatText::default(),
            reasoning: String::new(),
            next_tool_index: 0,
        }
    }

    pub fn encode_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        if self.done {
            return Vec::new();
        }

        match event.data["type"]
            .as_str()
            .or_else(|| (!event.event.is_empty()).then_some(event.event.as_str()))
        {
            Some("message_start") => {
                if let Some(id) = event.data["message"]["id"].as_str()
                    && id.starts_with("chatcmpl-")
                {
                    self.id = id.to_string();
                }
                self.usage.merge(&event.data["message"]["usage"]);
                self.ensure_started()
            }
            Some("content_block_start") => {
                let mut frames = self.ensure_started();
                let block = &event.data["content_block"];
                if block["type"] == "tool_use" {
                    let block_index = event.data["index"].as_u64().unwrap_or(0) as u32;
                    let tool_index = self.tool_index(block_index);
                    let arguments = match block.get("input") {
                        Some(Value::Object(object)) if object.is_empty() => String::new(),
                        Some(Value::Null) | None => String::new(),
                        Some(input) => {
                            serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string())
                        }
                    };
                    frames.push(self.chunk(
                        json!({
                            "tool_calls": [{
                                "index": tool_index,
                                "id": block["id"].as_str().unwrap_or_default(),
                                "type": "function",
                                "function": {
                                    "name": block["name"].as_str().unwrap_or_default(),
                                    "arguments": arguments,
                                }
                            }]
                        }),
                        None,
                    ));
                }
                frames
            }
            Some("content_block_delta") => {
                let mut frames = self.ensure_started();
                let delta = &event.data["delta"];
                let frame = match delta["type"].as_str() {
                    Some("text_delta") => Some(self.chunk(json!({"content": delta["text"]}), None)),
                    Some("thinking_delta") => {
                        Some(self.chunk(json!({"reasoning_content": delta["thinking"]}), None))
                    }
                    Some("input_json_delta") => {
                        let block_index = event.data["index"].as_u64().unwrap_or(0) as u32;
                        let Some(&tool_index) = self.tool_indices.get(&block_index) else {
                            return frames;
                        };
                        Some(self.chunk(
                            json!({
                                "tool_calls": [{
                                    "index": tool_index,
                                    "function": {
                                        "arguments": delta["partial_json"].as_str().unwrap_or_default(),
                                    }
                                }]
                            }),
                            None,
                        ))
                    }
                    _ => None,
                };
                if let Some(frame) = frame {
                    frames.push(frame);
                }
                frames
            }
            Some("message_delta") => {
                self.usage.merge(&event.data["usage"]);
                self.finish_reason = chat_finish_reason(
                    event.data["delta"]["stop_reason"]
                        .as_str()
                        .unwrap_or("end_turn"),
                    !self.tool_indices.is_empty() || self.native_tools.has_calls(),
                )
                .to_string();
                Vec::new()
            }
            Some("message_stop") => self.finish(),
            Some("error") => self.encode_error(
                event.data["error"]["message"]
                    .as_str()
                    .unwrap_or("upstream stream error")
                    .to_string(),
            ),
            _ => Vec::new(),
        }
    }

    pub fn encode_native_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        if self.done {
            return Vec::new();
        }
        let mut deltas = Vec::new();
        self.native_text.observe(&event.data, |field, text| {
            if !text.is_empty() {
                deltas.push(json!({(field):text}));
            }
        });
        if self.native_text.conflict {
            return self.encode_error("conflicting upstream text snapshot".into());
        }
        if let Err(message) = self.native_tools.observe(&event.data, |call| {
            deltas.push(json!({"tool_calls":[call]}))
        }) {
            return self.encode_error(message.to_owned());
        }
        let mut frames = if deltas.is_empty() {
            Vec::new()
        } else {
            self.ensure_started()
        };
        frames.extend(deltas.into_iter().map(|delta| self.chunk(delta, None)));
        frames.extend(self.encode_native_control(event));
        frames
    }

    fn encode_native_control(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        match event.data["type"].as_str().unwrap_or(event.event.as_str()) {
            "response.created" | "response.in_progress" => {
                if let Some(response) = event.data.get("response") {
                    self.usage.merge(&response["usage"]);
                }
                self.ensure_started()
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                self.reasoning
                    .push_str(event.data["delta"].as_str().unwrap_or_default());
                let mut frames = self.ensure_started();
                frames.push(self.chunk(
                    json!({
                        "reasoning_content": event.data["delta"].as_str().unwrap_or_default()
                    }),
                    None,
                ));
                frames
            }
            "response.completed" | "response.incomplete" => {
                let response = &event.data["response"];
                self.usage.merge(&response["usage"]);
                self.finish_reason = native_chat_finish_reason(
                    event.data["type"].as_str().unwrap_or_default(),
                    response,
                    self.native_tools.has_calls(),
                )
                .into();
                let snapshot = reasoning_text(response);
                let mut frames = Vec::new();
                if let Some(extra) = snapshot.strip_prefix(&self.reasoning)
                    && !extra.is_empty()
                {
                    frames.extend(self.ensure_started());
                    frames.push(self.chunk(json!({"reasoning_content":extra}), None));
                }
                frames.extend(self.finish());
                frames
            }
            "response.failed" | "error" => self.encode_error(
                event
                    .data
                    .pointer("/response/error/message")
                    .or_else(|| event.data.pointer("/error/message"))
                    .or_else(|| event.data.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error")
                    .to_owned(),
            ),
            _ => Vec::new(),
        }
    }

    fn ensure_started(&mut self) -> Vec<Vec<u8>> {
        if self.started {
            return Vec::new();
        }
        self.started = true;
        vec![self.chunk(json!({"role": "assistant", "content": ""}), None)]
    }

    fn tool_index(&mut self, block_index: u32) -> u32 {
        if let Some(index) = self.tool_indices.get(&block_index) {
            return *index;
        }
        let index = self.next_tool_index;
        self.next_tool_index = self.next_tool_index.saturating_add(1);
        self.tool_indices.insert(block_index, index);
        index
    }

    fn chunk(&self, delta: Value, finish_reason: Option<String>) -> Vec<u8> {
        data_frame(&json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.options.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "logprobs": null,
                "finish_reason": finish_reason,
            }],
            "system_fingerprint": null,
        }))
    }

    pub fn encode_error(&mut self, message: String) -> Vec<Vec<u8>> {
        self.encode_error_fields(message, "server_error", "upstream_stream_error")
    }

    pub fn encode_error_fields(&mut self, message: String, kind: &str, code: &str) -> Vec<Vec<u8>> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        self.failed = true;
        vec![
            data_frame(&json!({
                "error": {
                    "message": message,
                    "type": kind,
                    "param": null,
                    "code": code,
                }
            })),
            b"data: [DONE]\n\n".to_vec(),
        ]
    }

    pub fn finish(&mut self) -> Vec<Vec<u8>> {
        if self.done {
            return Vec::new();
        }
        let mut frames = if self.direct {
            Vec::new()
        } else {
            self.ensure_started()
        };
        if !self.finish_sent && !self.direct {
            self.finish_sent = true;
            frames.push(self.chunk(json!({}), Some(self.finish_reason.clone())));
        }
        if self.options.include_usage && !self.direct && self.usage.known {
            frames.push(data_frame(&json!({
                "id": self.id,
                "object": "chat.completion.chunk",
                "created": self.created,
                "model": self.options.model,
                "choices": [],
                "usage": self.usage.chat_json(),
                "system_fingerprint": null,
            })));
        }
        frames.push(b"data: [DONE]\n\n".to_vec());
        self.done = true;
        frames
    }
}

pub struct ResponsesStreamEncoder {
    options: ResponsesOptions,
    sequence: u64,
    done: bool,
}
impl ResponsesStreamEncoder {
    pub fn new(options: ResponsesOptions) -> Self {
        Self {
            options,
            sequence: 0,
            done: false,
        }
    }
    pub fn encode_native_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        if self.done {
            return Vec::new();
        }
        let event_name = event
            .data
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event.event.as_str());
        if event_name.is_empty() {
            return Vec::new();
        }

        let mut payload = event.data.clone();
        if let Some(sequence) = payload["sequence_number"].as_u64() {
            self.sequence = self.sequence.max(sequence.saturating_add(1));
        } else {
            payload["sequence_number"] = json!(self.sequence);
            self.sequence = self.sequence.saturating_add(1);
        }
        if let Some(response) = payload.get_mut("response") {
            normalize_native_response(response, &self.options);
        }
        if matches!(
            event_name,
            "response.completed" | "response.incomplete" | "response.failed" | "error"
        ) {
            self.done = true;
        }
        vec![responses_frame(event_name, &payload)]
    }

    fn event(&mut self, event: &str, mut payload: Value) -> Vec<u8> {
        payload["sequence_number"] = json!(self.sequence);
        self.sequence = self.sequence.saturating_add(1);
        responses_frame(event, &payload)
    }

    pub fn encode_error(&mut self, message: String) -> Vec<Vec<u8>> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        vec![self.event(
            "error",
            json!({
                "type": "error",
                "code": "upstream_stream_error",
                "message": message,
                "param": null,
            }),
        )]
    }
}
fn normalize_native_response(response: &mut Value, options: &ResponsesOptions) {
    response["model"] = Value::String(options.model.clone());
    apply_response_fields(response, &options.response_fields);
}

pub fn native_responses_response(
    events: &mut Vec<ProviderEvent>,
    options: &ResponsesOptions,
) -> Option<Value> {
    let ProviderEvent::Responses(mut event) = events.pop()? else {
        return None;
    };
    if !matches!(
        event.event.as_str(),
        "response.completed" | "response.incomplete" | "response.failed"
    ) {
        return None;
    }
    let mut response = event.data.get_mut("response").map(Value::take)?;
    normalize_native_response(&mut response, options);
    Some(response)
}

fn apply_response_fields(response: &mut Value, fields: &Map<String, Value>) {
    let Some(object) = response.as_object_mut() else {
        return;
    };
    for (key, value) in fields {
        object.insert(key.clone(), value.clone());
    }
}
