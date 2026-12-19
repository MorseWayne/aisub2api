//! Chat -> Messages projection, independent of HTTP and account configuration.
use crate::{
    SseEvent,
    reasoning_markers::{ReasoningTextSplitter, TextSegment},
};
use aisub2api_core::ReasoningMarkerMode;
use serde_json::{Value, json};
/// Parsed OpenAI streaming chunk.
#[derive(Debug)]
struct OpenAiChunk {
    #[allow(dead_code)]
    id: String,
    model: String,
    choices: Vec<OpenAiChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Debug)]
struct OpenAiUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    reasoning_tokens: u32,
}

#[derive(Debug)]
struct OpenAiChoice {
    #[allow(dead_code)]
    index: u64,
    delta: OpenAiDelta,
    finish_reason: Option<String>,
}

#[derive(Debug, Default)]
struct OpenAiDelta {
    #[allow(dead_code)]
    role: Option<String>,
    content: Option<String>,
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<OpenAiToolCall>>,
}

#[derive(Debug, Clone)]
struct OpenAiToolCall {
    id: Option<String>,
    function: OpenAiFunction,
}

#[derive(Debug, Clone)]
struct OpenAiFunction {
    name: Option<String>,
    arguments: String,
}

/// Stateful converter from OpenAI streaming chunks to Anthropic SSE events.
pub struct StreamConverter {
    message_id: String,
    model: String,
    content_blocks: Vec<ContentBlockState>,
    current_text_index: Option<u32>,
    current_thinking_index: Option<u32>,
    reasoning_text: ReasoningTextSplitter,
    started: bool,
    stopped: bool,
    input_tokens: u32,
    output_tokens: u32,
    reasoning_tokens: u32,
}

#[derive(Debug)]
struct ContentBlockState {
    #[allow(dead_code)]
    block_type: String,
    #[allow(dead_code)]
    index: u32,
}

fn block_stop(index: u32) -> SseEvent {
    SseEvent {
        event: "content_block_stop".to_string(),
        data: json!({"type": "content_block_stop", "index": index}),
    }
}

impl Default for StreamConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamConverter {
    pub fn new() -> Self {
        Self::with_marker_mode(ReasoningMarkerMode::Strict)
    }

    pub fn with_marker_mode(marker_mode: ReasoningMarkerMode) -> Self {
        Self {
            message_id: format!("msg_{}", uuid::Uuid::new_v4().to_string().replace('-', "")),
            model: String::new(),
            content_blocks: Vec::new(),
            current_text_index: None,
            current_thinking_index: None,
            reasoning_text: ReasoningTextSplitter::new(marker_mode),
            started: false,
            stopped: false,
            input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
        }
    }

