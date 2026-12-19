//! Responses -> Messages projection. Only instantiated for a Messages consumer.
use crate::reasoning_markers::{ReasoningTextSplitter, TextSegment};
use crate::{
    ProviderUsageMetadata, SseEvent, correlation::ResponsesCorrelation, signature::is_gpt_signature,
};
use aisub2api_core::ReasoningMarkerMode;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
pub fn provider_usage_from_responses_usage(usage: &Value) -> ProviderUsageMetadata {
    let input_tokens = usage["input_tokens"].as_u64().unwrap_or(0);
    let cached_input_tokens = responses_cached_input_tokens(usage).min(input_tokens);
    let cache_write_input_tokens = responses_cache_write_input_tokens(usage)
        .map(|tokens| tokens.min(input_tokens.saturating_sub(cached_input_tokens)));
    let cache_creation_input_tokens = cache_write_input_tokens
        .unwrap_or_else(|| usage["cache_creation_input_tokens"].as_u64().unwrap_or(0));

    ProviderUsageMetadata {
        input_tokens: input_tokens
            .saturating_sub(cached_input_tokens)
            .saturating_sub(cache_write_input_tokens.unwrap_or(0)),
        output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
        reasoning_output_tokens: responses_reasoning_output_tokens(usage),
        cache_creation_input_tokens,
        cache_read_input_tokens: cached_input_tokens,
    }
}

