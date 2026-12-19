//! Deadline, cancellation and protocol projection for one logical request.
use crate::provider::EventStream;
use crate::provider::ProviderError;
use aisub2api_protocol::{
    Frame, Protocol,
    lifecycle::{Lifecycle, Outcome},
    responses::ResponsesStreamConverter,
};
use futures::StreamExt;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::{Instant, sleep_until};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub marker_mode: aisub2api_core::ReasoningMarkerMode,
    pub heartbeat_interval: Duration,
    pub idle_timeout: Duration,
    pub overall_timeout: Duration,
    pub tool_use_terminal_timeout: Duration,
    pub max_non_stream_response_bytes: u64,
    pub max_retained_state_bytes: u64,
}

pub struct Failure {
    pub error: ProviderError,
    pub reason: &'static str,
    pub message: String,
}
impl Failure {
    fn new(error: ProviderError, reason: &'static str) -> Self {
        Self {
            message: error.to_string(),
            error,
            reason,
        }
    }
    fn timeout(reason: &'static str, detail: &str) -> Self {
        Self {
            error: ProviderError::Timeout,
            reason,
            message: detail.to_owned(),
        }
    }
}

/// Deadlines persist across heartbeats and slow consumers. The only stream
/// observed for completion is the source stream, before applying projections.
pub struct Execution {
    upstream: EventStream,
    target: Protocol,
    state: Lifecycle,
    limits: Limits,
    idle: Instant,
    overall: Instant,
    tool: Instant,
    responses: Option<Box<ResponsesStreamConverter>>,
    pending: VecDeque<Frame>,
    chat: Option<Box<aisub2api_protocol::chat_to_messages::StreamConverter>>,
    terminal_frames: Vec<Frame>,
    terminal_bytes: u64,
    buffered: bool,
    delivered_bytes: u64,
}
impl Execution {
    pub fn new(upstream: EventStream, target: Protocol, limits: Limits, buffered: bool) -> Self {
        let now = Instant::now();
        Self {
            upstream,
            target,
            state: Default::default(),
            limits,
            idle: now + limits.idle_timeout,
            overall: now + limits.overall_timeout,
            tool: now + limits.tool_use_terminal_timeout,
            responses: None,
            pending: Default::default(),
            chat: None,
            terminal_frames: Vec::new(),
            terminal_bytes: 0,
            buffered,
            delivered_bytes: 0,
        }
    }
    pub fn usage(&self) -> &aisub2api_protocol::ProviderUsageMetadata {
        &self.state.usage
    }
    fn stage_terminal(&mut self, frame: Frame) -> Result<(), Failure> {
        self.terminal_bytes = self
            .terminal_bytes
            .saturating_add(frame.retained_size_bytes().unwrap_or(u64::MAX));
        if self.terminal_bytes > self.limits.max_retained_state_bytes {
            return Err(Failure::new(
                ProviderError::ResponseTooLarge(
                    "pending terminal frames exceed state limit".into(),
                ),
                "response_too_large",
            ));
        }
        self.terminal_frames.push(frame);
        Ok(())
    }
    pub fn tool_pending(&self) -> bool {
        self.state.tool_pending
    }
    pub fn outcome(&self) -> Option<Outcome> {
        self.state.terminal
    }
    pub async fn next_frame(&mut self) -> Result<Option<Frame>, Failure> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                if self.buffered {
                    self.delivered_bytes = self
                        .delivered_bytes
                        .saturating_add(event.retained_size_bytes().unwrap_or(u64::MAX));
                    if self.delivered_bytes > self.limits.max_non_stream_response_bytes {
                        return Err(Failure::new(
                            ProviderError::ResponseTooLarge(
                                "projected response exceeds configured limit".into(),
                            ),
                            "response_too_large",
                        ));
                    }
                }
                return Ok(Some(event));
            }
            if self.state.terminal.is_some() {
                return Ok(None);
            }
            let next = tokio::select! {
                biased;
                _=sleep_until(self.overall)=>return Err(Failure::timeout("stream_overall_timeout","upstream stream exceeded overall timeout")),
                _=sleep_until(self.idle)=>return Err(Failure::timeout("stream_idle_timeout","upstream stream idle timeout")),
                _=sleep_until(self.tool),if self.state.tool_pending=>return Err(Failure::timeout("tool_use_terminal_timeout","tool_use stream did not reach message_stop within timeout")),
                next=self.upstream.next()=>next
            };
            let Some(item) = next else {
                if self.state.tool_pending {
                    return Err(Failure::timeout(
                        "tool_use_missing_terminal_event",
                        "upstream stream ended before tool_use reached message_stop",
                    ));
                }
                if self.state.chat_eof() {
                    self.pending.extend(self.terminal_frames.drain(..));
                    continue;
                }
                return Err(Failure::new(
                    ProviderError::Network("upstream closed without a terminal result".into()),
                    "stream_error",
                ));
            };
            let mut frame = item.map_err(|e| Failure::new(e, "stream_error"))?;
            self.idle = Instant::now() + self.limits.idle_timeout;
            self.tool = Instant::now() + self.limits.tool_use_terminal_timeout;
            // Only projected frames retained by the consumer count towards
            // the buffered limit. The registry bounds its own live state.
            self.state
                .accept(
                    &mut frame,
                    self.target,
                    self.limits.max_retained_state_bytes,
                )
                .map_err(|reason| {
                    if reason.ends_with("budget exceeded") {
                        return Failure::new(
                            ProviderError::ResponseTooLarge(reason.into()),
                            "response_too_large",
                        );
                    }
                    Failure::new(
                        ProviderError::Network(reason.into()),
                        "invalid_upstream_response",
                    )
                })?;
            if self.state.deferred {
                continue;
            }
            if self.buffered {
                // Responses snapshots are reconciled in the registry. Keep
                // only its terminal document for a buffered consumer.
                if matches!(&frame, Frame::Responses(_)) && self.state.terminal.is_none() {
                    continue;
                }
                if self.target == Protocol::Messages
                    && !matches!(&frame, Frame::Messages(_))
                    && matches!(
                        self.state.terminal,
                        Some(Outcome::Completed | Outcome::Incomplete)
                    )
                {
                    let doc = aisub2api_protocol::document::messages(
                        &frame,
                        &self.state.usage,
                        self.limits.marker_mode,
                    )
                    .map_err(|e| {
                        Failure::new(ProviderError::Network(e.into()), "projection_error")
                    })?;
                    self.pending.push_back(doc);
                    continue;
                }
            }
            // The stop reason in message_delta is provisional. Similarly
            // Chat can still fail before its final usage chunk or clean EOF.
            match &frame {
                Frame::Messages(e) if e.event == "message_delta" => {
                    self.stage_terminal(frame)?;
                    continue;
                }
                Frame::Messages(e) if e.event == "message_stop" => {
                    self.pending.extend(self.terminal_frames.drain(..));
                    self.pending.push_back(frame);
                    continue;
                }
                Frame::Chat(e)
                    if self.target == Protocol::Chat
                        && self.state.terminal.is_none()
                        && (!self.terminal_frames.is_empty()
                            || e.data["choices"].as_array().is_some_and(|cs| {
                                cs.iter().any(|c| c["finish_reason"].is_string())
                            })) =>
                {
                    self.stage_terminal(frame)?;
                    continue;
                }
                _ => {}
            }
            if self.target == Protocol::Messages
                && let Frame::Chat(event) = frame
            {
                let projection = self.chat.get_or_insert_with(|| {
                    Box::new(
                        aisub2api_protocol::chat_to_messages::StreamConverter::with_marker_mode(
                            self.limits.marker_mode,
                        ),
                    )
                });
                for event in projection.observe(&event.data) {
                    if self.state.terminal.is_none()
                        && matches!(event.event.as_str(), "message_delta" | "message_stop")
                    {
                        self.stage_terminal(Frame::Messages(event))?;
                    } else {
                        self.pending.push_back(Frame::Messages(event));
                    }
                }
                if let Some(u) = event.data.get("usage").filter(|v| v.is_object()) {
                    for item in self
                        .terminal_frames
                        .iter_mut()
                        .filter_map(|v| {
                            if let Frame::Messages(e) = v {
                                Some(e)
                            } else {
                                None
                            }
                        })
                        .filter(|v| v.event == "message_delta")
                    {
                        item.data["usage"] = serde_json::json!({"input_tokens":u["prompt_tokens"],"output_tokens":u["completion_tokens"],"reasoning_output_tokens":u["completion_tokens_details"]["reasoning_tokens"]});
                    }
                }
                continue;
            }
            if self.target == Protocol::Messages
                && let Frame::Responses(event) = frame
            {
                let projection = self.responses.get_or_insert_with(|| {
                    Box::new(ResponsesStreamConverter::with_marker_mode(
                        self.limits.marker_mode,
                    ))
                });
                self.pending.extend(
                    projection
                        .project(
                            &event.data,
                            self.state.next_output_index(),
                            self.limits.max_retained_state_bytes,
                        )
                        .map_err(|e| {
                            Failure::new(
                                ProviderError::ResponseTooLarge(e.into()),
                                "response_too_large",
                            )
                        })?
                        .into_iter()
                        .map(Frame::Messages),
                );
                if projection.has_conflict() {
                    return Err(Failure::new(
                        ProviderError::Network("conflicting upstream text snapshot".into()),
                        "projection_error",
                    ));
                }
                continue;
            }
            self.pending.push_back(frame);
        }
    }
}