    fn process_chunk(&mut self, chunk: &OpenAiChunk) -> Vec<SseEvent> {
        let mut events = Vec::new();

        // Extract usage if present in this chunk (OpenAI sends it in the final chunk)
        if let Some(ref usage) = chunk.usage {
            self.input_tokens = usage.prompt_tokens;
            self.output_tokens = usage.completion_tokens;
            self.reasoning_tokens = usage.reasoning_tokens;
        }

        if !self.started {
            self.model = chunk.model.clone();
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
                        "usage": {"input_tokens": self.input_tokens, "output_tokens": 0}
                    }
                }),
            });
            self.started = true;
        }

        for choice in &chunk.choices {
            // Handle reasoning/thinking content (DeepSeek-style)
            if let Some(ref reasoning) = choice.delta.reasoning_content
                && !reasoning.is_empty()
            {
                self.flush_reasoning_text(&mut events);
                self.emit_thinking_content(reasoning, &mut events);
            }

            // Handle text content
            if let Some(ref content) = choice.delta.content
                && !content.is_empty()
            {
                self.emit_text_stream_content(content, &mut events);
            }

            // Handle finish_reason
            if let Some(ref reason) = choice.finish_reason {
                self.flush_reasoning_text(&mut events);
                // Close any open blocks
                if self.current_text_index.is_some() {
                    let idx = self.current_text_index.take().unwrap();
                    events.push(SseEvent {
                        event: "content_block_stop".to_string(),
                        data: json!({"type": "content_block_stop", "index": idx}),
                    });
                }
                if self.current_thinking_index.is_some() {
                    let idx = self.current_thinking_index.take().unwrap();
                    events.push(SseEvent {
                        event: "content_block_stop".to_string(),
                        data: json!({"type": "content_block_stop", "index": idx}),
                    });
                }
                // The lifecycle has already associated and validated each call.
                for tc in choice.delta.tool_calls.iter().flatten() {
                    let (Some(id), Some(name)) = (&tc.id, &tc.function.name) else {
                        continue;
                    };
                    let idx = self.content_blocks.len() as u32;
                    self.content_blocks.push(ContentBlockState {
                        block_type: "tool_use".into(),
                        index: idx,
                    });
                    events.push(SseEvent{event:"content_block_start".into(),data:json!({"type":"content_block_start","index":idx,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}})});
                    events.push(SseEvent{event:"content_block_delta".into(),data:json!({"type":"content_block_delta","index":idx,"delta":{"type":"input_json_delta","partial_json":tc.function.arguments}})});
                    events.push(block_stop(idx));
                }
                self.stopped = true;

                let stop_reason = match reason.as_str() {
                    "stop" => "end_turn",
                    "length" => "max_tokens",
                    "content_filter" => "refusal",
                    "tool_calls" => "tool_use",
                    other => other,
                };

                events.push(SseEvent {
                    event: "message_delta".to_string(),
                    data: json!({
                        "type": "message_delta",
                        "delta": {
                            "stop_reason": stop_reason,
                            "stop_sequence": null
                        },
                        "usage": {"output_tokens": self.output_tokens, "input_tokens": self.input_tokens,"reasoning_output_tokens":self.reasoning_tokens}
                    }),
                });

                events.push(SseEvent {
                    event: "message_stop".to_string(),
                    data: json!({"type": "message_stop"}),
                });
            }
        }

        events
    }

    fn emit_text_stream_content(&mut self, content: &str, events: &mut Vec<SseEvent>) {
        for segment in self.reasoning_text.push(content) {
            self.emit_text_segment(segment, events);
        }
    }

    fn flush_reasoning_text(&mut self, events: &mut Vec<SseEvent>) {
        for segment in self.reasoning_text.finish() {
            self.emit_text_segment(segment, events);
        }
    }

    fn emit_text_segment(&mut self, segment: TextSegment, events: &mut Vec<SseEvent>) {
        match segment {
            TextSegment::Text(text) => self.emit_text_content(&text, events),
            TextSegment::Reasoning(thinking) => {
                self.emit_thinking_content(&thinking, events);
            }
        }
    }

    fn emit_text_content(&mut self, content: &str, events: &mut Vec<SseEvent>) {
        if self.current_thinking_index.is_some() {
            let idx = self.current_thinking_index.take().unwrap();
            events.push(block_stop(idx));
        }

        if content.is_empty() {
            return;
        }
        let idx = self.ensure_text_block(events);
        events.push(SseEvent {
            event: "content_block_delta".to_string(),
            data: json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": {"type": "text_delta", "text": content}
            }),
        });
    }

    fn emit_thinking_content(&mut self, thinking: &str, events: &mut Vec<SseEvent>) {
        if thinking.is_empty() {
            return;
        }
        let idx = self.ensure_thinking_block(events);
        events.push(SseEvent {
            event: "content_block_delta".to_string(),
            data: json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": {"type": "thinking_delta", "thinking": thinking}
            }),
        });
    }

    fn ensure_text_block(&mut self, events: &mut Vec<SseEvent>) -> u32 {
        if let Some(idx) = self.current_text_index {
            return idx;
        }
        if let Some(idx) = self.current_thinking_index.take() {
            events.push(block_stop(idx));
        }
        let idx = self.content_blocks.len() as u32;
        self.current_text_index = Some(idx);
        self.content_blocks.push(ContentBlockState {
            block_type: "text".to_string(),
            index: idx,
        });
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
        if let Some(idx) = self.current_thinking_index {
            return idx;
        }
        if let Some(idx) = self.current_text_index.take() {
            events.push(block_stop(idx));
        }
        let idx = self.content_blocks.len() as u32;
        self.current_thinking_index = Some(idx);
        self.content_blocks.push(ContentBlockState {
            block_type: "thinking".to_string(),
            index: idx,
        });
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

    pub fn observe(&mut self, data: &Value) -> Vec<SseEvent> {
        self.process_chunk(&decode(data))
    }
}