fn responses_reasoning_output_tokens(usage: &Value) -> u64 {
    usage
        .pointer("/output_tokens_details/reasoning_tokens")
        .or_else(|| usage.pointer("/completion_tokens_details/reasoning_tokens"))
        .or_else(|| usage.get("reasoning_output_tokens"))
        .or_else(|| usage.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn responses_cached_input_tokens(usage: &Value) -> u64 {
    usage
        .pointer("/input_tokens_details/cached_tokens")
        .or_else(|| usage.pointer("/prompt_tokens_details/cached_tokens"))
        .or_else(|| usage.get("cached_input_tokens"))
        .or_else(|| usage.get("cache_read_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn responses_cache_write_input_tokens(usage: &Value) -> Option<u64> {
    usage
        .pointer("/input_tokens_details/cache_write_tokens")
        .or_else(|| usage.pointer("/prompt_tokens_details/cache_write_tokens"))
        .or_else(|| usage.get("cache_write_input_tokens"))
        .or_else(|| usage.get("cache_write_tokens"))
        .and_then(Value::as_u64)
}

fn u64_to_u32_saturating(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn responses_usage_json(
    input_tokens: u32,
    output_tokens: u32,
    cache_creation_input_tokens: u32,
    cache_read_input_tokens: u32,
) -> Value {
    json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cache_creation_input_tokens": cache_creation_input_tokens,
        "cache_read_input_tokens": cache_read_input_tokens,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenBlock {
    Text(u32),
    Thinking(u32),
}

/// Removes the empty HTML comment that Codex may use as a separator between
/// reasoning summary parts. The marker can be split across arbitrary SSE
/// deltas, so only a possible standalone marker at the start of a line is
/// buffered. Normal summary text continues to stream immediately.
struct ReasoningSummaryFilter {
    at_line_start: bool,
    candidate: String,
}

impl Default for ReasoningSummaryFilter {
    fn default() -> Self {
        Self {
            at_line_start: true,
            candidate: String::new(),
        }
    }
}

impl ReasoningSummaryFilter {
    fn push(&mut self, text: &str) -> String {
        let mut output = String::with_capacity(text.len());

        for ch in text.chars() {
            if !self.at_line_start {
                output.push(ch);
                if ch == '\n' {
                    self.at_line_start = true;
                }
                continue;
            }

            self.candidate.push(ch);
            if ch == '\n' {
                if !is_blank_reasoning_summary_comment_line(&self.candidate) {
                    output.push_str(&self.candidate);
                }
                self.candidate.clear();
            } else if !could_be_blank_reasoning_summary_comment_line(&self.candidate) {
                output.push_str(&self.candidate);
                self.candidate.clear();
                self.at_line_start = false;
            }
        }

        output
    }

    fn finish(&mut self) -> String {
        let candidate = std::mem::take(&mut self.candidate);
        self.at_line_start = true;

        if candidate.trim().is_empty()
            || is_blank_reasoning_summary_comment_line(&candidate)
            || is_incomplete_blank_reasoning_summary_comment(&candidate)
        {
            String::new()
        } else {
            candidate
        }
    }
}

fn is_blank_reasoning_summary_comment_line(line: &str) -> bool {
    let line = line.trim_matches(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n'));
    let Some(inner) = line
        .strip_prefix("<!--")
        .and_then(|line| line.strip_suffix("-->"))
    else {
        return false;
    };

    inner.chars().all(|ch| matches!(ch, ' ' | '\t'))
}

fn could_be_blank_reasoning_summary_comment_line(candidate: &str) -> bool {
    let candidate = candidate.trim_start_matches([' ', '\t']);
    if candidate.is_empty() || "<!--".starts_with(candidate) {
        return true;
    }

    let Some(after_open) = candidate.strip_prefix("<!--") else {
        return false;
    };
    let after_open = after_open.trim_start_matches([' ', '\t']);
    if after_open.is_empty() || "-->".starts_with(after_open) {
        return true;
    }

    let Some(after_close) = after_open.strip_prefix("-->") else {
        return false;
    };
    after_close
        .chars()
        .all(|ch| matches!(ch, ' ' | '\t' | '\r'))
}

fn is_incomplete_blank_reasoning_summary_comment(candidate: &str) -> bool {
    candidate
        .trim_start_matches([' ', '\t'])
        .starts_with("<!--")
        && could_be_blank_reasoning_summary_comment_line(candidate)
}

fn strip_blank_reasoning_summary_comment_lines(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut removed = false;

    for line in text.split_inclusive('\n') {
        if is_blank_reasoning_summary_comment_line(line) {
            removed = true;
        } else {
            output.push_str(line);
        }
    }

    if removed {
        output.truncate(output.trim_end().len());
        output
    } else {
        text.to_string()
    }
}

#[derive(Default)]
pub struct ResponsesStreamConverter {
    text: crate::chat_text::ChatText,
    message_id: String,
    model: String,
    started: bool,
    next_block_index: u32,
    open_block: Option<OpenBlock>,
    output_blocks: HashMap<(u64, u64), u32>,
    reasoning_text: ReasoningTextSplitter,
    reasoning_text_key: Option<(u64, u64)>,
    reasoning_delta_buffers: HashMap<(bool, u64, u64), String>,
    reasoning_summary_filters: HashMap<(u64, u64), ReasoningSummaryFilter>,
    reasoning_summary_emitted: HashSet<(u64, u64)>,
    function_blocks: HashMap<u64, u32>,
    function_names: HashMap<u64, String>,
    function_call_ids: HashMap<u64, String>,
    function_argument_buffers: HashMap<u64, String>,
    function_argument_emitted: HashMap<u64, String>,
    function_queue: VecDeque<u64>,
    function_done: HashSet<u64>,
    function_completed: HashSet<u64>,
    function_custom: HashSet<u64>,
    custom_tool_input_buffers: HashMap<u64, String>,
    custom_tool_input_raw_emitted: HashMap<u64, usize>,
    active_function: Option<u64>,
    tool_aliases: HashMap<String, u64>,
    deferred_events: Vec<Value>,
    deferred_bytes: u64,
    custom_tool_input_open: HashSet<u64>,
    custom_tool_input_emitted: HashSet<u64>,
    saw_function_call: bool,
    reasoning_signatures: HashMap<u64, String>,
    reasoning_completed: HashSet<u64>,
    current_reasoning_output: Option<u64>,
    web_search_completed: HashSet<String>,
    correlation: ResponsesCorrelation,
    input_tokens: u32,
    output_tokens: u32,
    cache_creation_input_tokens: u32,
    cache_read_input_tokens: u32,
    stopped: bool,
}

impl ResponsesStreamConverter {
    pub fn new() -> Self {
        Self::with_marker_mode(ReasoningMarkerMode::Strict)
    }

    pub fn with_marker_mode(marker_mode: ReasoningMarkerMode) -> Self {
        Self::with_context(marker_mode, ResponsesCorrelation::default())
    }

    pub fn with_context(
        marker_mode: ReasoningMarkerMode,
        correlation: ResponsesCorrelation,
    ) -> Self {
        Self {
            message_id: format!("msg_{}", uuid::Uuid::new_v4().to_string().replace('-', "")),
            reasoning_text: ReasoningTextSplitter::new(marker_mode),
            correlation,
            ..Default::default()
        }
    }

    pub fn has_conflict(&self) -> bool {
        self.text.conflict
    }

    /// A Messages tool block must be contiguous, so a different output can
    /// arrive while the block is open. Bound that queue independently.
    pub fn project(
        &mut self,
        event: &Value,
        first_pending: u64,
        limit: u64,
    ) -> Result<Vec<SseEvent>, &'static str> {
        if matches!(
            event["type"].as_str(),
            Some("response.completed" | "response.incomplete")
        ) {
            let mut events = Vec::new();
            self.ensure_started(&event["response"], &mut events);
            for (i, item) in event["response"]["output"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if (i as u64) < first_pending {
                    continue;
                }
                events.extend(self.process_event(
                    &json!({"type":"response.output_item.done","output_index":i,"item":item}),
                ));
            }
            events.extend(self.process_event(event));
            return Ok(events);
        }
        if !self.function_queue.is_empty()
            && !is_tool_protocol_event(event["type"].as_str().unwrap_or_default(), event)
        {
            self.deferred_bytes = self
                .deferred_bytes
                .saturating_add(crate::serialized_json_size(event).unwrap_or(u64::MAX))
                .saturating_add(64);
            if self.deferred_bytes > limit {
                return Err("deferred Messages events exceed state limit");
            }
        }
        Ok(self.process_event(event))
    }

    pub fn process_event(&mut self, event: &Value) -> Vec<SseEvent> {
        let mut events = Vec::new();
        let event_type = event["type"].as_str().unwrap_or_default();

        if !self.function_queue.is_empty() && !is_tool_protocol_event(event_type, event) {
            self.deferred_events.push(event.clone());
            return events;
        }

        let mut fragments = Vec::new();
        self.text.observe_part(event, |(output, index), _, text| {
            fragments.push((output, index, text.to_owned()))
        });
        for (output, index, text) in fragments {
            self.ensure_started(event.get("response").unwrap_or(event), &mut events);
            self.emit_text_stream(output, index, &text, &mut events);
        }
        match event_type {
            "response.created" | "response.in_progress" => {
                if let Some(response) = event.get("response") {
                    self.ensure_started(response, &mut events);
                }
            }
            "response.output_item.added" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                self.handle_output_item_added(event, &mut events);
            }
            "response.reasoning_summary_text.delta" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                let delta = event["delta"].as_str().unwrap_or_default();
                self.emit_reasoning_summary_stream_text(event, delta, false, &mut events);
            }
            "response.reasoning_summary_text.done" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                let text = event["text"].as_str().unwrap_or_default();
                self.emit_reasoning_summary_stream_text(event, text, true, &mut events);
            }
            "response.reasoning_text.delta" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                let delta = event["delta"].as_str().unwrap_or_default();
                self.emit_reasoning_stream_text(event_type, event, delta, false, &mut events);
            }
            "response.reasoning_text.done" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                let text = event["text"].as_str().unwrap_or_default();
                self.emit_reasoning_stream_text(event_type, event, text, true, &mut events);
            }
            "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                let text = event["part"]["text"].as_str().unwrap_or_default();
                self.emit_reasoning_summary_stream_text(
                    event,
                    text,
                    event_type.ends_with(".done"),
                    &mut events,
                );
            }
            "response.function_call_arguments.delta" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                self.flush_reasoning_text(&mut events);
                let output_index = self.tool_output_index(event);
                let delta = event["delta"].as_str().unwrap_or_default();
                if !delta.is_empty() {
                    self.remember_tool_call_metadata(output_index, event);
                    self.enqueue_function(output_index, false);
                    self.function_argument_buffers
                        .entry(output_index)
                        .or_default()
                        .push_str(delta);
                    self.drain_function_queue(&mut events);
                }
            }
            "response.function_call_arguments.done" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                self.flush_reasoning_text(&mut events);
                self.handle_function_call_arguments_done(event, &mut events);
            }
            "response.custom_tool_call_input.delta" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                self.flush_reasoning_text(&mut events);
                self.handle_custom_tool_call_input_delta(event, &mut events);
            }
            "response.custom_tool_call_input.done" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                self.flush_reasoning_text(&mut events);
                self.handle_custom_tool_call_input_done(event, &mut events);
            }
            "response.output_item.done" => {
                self.ensure_started(event.get("response").unwrap_or(event), &mut events);
                self.flush_reasoning_text(&mut events);
                self.handle_output_item_done(event, &mut events);
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                if let Some(response) = event.get("response") {
                    self.ensure_started(response, &mut events);
                    self.set_usage(response);
                    self.recover_terminal_tool_calls(response);
                    self.function_done
                        .extend(self.function_queue.iter().copied());
                    self.drain_function_queue(&mut events);
                    self.replay_deferred_events(&mut events);
                    self.recover_terminal_native_items(response, &mut events);
                    self.flush_reasoning_text(&mut events);
                    self.stop_response(response, &mut events);
                }
            }
            _ => {}
        }

        if self.function_queue.is_empty() && !self.deferred_events.is_empty() && !self.stopped {
            self.replay_deferred_events(&mut events);
        }

        events
    }

    fn ensure_started(&mut self, response: &Value, events: &mut Vec<SseEvent>) {
        if self.started {
            return;
        }

        self.model = response["model"].as_str().unwrap_or("unknown").to_string();
        if let Some(id) = response["id"].as_str() {
            self.message_id = id.replace("resp_", "msg_");
        }
        self.set_usage(response);

        events.push(SseEvent {
            event: "message_start".to_string(),
            data: json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": self.model,
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": responses_usage_json(
                        self.input_tokens,
                        0,
                        self.cache_creation_input_tokens,
                        self.cache_read_input_tokens,
                    )
                }
            }),
        });
        self.started = true;
    }

    fn handle_output_item_added(&mut self, event: &Value, events: &mut Vec<SseEvent>) {
        let output_index = event["output_index"].as_u64().unwrap_or(0);
        let item = &event["item"];
        if is_responses_tool_call_type(item["type"].as_str()) {
            self.flush_reasoning_text(events);
            self.saw_function_call = true;
            self.remember_tool_call_metadata(output_index, event);
            self.enqueue_function(
                output_index,
                item["type"].as_str() == Some("custom_tool_call"),
            );
            self.drain_function_queue(events);
        } else if item["type"].as_str() == Some("reasoning") {
            self.begin_reasoning_item(output_index, item, events);
        }
    }

    fn emit_reasoning_stream_text(
        &mut self,
        event_type: &str,
        event: &Value,
        text: &str,
        final_text: bool,
        events: &mut Vec<SseEvent>,
    ) {
        if text.is_empty() {
            return;
        }

        self.flush_reasoning_text(events);
        let key = reasoning_stream_key(event_type, event);
        self.prepare_reasoning_output(key.1, events);
        let previous = self
            .reasoning_delta_buffers
            .get(&key)
            .cloned()
            .unwrap_or_default();
        let delta = if final_text {
            if previous.is_empty() {
                text
            } else {
                text.strip_prefix(&previous).unwrap_or_default()
            }
        } else {
            text
        };
        if delta.is_empty() {
            return;
        }

        if previous.is_empty()
            && key.0
            && matches!(self.open_block, Some(OpenBlock::Thinking(_)))
            && self
                .reasoning_delta_buffers
                .keys()
                .any(|(is_summary, _, _)| *is_summary)
        {
            self.emit_thinking_content("\n", events);
        }
        self.emit_thinking_content(delta, events);

        let buffer = self.reasoning_delta_buffers.entry(key).or_default();
        if final_text {
            *buffer = text.to_string();
        } else {
            buffer.push_str(text);
        }
    }

    fn emit_reasoning_summary_stream_text(
        &mut self,
        event: &Value,
        text: &str,
        final_text: bool,
        events: &mut Vec<SseEvent>,
    ) {
        if text.is_empty() && !final_text {
            return;
        }

        self.flush_reasoning_text(events);
        let key = reasoning_stream_key("response.reasoning_summary_text.delta", event);
        self.prepare_reasoning_output(key.1, events);
        let previous = self
            .reasoning_delta_buffers
            .get(&key)
            .cloned()
            .unwrap_or_default();
        let raw_delta = if final_text {
            if previous.is_empty() {
                text
            } else {
                text.strip_prefix(&previous).unwrap_or_default()
            }
        } else {
            text
        };

        let filter_key = (key.1, key.2);
        let mut delta = {
            let filter = self
                .reasoning_summary_filters
                .entry(filter_key)
                .or_default();
            let mut delta = filter.push(raw_delta);
            if final_text {
                delta.push_str(&filter.finish());
            }
            delta
        };
        if final_text {
            self.reasoning_summary_filters.remove(&filter_key);
        }

        if !text.is_empty() {
            let buffer = self.reasoning_delta_buffers.entry(key).or_default();
            if final_text {
                *buffer = text.to_string();
            } else {
                buffer.push_str(text);
            }
        }

        if delta.is_empty() {
            return;
        }

        if !self.reasoning_summary_emitted.contains(&filter_key)
            && matches!(self.open_block, Some(OpenBlock::Thinking(_)))
            && self
                .reasoning_summary_emitted
                .iter()
                .any(|summary_key| *summary_key != filter_key)
        {
            delta.insert(0, '\n');
        }
        self.emit_thinking_content(&delta, events);
        self.reasoning_summary_emitted.insert(filter_key);
    }

    fn emit_text_delta(
        &mut self,
        output_index: u64,
        content_index: u64,
        text: &str,
        events: &mut Vec<SseEvent>,
    ) {
        if text.is_empty() {
            return;
        }

        let idx = self.ensure_text_block(output_index, content_index, events);
        events.push(content_delta(idx, "text_delta", "text", text));
    }

    fn handle_output_item_done(&mut self, event: &Value, events: &mut Vec<SseEvent>) {
        let output_index = self.tool_output_index(event);
        let item = &event["item"];
        match item["type"].as_str() {
            Some("function_call") => {
                self.saw_function_call = true;
                self.remember_tool_call_metadata(output_index, event);
                self.enqueue_function(output_index, false);
                if let Some(arguments) = item["arguments"].as_str() {
                    self.function_argument_buffers
                        .insert(output_index, arguments.to_string());
                }
                self.function_done.insert(output_index);
                self.drain_function_queue(events);
            }
            Some("custom_tool_call") => {
                self.saw_function_call = true;
                self.remember_tool_call_metadata(output_index, event);
                self.enqueue_function(output_index, true);
                if let Some(input) = item["input"].as_str() {
                    self.custom_tool_input_buffers
                        .insert(output_index, input.to_string());
                }
                self.function_done.insert(output_index);
                self.drain_function_queue(events);
            }
            Some("reasoning") => self.finish_reasoning_item(output_index, item, events),
            Some("web_search_call") => self.emit_web_search_blocks(item, events),
            _ => {}
        }
    }

    fn handle_function_call_arguments_done(&mut self, event: &Value, events: &mut Vec<SseEvent>) {
        let output_index = self.tool_output_index(event);
        self.saw_function_call = true;
        self.remember_tool_call_metadata(output_index, event);
        self.enqueue_function(output_index, false);
        if let Some(arguments) = event["arguments"].as_str() {
            self.function_argument_buffers
                .insert(output_index, arguments.to_string());
        }
        self.function_done.insert(output_index);
        self.drain_function_queue(events);
    }

    fn handle_custom_tool_call_input_delta(&mut self, event: &Value, events: &mut Vec<SseEvent>) {
        let output_index = self.tool_output_index(event);
        let delta = event["delta"].as_str().unwrap_or_default();
        if delta.is_empty() {
            return;
        }

        self.saw_function_call = true;
        self.remember_tool_call_metadata(output_index, event);
        self.enqueue_function(output_index, true);
        self.custom_tool_input_buffers
            .entry(output_index)
            .or_default()
            .push_str(delta);
        self.drain_function_queue(events);
    }

    fn handle_custom_tool_call_input_done(&mut self, event: &Value, events: &mut Vec<SseEvent>) {
        let output_index = self.tool_output_index(event);
        self.saw_function_call = true;
        self.remember_tool_call_metadata(output_index, event);
        self.enqueue_function(output_index, true);
        if let Some(input) = event["input"].as_str() {
            self.custom_tool_input_buffers
                .insert(output_index, input.to_string());
        }
        self.function_done.insert(output_index);
        self.drain_function_queue(events);
    }

    fn remember_tool_call_metadata(&mut self, output_index: u64, event: &Value) {
        let item = &event["item"];
        if let Some(name) = item["name"].as_str().or_else(|| event["name"].as_str()) {
            self.function_names.insert(output_index, name.to_string());
        }
        if let Some(call_id) = item["call_id"]
            .as_str()
            .or_else(|| event["call_id"].as_str())
        {
            self.function_call_ids
                .insert(output_index, call_id.to_string());
        }
        for alias in [
            item["id"].as_str(),
            item["call_id"].as_str(),
            event["item_id"].as_str(),
            event["call_id"].as_str(),
        ]
        .into_iter()
        .flatten()
        {
            self.tool_aliases.insert(alias.to_string(), output_index);
        }
    }

    fn tool_output_index(&self, event: &Value) -> u64 {
        event["output_index"].as_u64().unwrap_or_else(|| {
            [
                event["item_id"].as_str(),
                event["call_id"].as_str(),
                event["item"]["id"].as_str(),
                event["item"]["call_id"].as_str(),
            ]
            .into_iter()
            .flatten()
            .find_map(|alias| self.tool_aliases.get(alias).copied())
            .unwrap_or(0)
        })
    }

    fn enqueue_function(&mut self, output_index: u64, custom: bool) {
        if self.function_completed.contains(&output_index)
            || self.function_queue.contains(&output_index)
        {
            return;
        }
        self.function_queue.push_back(output_index);
        if custom {
            self.function_custom.insert(output_index);
        }
    }

    fn drain_function_queue(&mut self, events: &mut Vec<SseEvent>) {
        loop {
            let Some(&output_index) = self.function_queue.front() else {
                self.active_function = None;
                return;
            };
            let done = self.function_done.contains(&output_index);
            let metadata_ready = self
                .function_names
                .get(&output_index)
                .is_some_and(|name| !name.is_empty());
            if !metadata_ready || !self.function_call_ids.contains_key(&output_index) {
                return;
            }

            if self.active_function != Some(output_index) {
                self.active_function = Some(output_index);
                let synthetic = json!({});
                self.ensure_function_block(output_index, &synthetic, events);
            }
            let Some(&idx) = self.function_blocks.get(&output_index) else {
                return;
            };

            if self.function_custom.contains(&output_index) {
                let input = self
                    .custom_tool_input_buffers
                    .get(&output_index)
                    .cloned()
                    .unwrap_or_default();
                let emitted = self
                    .custom_tool_input_raw_emitted
                    .get(&output_index)
                    .copied()
                    .unwrap_or(0)
                    .min(input.len());
                if let Some(delta) = input.get(emitted..).filter(|delta| !delta.is_empty()) {
                    self.emit_custom_tool_input_delta(output_index, idx, delta, events);
                    self.custom_tool_input_raw_emitted
                        .insert(output_index, input.len());
                }
                if done {
                    self.emit_custom_tool_input_done(output_index, idx, Some(&input), events);
                }
            } else if done {
                self.emit_function_arguments(output_index, idx, None, false, events);
            } else {
                let synthetic = json!({});
                self.emit_parseable_function_arguments(output_index, &synthetic, events);
            }

            if !done {
                return;
            }
            self.close_function_block(output_index, idx, events);
            self.function_queue.pop_front();
            self.function_done.remove(&output_index);
            self.function_custom.remove(&output_index);
            self.custom_tool_input_buffers.remove(&output_index);
            self.custom_tool_input_raw_emitted.remove(&output_index);
            self.function_completed.insert(output_index);
            self.active_function = None;
        }
    }

    fn recover_terminal_tool_calls(&mut self, response: &Value) {
        let Some(output) = response["output"].as_array() else {
            return;
        };
        for (position, item) in output.iter().enumerate() {
            let Some(item_type) = item["type"].as_str() else {
                continue;
            };
            if !is_responses_tool_call_type(Some(item_type)) {
                continue;
            }
            let output_index = item["output_index"].as_u64().unwrap_or(position as u64);
            if self.function_completed.contains(&output_index) {
                continue;
            }
            let event = json!({"output_index": output_index, "item": item});
            self.remember_tool_call_metadata(output_index, &event);
            self.enqueue_function(output_index, item_type == "custom_tool_call");
            if item_type == "custom_tool_call" {
                if let Some(input) = item["input"].as_str() {
                    self.custom_tool_input_buffers
                        .insert(output_index, input.to_string());
                }
            } else if let Some(arguments) = item["arguments"].as_str() {
                self.function_argument_buffers
                    .insert(output_index, arguments.to_string());
            }
            self.function_done.insert(output_index);
        }
    }

    fn recover_terminal_native_items(&mut self, response: &Value, events: &mut Vec<SseEvent>) {
        let Some(output) = response["output"].as_array() else {
            return;
        };
        for (position, item) in output.iter().enumerate() {
            let output_index = item["output_index"].as_u64().unwrap_or(position as u64);
            match item["type"].as_str() {
                Some("reasoning") if !self.reasoning_completed.contains(&output_index) => {
                    self.finish_reasoning_item(output_index, item, events);
                }
                Some("web_search_call") => self.emit_web_search_blocks(item, events),
                _ => {}
            }
        }
    }

    fn replay_deferred_events(&mut self, events: &mut Vec<SseEvent>) {
        if !self.function_queue.is_empty() || self.deferred_events.is_empty() {
            return;
        }
        self.deferred_bytes = 0;
        let deferred = std::mem::take(&mut self.deferred_events);
        for event in deferred {
            events.extend(self.process_event(&event));
        }
    }

    fn emit_parseable_function_arguments(
        &mut self,
        output_index: u64,
        event: &Value,
        events: &mut Vec<SseEvent>,
    ) {
        let Some(arguments) = self.function_argument_buffers.get(&output_index) else {
            return;
        };
        if serde_json::from_str::<Value>(arguments).is_err() {
            return;
        }
        let idx = self.ensure_function_block(output_index, event, events);
        self.emit_function_arguments(output_index, idx, None, true, events);
    }

    fn emit_custom_tool_input_delta(
        &mut self,
        output_index: u64,
        idx: u32,
        delta: &str,
        events: &mut Vec<SseEvent>,
    ) {
        if self.custom_tool_input_open.insert(output_index) {
            let prefix = "{\"input\":\"";
            Self::push_function_arguments_delta(idx, prefix, events);
        }
        self.custom_tool_input_emitted.insert(output_index);
        Self::push_function_arguments_delta(idx, &json_string_fragment(delta), events);
    }

    fn emit_custom_tool_input_done(
        &mut self,
        output_index: u64,
        idx: u32,
        input: Option<&str>,
        events: &mut Vec<SseEvent>,
    ) {
        if self.close_custom_tool_input_if_open(output_index, idx, events) {
            return;
        }
        if self.custom_tool_input_emitted.contains(&output_index) {
            return;
        }
        let Some(input) = input else {
            return;
        };
        let arguments = json!({"input":input}).to_string();
        Self::push_function_arguments_delta(idx, &arguments, events);
        self.custom_tool_input_emitted.insert(output_index);
    }

    fn close_custom_tool_input_if_open(
        &mut self,
        output_index: u64,
        idx: u32,
        events: &mut Vec<SseEvent>,
    ) -> bool {
        if !self.custom_tool_input_open.remove(&output_index) {
            return false;
        }
        let suffix = "\"}";
        Self::push_function_arguments_delta(idx, suffix, events);
        self.custom_tool_input_emitted.insert(output_index);
        true
    }

    fn emit_function_arguments(
        &mut self,
        output_index: u64,
        idx: u32,
        final_arguments: Option<&str>,
        require_valid_json: bool,
        events: &mut Vec<SseEvent>,
    ) {
        let Some(arguments) = final_arguments
            .filter(|arguments| !arguments.is_empty())
            .or_else(|| {
                self.function_argument_buffers
                    .get(&output_index)
                    .map(String::as_str)
            })
        else {
            return;
        };
        if arguments.is_empty() {
            return;
        }

        if require_valid_json && serde_json::from_str::<Value>(arguments).is_err() {
            return;
        }

        let previous = self
            .function_argument_emitted
            .get(&output_index)
            .map(String::as_str)
            .unwrap_or("");
        if arguments == previous {
            return;
        }
        if let Some(delta) = arguments.strip_prefix(previous) {
            Self::push_function_arguments_delta(idx, delta, events);
            self.function_argument_emitted
                .insert(output_index, arguments.to_owned());
        } else if previous.is_empty() {
            Self::push_function_arguments_delta(idx, arguments, events);
            self.function_argument_emitted
                .insert(output_index, arguments.to_owned());
        }
    }

    fn push_function_arguments_delta(idx: u32, arguments: &str, events: &mut Vec<SseEvent>) {
        events.push(SseEvent {
            event: "content_block_delta".to_string(),
            data: json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": {"type": "input_json_delta", "partial_json": arguments}
            }),
        });
    }

    fn emit_text_stream(
        &mut self,
        output_index: u64,
        content_index: u64,
        text: &str,
        events: &mut Vec<SseEvent>,
    ) {
        let key = (output_index, content_index);
        if self.reasoning_text_key != Some(key) {
            self.flush_reasoning_text(events);
            self.reasoning_text_key = Some(key);
        }
        for segment in self.reasoning_text.push(text) {
            self.emit_text_segment(key, segment, events);
        }
    }

    fn flush_reasoning_text(&mut self, events: &mut Vec<SseEvent>) {
        let key = self.reasoning_text_key.take();
        for segment in self.reasoning_text.finish() {
            if let Some(key) = key {
                self.emit_text_segment(key, segment, events);
            } else if let TextSegment::Reasoning(thinking) = segment {
                self.emit_thinking_content(&thinking, events);
            }
        }
    }

    fn emit_text_segment(
        &mut self,
        (output_index, content_index): (u64, u64),
        segment: TextSegment,
        events: &mut Vec<SseEvent>,
    ) {
        match segment {
            TextSegment::Text(text) => {
                self.emit_text_delta(output_index, content_index, &text, events);
            }
            TextSegment::Reasoning(thinking) => {
                self.emit_thinking_content(&thinking, events);
            }
        }
    }

    fn emit_thinking_content(&mut self, thinking: &str, events: &mut Vec<SseEvent>) {
        if thinking.is_empty() {
            return;
        }
        let idx = self.ensure_thinking_block(events);
        events.push(content_delta(idx, "thinking_delta", "thinking", thinking));
    }

    fn begin_reasoning_item(
        &mut self,
        output_index: u64,
        item: &Value,
        events: &mut Vec<SseEvent>,
    ) {
        self.prepare_reasoning_output(output_index, events);
        if let Some(signature) = item["encrypted_content"]
            .as_str()
            .filter(|signature| is_gpt_signature(signature))
        {
            self.reasoning_signatures
                .insert(output_index, signature.to_string());
        }
    }

    fn prepare_reasoning_output(&mut self, output_index: u64, events: &mut Vec<SseEvent>) {
        if self.current_reasoning_output == Some(output_index) {
            return;
        }
        if matches!(self.open_block, Some(OpenBlock::Thinking(_))) {
            self.close_open_block(events);
        }
        self.current_reasoning_output = Some(output_index);
    }

    fn finish_reasoning_item(
        &mut self,
        output_index: u64,
        item: &Value,
        events: &mut Vec<SseEvent>,
    ) {
        self.prepare_reasoning_output(output_index, events);
        if let Some(signature) = item["encrypted_content"]
            .as_str()
            .filter(|signature| is_gpt_signature(signature))
        {
            self.reasoning_signatures
                .insert(output_index, signature.to_string());
        }

        // Finish a partial reasoning part from the authoritative snapshot.
        // The stream helpers compare the prefix and emit only the remainder.
        let streamed = [false, true].into_iter().find(|is_summary| {
            self.reasoning_delta_buffers
                .keys()
                .any(|(summary, idx, _)| summary == is_summary && *idx == output_index)
        });
        if let Some(summary) = streamed {
            let field = if summary { "summary" } else { "content" };
            for (n, part) in item[field].as_array().into_iter().flatten().enumerate() {
                let Some(text) = part["text"].as_str() else {
                    continue;
                };
                let key = json!({"output_index":output_index,"content_index":n,"summary_index":n});
                if summary {
                    self.emit_reasoning_summary_stream_text(&key, text, true, events)
                } else {
                    self.emit_reasoning_stream_text(
                        "response.reasoning_text.done",
                        &key,
                        text,
                        true,
                        events,
                    )
                }
            }
        } else {
            self.emit_thinking_content(&reasoning_item_text(item), events);
        }
        if let Some(signature) = self.reasoning_signatures.remove(&output_index) {
            let idx = self.ensure_thinking_block(events);
            events.push(content_delta(
                idx,
                "signature_delta",
                "signature",
                &signature,
            ));
        }
        if matches!(self.open_block, Some(OpenBlock::Thinking(_))) {
            self.close_open_block(events);
        }
        self.reasoning_completed.insert(output_index);
        self.current_reasoning_output = None;
    }

    fn emit_web_search_blocks(&mut self, item: &Value, events: &mut Vec<SseEvent>) {
        self.close_open_block(events);
        let Some(id) = item["id"].as_str().or_else(|| item["call_id"].as_str()) else {
            return;
        };
        if !self.web_search_completed.insert(id.to_string()) {
            return;
        }
        let query = item["action"]["query"]
            .as_str()
            .or_else(|| item["query"].as_str())
            .unwrap_or_default();
        let idx = self.next_block_index;
        self.next_block_index += 1;
        events.push(SseEvent {
            event: "content_block_start".to_string(),
            data: json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": {
                    "type": "server_tool_use",
                    "id": id,
                    "name": "web_search",
                    "input": {}
                }
            }),
        });
        if !query.is_empty() {
            events.push(content_delta(
                idx,
                "input_json_delta",
                "partial_json",
                &json!({"query": query}).to_string(),
            ));
        }
        events.push(block_stop(idx));

        let content = web_search_result_content(item);
        let idx = self.next_block_index;
        self.next_block_index += 1;
        events.push(SseEvent {
            event: "content_block_start".to_string(),
            data: json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": {
                    "type": "web_search_tool_result",
                    "tool_use_id": id,
                    "content": content
                }
            }),
        });
        events.push(block_stop(idx));
    }

    fn ensure_text_block(
        &mut self,
        output_index: u64,
        content_index: u64,
        events: &mut Vec<SseEvent>,
    ) -> u32 {
        if let Some(&idx) = self.output_blocks.get(&(output_index, content_index)) {
            if self.open_block != Some(OpenBlock::Text(idx)) {
                self.close_open_block(events);
                self.open_block = Some(OpenBlock::Text(idx));
            }
            return idx;
        }

        self.close_open_block(events);
        let idx = self.next_block_index;
        self.next_block_index += 1;
        self.output_blocks
            .insert((output_index, content_index), idx);
        self.open_block = Some(OpenBlock::Text(idx));
        events.push(SseEvent {
            event: "content_block_start".to_string(),
            data: json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": {"type": "text", "text": ""}
            }),
        });
        idx
    }

    fn ensure_thinking_block(&mut self, events: &mut Vec<SseEvent>) -> u32 {
        if let Some(OpenBlock::Thinking(idx)) = self.open_block {
            return idx;
        }

        self.close_open_block(events);
        let idx = self.next_block_index;
        self.next_block_index += 1;
        self.open_block = Some(OpenBlock::Thinking(idx));
        events.push(SseEvent {
            event: "content_block_start".to_string(),
            data: json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": {"type": "thinking", "thinking": ""}
            }),
        });
        idx
    }

    fn ensure_function_block(
        &mut self,
        output_index: u64,
        event: &Value,
        events: &mut Vec<SseEvent>,
    ) -> u32 {
        if let Some(&idx) = self.function_blocks.get(&output_index) {
            return idx;
        }

        self.flush_reasoning_text(events);
        self.close_open_block(events);
        let item = &event["item"];
        let idx = self.next_block_index;
        self.next_block_index += 1;
        self.function_blocks.insert(output_index, idx);
        let call_id = item["call_id"]
            .as_str()
            .or_else(|| event["call_id"].as_str())
            .map(str::to_string)
            .or_else(|| self.function_call_ids.get(&output_index).cloned())
            .expect("only identified calls enter the projection");
        let name = item["name"]
            .as_str()
            .or_else(|| event["name"].as_str())
            .map(str::to_string)
            .or_else(|| self.function_names.get(&output_index).cloned())
            .unwrap_or_default();
        let call_id = self.correlation.anthropic_call_id(&call_id).to_string();
        let name = self.correlation.anthropic_tool_name(&name).to_string();
        events.push(SseEvent {
            event: "content_block_start".to_string(),
            data: json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": {
                    "type": "tool_use",
                    "id": call_id,
                    "name": name,
                    "input": {}
                }
            }),
        });
        idx
    }

    fn close_open_block(&mut self, events: &mut Vec<SseEvent>) {
        if let Some(block) = self.open_block.take() {
            let idx = match block {
                OpenBlock::Text(idx) => {
                    self.output_blocks.retain(|_, block_idx| *block_idx != idx);
                    idx
                }
                OpenBlock::Thinking(idx) => idx,
            };
            events.push(block_stop(idx));
        }
    }

    fn stop_response(&mut self, response: &Value, events: &mut Vec<SseEvent>) {
        if self.stopped {
            return;
        }
        self.flush_reasoning_text(events);
        self.close_open_block(events);
        self.close_function_blocks(events);
        let reason = response_stop_reason(response, self.saw_function_call);
        self.stop_with_reason(reason, events);
    }

    fn close_function_blocks(&mut self, events: &mut Vec<SseEvent>) {
        let blocks = std::mem::take(&mut self.function_blocks);
        for (output_index, idx) in blocks {
            self.close_custom_tool_input_if_open(output_index, idx, events);
            self.emit_function_arguments(output_index, idx, None, false, events);
            events.push(block_stop(idx));
        }
        self.function_argument_buffers.clear();
        self.function_argument_emitted.clear();
        self.custom_tool_input_open.clear();
        self.custom_tool_input_emitted.clear();
    }

    fn close_function_block(&mut self, output_index: u64, idx: u32, events: &mut Vec<SseEvent>) {
        self.close_custom_tool_input_if_open(output_index, idx, events);
        events.push(block_stop(idx));
        self.function_blocks.remove(&output_index);
        self.function_argument_buffers.remove(&output_index);
        self.function_argument_emitted.remove(&output_index);
        self.custom_tool_input_open.remove(&output_index);
        self.custom_tool_input_emitted.remove(&output_index);
    }

    fn stop_with_reason(&mut self, reason: &str, events: &mut Vec<SseEvent>) {
        if self.stopped {
            return;
        }
        events.push(SseEvent {
            event: "message_delta".to_string(),
            data: json!({
                "type": "message_delta",
                "delta": {"stop_reason": reason, "stop_sequence": null},
                "usage": responses_usage_json(
                    self.input_tokens,
                    self.output_tokens,
                    self.cache_creation_input_tokens,
                    self.cache_read_input_tokens,
                )
            }),
        });
        events.push(SseEvent {
            event: "message_stop".to_string(),
            data: json!({"type": "message_stop"}),
        });
        self.stopped = true;
    }

    fn set_usage(&mut self, response: &Value) {
        if let Some(usage) = response.get("usage") {
            let usage = provider_usage_from_responses_usage(usage);
            self.input_tokens = u64_to_u32_saturating(usage.input_tokens);
            self.output_tokens = u64_to_u32_saturating(usage.output_tokens);
            self.cache_creation_input_tokens =
                u64_to_u32_saturating(usage.cache_creation_input_tokens);
            self.cache_read_input_tokens = u64_to_u32_saturating(usage.cache_read_input_tokens);
        }
    }
}