pub async fn verify_probe(stream: EventStream) -> Result<(), ProviderError> {
    let mut state = Lifecycle::default();
    let mut stream = stream;
    while let Some(frame) = stream.next().await {
        state
            .accept(&mut frame?, Protocol::Messages, 1024 * 1024)
            .map_err(|e| ProviderError::Network(e.into()))?;
        if state.terminal.is_some() {
            break;
        }
    }
    if state.terminal.is_none() {
        state.chat_eof();
    }
    match state.terminal {
        Some(Outcome::Completed | Outcome::Incomplete) => Ok(()),
        _ => Err(ProviderError::Network(
            "probe did not return a valid result".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aisub2api_protocol::SseEvent;
    use serde_json::json;

    fn limits() -> Limits {
        Limits {
            marker_mode: Default::default(),
            heartbeat_interval: Duration::from_secs(1),
            idle_timeout: Duration::from_secs(1),
            overall_timeout: Duration::from_secs(2),
            tool_use_terminal_timeout: Duration::from_secs(1),
            max_non_stream_response_bytes: 1024 * 1024,
            max_retained_state_bytes: 1024 * 1024,
        }
    }

    fn source(data: Vec<serde_json::Value>) -> EventStream {
        Box::pin(futures::stream::iter(data.into_iter().map(|data| {
            Ok(Frame::Responses(SseEvent {
                event: data["type"].as_str().unwrap().into(),
                data,
            }))
        })))
    }

    #[tokio::test]
    async fn final_only_function_does_not_start_a_second_watchdog() {
        for buffered in [true, false] {
            for client in [Protocol::Chat, Protocol::Messages] {
                let done = json!({"type":"response.completed","response":{"status":"completed","id":"r",
                    "output":[{"type":"function_call","id":"f","call_id":"call_g","name":"lookup","arguments":"{\"v\":1}"}]}});
                let mut exec = Execution::new(source(vec![done]), client, limits(), buffered);
                let mut frames = vec![];
                while let Some(frame) = exec
                    .next_frame()
                    .await
                    .unwrap_or_else(|e| panic!("{}", e.message))
                {
                    frames.push(frame);
                }
                assert_eq!(exec.outcome(), Some(Outcome::Completed));
                assert!(!exec.tool_pending());
                if client == Protocol::Messages {
                    let events = frames
                        .into_iter()
                        .map(|f| f.event().clone())
                        .collect::<Vec<_>>();
                    if buffered {
                        assert_eq!(events.len(), 1);
                        assert_eq!(events[0].event, "message")
                    } else {
                        assert_eq!(events.last().unwrap().event, "message_stop");
                    }
                    let result =
                        aisub2api_protocol::aggregate::response_from_events(&events).unwrap();
                    assert_eq!(result["content"][0]["id"], "call_g");
                    assert_eq!(result["content"][0]["input"], json!({"v":1}));
                } else {
                    assert_eq!(frames.len(), 1);
                    assert_eq!(
                        frames[0].event().data["response"]["output"][0]["call_id"],
                        "call_g"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn buffered_and_streaming_disconnects_never_manufacture_completion() {
        for buffered in [true, false] {
            let upstream = source(vec![
                json!({"type":"response.output_text.delta","delta":"partial"}),
            ]);
            let mut exec = Execution::new(upstream, Protocol::Chat, limits(), buffered);
            if !buffered {
                assert!(matches!(exec.next_frame().await, Ok(Some(_))));
            }
            assert!(exec.next_frame().await.is_err());
            assert!(exec.outcome().is_none());
        }
    }

    #[tokio::test]
    async fn buffered_document_keeps_item_order_without_simulated_blocks() {
        let events = vec![
            json!({"type":"response.created","response":{"id":"resp_test"}}),
            json!({"type":"response.completed","response":{"id":"resp_test","status":"completed","model":"m","output":[
                {"type":"reasoning","summary":[{"type":"summary_text","text":"thought"}]},
                {"type":"message","content":[{"type":"output_text","text":"text"}]},
                {"type":"custom_tool_call","call_id":"call","name":"custom","input":"raw\ninput"}
            ],"usage":{"input_tokens":9,"output_tokens":2,"input_tokens_details":{"cached_tokens":4}}}}),
        ];
        let mut exec = Execution::new(source(events), Protocol::Messages, limits(), true);
        let doc = exec
            .next_frame()
            .await
            .unwrap_or_else(|e| panic!("{}", e.message))
            .unwrap();
        assert_eq!(doc.event().event, "message");
        let doc = &doc.event().data;
        assert_eq!(doc["content"][0]["thinking"], "thought");
        assert_eq!(doc["content"][1]["text"], "text");
        assert_eq!(doc["content"][2]["input"]["input"], "raw\ninput");
        assert_eq!(doc["usage"]["input_tokens"], 5);
        assert_eq!(doc["usage"]["cache_read_input_tokens"], 4);
        assert_eq!(doc["stop_reason"], "tool_use");
        assert!(matches!(exec.next_frame().await, Ok(None)));
    }
    #[tokio::test]
    async fn live_state_and_buffered_delivery_have_separate_limits() {
        let events = vec![
            json!({"type":"response.output_text.delta","output_index":0,"item_id":"m","delta":"partial"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
        ];
        let mut live = Execution::new(
            source(events.clone()),
            Protocol::Chat,
            Limits {
                max_non_stream_response_bytes: 1,
                ..limits()
            },
            false,
        );
        while live
            .next_frame()
            .await
            .unwrap_or_else(|e| panic!("{}", e.message))
            .is_some()
        {}
        assert_eq!(live.outcome(), Some(Outcome::Completed));
        for (target, buffered) in [(Protocol::Chat, true), (Protocol::Responses, false)] {
            let small = Limits {
                max_non_stream_response_bytes: 1,
                max_retained_state_bytes: 1,
                ..limits()
            };
            let mut exec = Execution::new(source(events.clone()), target, small, buffered);
            assert!(matches!(
                exec.next_frame().await,
                Err(Failure {
                    reason: "response_too_large",
                    ..
                })
            ));
        }
    }

    #[tokio::test]
    async fn provisional_chat_finish_cannot_precede_stream_failure() {
        let event = Frame::Chat(SseEvent {
            event: "chat.completion.chunk".into(),
            data: json!({"choices":[{"index":0,"delta":{"content":"test"},"finish_reason":"stop"}]}),
        });
        for target in [Protocol::Chat, Protocol::Messages] {
            let stream = Box::pin(futures::stream::iter([
                Ok(event.clone()),
                Err(ProviderError::Network("truncated".into())),
            ]));
            let mut e = Execution::new(stream, target, limits(), false);
            loop {
                match e.next_frame().await {
                    Ok(Some(f)) => assert!(!matches!(
                        f.event().event.as_str(),
                        "message_delta" | "message_stop" | "chat.completion.chunk"
                    )),
                    Err(_) => break,
                    Ok(None) => panic!("success without validated stream completion"),
                }
            }
        }
    }

    #[tokio::test]
    async fn cancellation_releases_the_only_reader() {
        let (sender, receiver) = futures::channel::mpsc::channel(1);
        let exec = Execution::new(Box::pin(receiver), Protocol::Chat, limits(), false);
        drop(exec);
        assert!(sender.is_closed());
    }
}