fn decode(data: &Value) -> OpenAiChunk {
    let id = data["id"].as_str().unwrap_or("").to_string();
    let model = data["model"].as_str().unwrap_or("").to_string();

    let choices = data["choices"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(|c| {
            let index = c["index"].as_u64().unwrap_or(0);
            let delta = c.get("delta").unwrap_or(&c["message"]);

            let role = delta["role"].as_str().map(|s| s.to_string());
            let content = delta["content"]
                .as_str()
                .or_else(|| delta["refusal"].as_str())
                .map(|s| s.to_string());
            let reasoning_content = delta["reasoning_content"].as_str().map(|s| s.to_string());

            let tool_calls = delta["tool_calls"].as_array().map(|arr| {
                arr.iter()
                    .map(|tc| {
                        let id = tc["id"].as_str().map(|s| s.to_string());
                        let name = tc["function"]["name"].as_str().map(|s| s.to_string());
                        let arguments = tc["function"]["arguments"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();

                        OpenAiToolCall {
                            id,
                            function: OpenAiFunction { name, arguments },
                        }
                    })
                    .collect()
            });

            let finish_reason = c["finish_reason"].as_str().map(|s| s.to_string());

            OpenAiChoice {
                index,
                delta: OpenAiDelta {
                    role,
                    content,
                    reasoning_content,
                    tool_calls,
                },
                finish_reason,
            }
        })
        .collect();

    let usage = data.get("usage").map(|u| OpenAiUsage {
        prompt_tokens: u["prompt_tokens"].as_u64().unwrap_or(0) as u32,
        completion_tokens: u["completion_tokens"].as_u64().unwrap_or(0) as u32,
        reasoning_tokens: u
            .pointer("/completion_tokens_details/reasoning_tokens")
            .or_else(|| u.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
    });

    OpenAiChunk {
        id,
        model,
        choices,
        usage,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn checked_chunk(
        state: &mut crate::lifecycle::Lifecycle,
        converter: &mut StreamConverter,
        data: Value,
    ) -> Vec<SseEvent> {
        let mut frame = crate::Frame::Chat(SseEvent {
            event: "chat.completion.chunk".into(),
            data,
        });
        state
            .accept(&mut frame, crate::Protocol::Messages, 1 << 20)
            .unwrap();
        converter.observe(&frame.event().data)
    }
    fn parse_openai_chunk(text: &str) -> Option<OpenAiChunk> {
        let data: Value = serde_json::from_str(text.strip_prefix("data:")?.trim()).ok()?;
        Some(decode(&data))
    }
    fn convert_non_streaming_response(data: &Value) -> Vec<SseEvent> {
        StreamConverter::new().observe(data)
    }
    fn convert_non_streaming_response_with_marker_mode(
        data: &Value,
        mode: ReasoningMarkerMode,
    ) -> Vec<SseEvent> {
        StreamConverter::with_marker_mode(mode).observe(data)
    }
    fn text_deltas(events: &[SseEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "text_delta")
                    .then(|| event.data["delta"]["text"].as_str())
                    .flatten()
                    .map(ToOwned::to_owned)
            })
            .collect()
    }

    #[test]
    fn test_parse_openai_chunk_text() {
        let text = r#"data: {"id":"chatcmpl-123","object":"chat.completion.chunk","model":"gpt-4","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello"},"finish_reason":null}]}"#;
        let chunk = parse_openai_chunk(text).unwrap();
        assert_eq!(chunk.id, "chatcmpl-123");
        assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("Hello"));
    }

    #[test]
    fn test_parse_openai_chunk_accepts_data_without_space() {
        let text = r#"data:{"id":"chatcmpl-123","object":"chat.completion.chunk","model":"gpt-4","choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#;
        let chunk = parse_openai_chunk(text).unwrap();
        assert_eq!(chunk.id, "chatcmpl-123");
        assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("Hello"));
    }

    #[test]
    fn test_parse_openai_chunk_done() {
        let text = "data: [DONE]";
        assert!(parse_openai_chunk(text).is_none());
    }

    #[test]
    fn community_reasoning_tool_call_and_trailing_text_keep_block_types_and_arguments() {
        // Regression shape reported in claude-code-router#1397. This is a
        // synthetic stream, not a copied user trace.
        let mut converter = StreamConverter::new();
        let mut events = Vec::new();
        let mut lifecycle = crate::lifecycle::Lifecycle::default();
        for (delta, finish_reason) in [
            (json!({"reasoning_content":"check the command"}), None),
            (
                json!({"tool_calls":[{"index":0,"id":"call_local","function":{"name":"Bash","arguments":"{\"command\":\""}}]}),
                None,
            ),
            (
                json!({"tool_calls":[{"index":0,"function":{"arguments":"printf ok\"}"}}]}),
                None,
            ),
            (json!({"content":"\n"}), None),
            (json!({}), Some("tool_calls")),
        ] {
            let value = json!({"id":"local-fixture","model":"local-reasoning-model","choices":[{"index":0,"delta":delta,"finish_reason":finish_reason}]});
            events.extend(checked_chunk(&mut lifecycle, &mut converter, value));
        }
        let mut open = std::collections::HashMap::new();
        let mut tool_arguments = String::new();
        let mut tool_starts = 0;
        for event in &events {
            let index = event.data["index"].as_u64().unwrap_or_default();
            match event.data["type"].as_str() {
                Some("content_block_start") => {
                    let kind = event.data["content_block"]["type"].as_str().unwrap();
                    assert!(open.insert(index, kind).is_none());
                    if kind == "tool_use" {
                        tool_starts += 1;
                        assert_eq!(event.data["content_block"]["name"], "Bash");
                    }
                }
                Some("content_block_delta") => {
                    let expected = match event.data["delta"]["type"].as_str().unwrap() {
                        "text_delta" => "text",
                        "thinking_delta" => "thinking",
                        "input_json_delta" => {
                            tool_arguments
                                .push_str(event.data["delta"]["partial_json"].as_str().unwrap());
                            "tool_use"
                        }
                        other => panic!("unexpected delta {other}"),
                    };
                    assert_eq!(open.get(&index), Some(&expected));
                }
                Some("content_block_stop") => {
                    assert!(open.remove(&index).is_some());
                }
                _ => {}
            }
        }
        assert!(open.is_empty());
        assert_eq!(tool_starts, 1);
        assert_eq!(
            serde_json::from_str::<Value>(&tool_arguments).unwrap(),
            json!({"command":"printf ok"})
        );
        assert!(
            events
                .iter()
                .any(|event| event.data["delta"]["stop_reason"] == "tool_use")
        );
    }

    #[test]
    fn test_stream_converter_text() {
        let mut converter = StreamConverter::new();

        let chunk = OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: Some("assistant".to_string()),
                    content: None,
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };
        let events = converter.process_chunk(&chunk);
        assert_eq!(events.len(), 1); // message_start
        assert_eq!(events[0].event, "message_start");

        let chunk2 = OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: None,
                    content: Some("Hello world".to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };
        let events = converter.process_chunk(&chunk2);
        assert_eq!(events.len(), 2); // content_block_start + content_block_delta
        assert_eq!(events[0].event, "content_block_start");
        assert_eq!(events[1].event, "content_block_delta");
    }

    #[test]
    fn test_stream_converter_maps_tagged_thinking_content() {
        let mut converter = StreamConverter::with_marker_mode(ReasoningMarkerMode::LegacyTags);
        converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: Some("assistant".to_string()),
                    content: None,
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });

        let events = converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: None,
                    content: Some("hello [thinking]plan[/thinking] world".to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });

        assert_eq!(
            text_and_thinking_deltas(&events),
            vec![
                ("text_delta".to_string(), "hello ".to_string()),
                ("thinking_delta".to_string(), "plan".to_string()),
                ("text_delta".to_string(), " world".to_string()),
            ]
        );
        assert!(!text_deltas(&events).join("").contains("plan"));
    }

    #[test]
    fn test_stream_converter_preserves_tagged_text_by_default() {
        let mut converter = StreamConverter::new();
        converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: Some("assistant".to_string()),
                    content: None,
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });

        let events = converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: None,
                    content: Some("use `<thinking>...</thinking>` here".to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });

        assert_eq!(
            text_deltas(&events),
            vec!["use `<thinking>...</thinking>` here"]
        );
        assert!(
            text_and_thinking_deltas(&events)
                .iter()
                .all(|(kind, _)| kind == "text_delta")
        );
    }

    #[test]
    fn test_stream_converter_drops_unclosed_thinking_marker_in_text() {
        let mut converter = StreamConverter::with_marker_mode(ReasoningMarkerMode::LegacyTags);
        converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: Some("assistant".to_string()),
                    content: None,
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });

        let events = converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: None,
                    content: Some("visible [thinking]secret".to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });

        assert_eq!(text_deltas(&events), vec!["visible "]);
        assert!(!text_deltas(&events).join("").contains("secret"));
    }

    #[test]
    fn test_stream_converter_sanitizes_split_thinking_markers_in_text() {
        let mut converter = StreamConverter::with_marker_mode(ReasoningMarkerMode::SanitizeOnly);
        converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: Some("assistant".to_string()),
                    content: None,
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });

        let mut events = Vec::new();
        for content in ["hello [think", "ing]secret", "[/think", "ing] world"] {
            events.extend(converter.process_chunk(&OpenAiChunk {
                id: "test".to_string(),
                model: "gpt-4".to_string(),
                choices: vec![OpenAiChoice {
                    index: 0,
                    delta: OpenAiDelta {
                        role: None,
                        content: Some(content.to_string()),
                        reasoning_content: None,
                        tool_calls: None,
                    },
                    finish_reason: None,
                }],
                usage: None,
            }));
        }

        assert_eq!(text_deltas(&events), vec!["hello ", " world"]);
        assert!(!text_deltas(&events).join("").contains("secret"));
    }

    #[test]
    fn test_stream_converter_thinking() {
        let mut converter = StreamConverter::new();

        let chunk = OpenAiChunk {
            id: "test".to_string(),
            model: "deepseek-r1".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: Some("assistant".to_string()),
                    content: None,
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };
        converter.process_chunk(&chunk);

        let chunk2 = OpenAiChunk {
            id: "test".to_string(),
            model: "deepseek-r1".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: None,
                    content: None,
                    reasoning_content: Some("Let me think...".to_string()),
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };
        let events = converter.process_chunk(&chunk2);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "content_block_start");
        assert_eq!(events[1].event, "content_block_delta");
    }

    #[test]
    fn test_stream_converter_maps_split_tagged_thinking_content() {
        let mut converter = StreamConverter::with_marker_mode(ReasoningMarkerMode::LegacyTags);
        converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: Some("assistant".to_string()),
                    content: None,
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });

        let mut events = converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: None,
                    content: Some("hello [thin".to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        });
        events.extend(converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: None,
                    content: Some("king]plan[/thin".to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        }));
        events.extend(converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: None,
                    content: Some("king] world".to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        }));

        let deltas = text_and_thinking_deltas(&events);
        assert_eq!(
            deltas,
            vec![
                ("text_delta".to_string(), "hello ".to_string()),
                ("thinking_delta".to_string(), "plan".to_string()),
                ("text_delta".to_string(), " world".to_string()),
            ]
        );
    }

    #[test]
    fn test_stream_converter_preserves_split_read_arguments() {
        let path = temp_read_fixture(1_113);
        let file_path_json = serde_json::to_string(path.to_string_lossy().as_ref()).unwrap();
        let mut converter = StreamConverter::new();
        let mut life = crate::lifecycle::Lifecycle::default();
        let first = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"Read","arguments":format!("{{\"file_path\":{file_path_json},\"offset\":")}}]}}]});
        let events = checked_chunk(&mut life, &mut converter, first);
        assert!(
            events
                .iter()
                .all(|e| e.data["delta"]["type"] != "input_json_delta")
        );
        let second = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"5206854,\"limit\":5}"}}]},"finish_reason":"tool_calls"}]});
        let events = checked_chunk(&mut life, &mut converter, second);
        let arguments = events
            .iter()
            .find_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "input_json_delta")
                    .then(|| event.data["delta"]["partial_json"].as_str())
                    .flatten()
            })
            .expect("tool arguments");
        let input: Value = serde_json::from_str(arguments).expect("valid arguments");
        assert_eq!(input["offset"], 5206854);
        assert_eq!(input["limit"], 5);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_stream_converter_does_not_finish_twice_after_finish_reason() {
        let mut converter = StreamConverter::new();
        let events = converter.process_chunk(&OpenAiChunk {
            id: "test".to_string(),
            model: "gpt-4.1".to_string(),
            choices: vec![OpenAiChoice {
                index: 0,
                delta: OpenAiDelta {
                    role: Some("assistant".to_string()),
                    content: Some("Done".to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(OpenAiUsage {
                prompt_tokens: 11,
                completion_tokens: 3,
                reasoning_tokens: 0,
            }),
        });

        assert_eq!(
            events
                .iter()
                .filter(|event| event.event == "message_stop")
                .count(),
            1
        );
        assert!(converter.stopped);
    }

    #[test]
    fn test_non_streaming_response_maps_tagged_thinking_content() {
        let events = convert_non_streaming_response_with_marker_mode(
            &json!({
                "model": "gpt-4.1",
                "usage": {"prompt_tokens": 10, "completion_tokens": 2},
                "choices": [{
                    "finish_reason": "stop",
                    "message": {
                        "content": "hello [thinking]plan[/thinking] world"
                    }
                }]
            }),
            ReasoningMarkerMode::LegacyTags,
        );

        assert_eq!(
            text_and_thinking_deltas(&events),
            vec![
                ("text_delta".to_string(), "hello ".to_string()),
                ("thinking_delta".to_string(), "plan".to_string()),
                ("text_delta".to_string(), " world".to_string()),
            ]
        );
        assert!(!text_deltas(&events).join("").contains("plan"));
    }

    #[test]
    fn test_non_streaming_response_drops_unclosed_thinking_marker_in_text() {
        let events = convert_non_streaming_response_with_marker_mode(
            &json!({
                "model": "gpt-4.1",
                "usage": {"prompt_tokens": 10, "completion_tokens": 2},
                "choices": [{
                    "finish_reason": "stop",
                    "message": {
                        "content": "visible [thinking]secret"
                    }
                }]
            }),
            ReasoningMarkerMode::LegacyTags,
        );

        assert_eq!(text_deltas(&events), vec!["visible "]);
        assert!(!text_deltas(&events).join("").contains("secret"));
    }

    #[test]
    fn test_non_streaming_response_preserves_read_arguments() {
        let path = temp_read_fixture(1_113);
        let events = convert_non_streaming_response(&json!({
            "model": "gpt-4.1",
            "usage": {"prompt_tokens": 10, "completion_tokens": 2},
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "tool_calls": [{
                        "id": "call_1",
                        "function": {
                            "name": "Read",
                            "arguments": json!({
                                "file_path": path.to_string_lossy(),
                                "offset": 5_206_854_u64,
                                "limit": 5
                            }).to_string()
                        }
                    }]
                }
            }]
        }));
        let message = crate::aggregate::response_from_events(&events).unwrap();
        let input = &message["content"][0]["input"];
        assert_eq!(input["offset"], 5206854);
        assert_eq!(input["limit"], 5);
        let _ = std::fs::remove_file(path);
    }

    fn text_and_thinking_deltas(events: &[SseEvent]) -> Vec<(String, String)> {
        events
            .iter()
            .filter_map(|event| {
                if event.event != "content_block_delta" {
                    return None;
                }
                let delta = &event.data["delta"];
                match delta["type"].as_str()? {
                    "text_delta" => Some((
                        "text_delta".to_string(),
                        delta["text"].as_str()?.to_string(),
                    )),
                    "thinking_delta" => Some((
                        "thinking_delta".to_string(),
                        delta["thinking"].as_str()?.to_string(),
                    )),
                    _ => None,
                }
            })
            .collect()
    }

    fn temp_read_fixture(lines: usize) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "aisub2api-openai-read-fixture-{}-{}.txt",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let body = (1..=lines)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        std::fs::write(&path, body).expect("write read fixture");
        path
    }
}