pub(crate) fn reasoning_item_text(item: &Value) -> String {
    if let Some(text) = item["text"].as_str().filter(|s| !s.is_empty()) {
        return text.to_owned();
    }
    item["content"]
        .as_array()
        .filter(|a| !a.is_empty())
        .or_else(|| item["summary"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| p["text"].as_str())
        .map(strip_blank_reasoning_summary_comment_lines)
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn response_stop_reason(response: &Value, saw_function_call: bool) -> &'static str {
    if response["status"] == "incomplete" {
        return match response["incomplete_details"]["reason"].as_str() {
            Some("content_filter" | "content_policy_violation") => "refusal",
            _ => "max_tokens",
        };
    }
    if let Some(reason) = response["stop_reason"].as_str() {
        return match reason {
            "max_output_tokens" | "max_tokens" | "length" => "max_tokens",
            "tool_use" | "tool_calls" => "tool_use",
            "stop_sequence" => "stop_sequence",
            "content_filter" | "content_policy_violation" | "refusal" => "refusal",
            "error" => "error",
            _ => "end_turn",
        };
    }
    if let Some(reason) = response["incomplete_details"]["reason"].as_str() {
        return match reason {
            "max_output_tokens" | "max_tokens" => "max_tokens",
            "content_filter" | "content_policy_violation" => "refusal",
            _ => "end_turn",
        };
    }

    if response["status"].as_str() == Some("failed") {
        return "error";
    }

    if saw_function_call
        || response["output"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| is_responses_tool_call_type(item["type"].as_str()))
        })
    {
        "tool_use"
    } else {
        "end_turn"
    }
}

fn is_responses_tool_call_type(item_type: Option<&str>) -> bool {
    matches!(item_type, Some("function_call") | Some("custom_tool_call"))
}

fn is_tool_protocol_event(event_type: &str, event: &Value) -> bool {
    match event_type {
        "response.function_call_arguments.delta"
        | "response.function_call_arguments.done"
        | "response.custom_tool_call_input.delta"
        | "response.custom_tool_call_input.done"
        | "response.completed"
        | "response.incomplete"
        | "response.failed" => true,
        "response.output_item.added" | "response.output_item.done" => {
            is_responses_tool_call_type(event["item"]["type"].as_str())
        }
        _ => false,
    }
}

fn json_string_fragment(text: &str) -> String {
    let encoded = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
    encoded
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or_default()
        .to_string()
}

fn reasoning_stream_key(event_type: &str, event: &Value) -> (bool, u64, u64) {
    let is_summary = event_type.contains("reasoning_summary");
    let output_index = event["output_index"].as_u64().unwrap_or(0);
    let text_index = event["summary_index"]
        .as_u64()
        .or_else(|| event["content_index"].as_u64())
        .unwrap_or(0);
    (is_summary, output_index, text_index)
}

fn content_delta(index: u32, delta_type: &str, key: &str, value: &str) -> SseEvent {
    SseEvent {
        event: "content_block_delta".to_string(),
        data: json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": delta_type, key: value}
        }),
    }
}

fn block_stop(index: u32) -> SseEvent {
    SseEvent {
        event: "content_block_stop".to_string(),
        data: json!({"type": "content_block_stop", "index": index}),
    }
}

pub(crate) fn web_search_result_content(item: &Value) -> Vec<Value> {
    item["results"]
        .as_array()
        .or_else(|| item["action"]["sources"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|result| {
            let url = result["url"].as_str()?;
            Some(json!({
                "type": "web_search_result",
                "title": result["title"].as_str().unwrap_or(url),
                "url": url,
                "page_age": result.get("page_age").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect()
}
