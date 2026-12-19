use aisub2api_config::settings::ReasoningMarkerMode;
use aisub2api_protocol::SseEvent;
use aisub2api_protocol::messages::*;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};

#[cfg(test)]
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::http::{fmt_reqwest_err, next_upstream_stream_item};
use crate::openai_compat::{
    adaptive_output_effort, default_adaptive_reasoning_effort, supports_reasoning_summary,
    supports_sampling_parameters, thinking_budget_to_reasoning_effort,
};
use crate::provider::{
    ProviderError, ProviderEvent, ProviderRequestObserver, ProviderRequestObserverEvent,
    ProviderRequestObserverEventKind, ProviderStreamMetadata, ProviderUsageMetadata,
};
use crate::sse::{SseDecoder, is_sse_done, parse_sse_json_value};
#[cfg(test)]
use aisub2api_protocol::responses::ResponsesStreamConverter;
use aisub2api_protocol::responses::provider_usage_from_responses_usage;

#[cfg(test)]
use aisub2api_protocol::messages_to_responses::{tool_result_output, tool_result_text};

mod errors;
pub(crate) use errors::{
    responses_error_event, responses_error_headers, responses_error_status,
    terminal_responses_error,
};

#[cfg(test)]
use aisub2api_protocol::correlation::IDENTIFIER_MAX_BYTES as RESPONSES_IDENTIFIER_MAX_BYTES;
pub use aisub2api_protocol::correlation::ResponsesCorrelation;

pub fn native_error(value: &Value) -> Option<ProviderError> {
    matches!(value["type"].as_str(), Some("error" | "response.failed"))
        .then(|| responses_error_event(value))
        .flatten()
}

pub fn native_failure_metadata(value: &Value) -> Option<crate::provider::UpstreamErrorMetadata> {
    if !matches!(value["type"].as_str(), Some("error" | "response.failed")) {
        return None;
    }
    let mut metadata = responses_error_event(value)?.upstream_metadata()?.clone();
    // A native response frame can carry response content alongside its error.
    metadata.body_preview = None;
    Some(metadata)
}

const MAX_MALFORMED_STREAM_PREVIEW_BYTES: usize = 1024;
#[derive(Debug, Clone, Copy, Default)]
pub struct ConversionContext {
    pub supports_reasoning_summary_parameter: Option<bool>,
}

pub fn convert_to_responses(req: &MessagesRequest) -> Result<Value, ProviderError> {
    convert_to_responses_with_context(req, ConversionContext::default())
}

pub fn convert_to_responses_with_context(
    req: &MessagesRequest,
    context: ConversionContext,
) -> Result<Value, ProviderError> {
    aisub2api_protocol::messages_to_responses::convert(
        req,
        convert_reasoning(req, context),
        supports_sampling_parameters(req),
    )
    .map_err(ProviderError::InvalidRequest)
}
fn convert_reasoning(req: &MessagesRequest, context: ConversionContext) -> Option<Value> {
    if let Some(reasoning) = req.extra.get("reasoning") {
        return Some(reasoning_for_model(req, context, reasoning.clone()));
    }
    if let Some(effort) = req.extra.get("reasoning_effort").and_then(Value::as_str) {
        return Some(reasoning_effort_for_context(req, context, effort));
    }
    let thinking = req.thinking.as_ref()?;
    if thinking.r#type.as_deref() == Some("disabled") {
        return Some(json!({"effort": "none"}));
    }
    if let Some(budget_tokens) = thinking.budget_tokens {
        let effort = thinking_budget_to_reasoning_effort(budget_tokens, &req.model);
        return Some(reasoning_effort_for_context(req, context, effort));
    }
    if thinking.r#type.as_deref() == Some("adaptive") {
        let effort = adaptive_output_effort(req)
            .unwrap_or_else(|| default_adaptive_reasoning_effort(&req.model));
        return Some(reasoning_effort_for_context(req, context, effort));
    }
    if thinking.r#type.as_deref() == Some("enabled") {
        return Some(reasoning_effort_for_context(req, context, "medium"));
    }
    None
}

fn reasoning_effort_for_context(
    req: &MessagesRequest,
    context: ConversionContext,
    effort: &str,
) -> Value {
    reasoning_effort_for_model(req, context, effort)
}

fn reasoning_effort_for_model(
    req: &MessagesRequest,
    context: ConversionContext,
    effort: &str,
) -> Value {
    if effort == "none" {
        return json!({"effort": "none"});
    }

    let reasoning = json!({"effort": effort, "summary": "detailed"});
    reasoning_for_model(req, context, reasoning)
}

fn reasoning_for_model(
    req: &MessagesRequest,
    context: ConversionContext,
    mut reasoning: Value,
) -> Value {
    let supports_reasoning_summary_parameter = context
        .supports_reasoning_summary_parameter
        .unwrap_or_else(|| supports_reasoning_summary(&req.model));
    if !supports_reasoning_summary_parameter && let Some(object) = reasoning.as_object_mut() {
        object.remove("summary");
    }
    reasoning
}

#[cfg(test)]
pub fn stream_responses_response(
    response: reqwest::Response,
) -> BoxStream<'static, Result<SseEvent, ProviderError>> {
    Box::pin({
        let mut projection = ResponsesStreamConverter::new();
        stream_responses_response_with_observer(response, |_| {}).flat_map(move |result| {
            let events = match result {
                Ok(event) => projection
                    .process_event(&event.event().data)
                    .into_iter()
                    .map(Ok)
                    .collect(),
                Err(error) => vec![Err(error)],
            };
            futures::stream::iter(events)
        })
    })
}

#[cfg(test)]
pub fn stream_responses_response_with_context_and_provider_observer(
    response: reqwest::Response,
    marker_mode: ReasoningMarkerMode,
    correlation: ResponsesCorrelation,
    observer: Option<ProviderRequestObserver>,
    max_sse_frame_bytes: u64,
) -> BoxStream<'static, Result<ProviderEvent, ProviderError>> {
    stream_responses_response_with_context_and_observer(
        response,
        marker_mode,
        correlation,
        max_sse_frame_bytes,
        move |event| notify_stream_metadata(observer.as_ref(), event),
    )
}

#[cfg(test)]
pub fn stream_responses_response_with_observer<F>(
    response: reqwest::Response,
    on_event: F,
) -> BoxStream<'static, Result<ProviderEvent, ProviderError>>
where
    F: Fn(&Value) + Send + Sync + 'static,
{
    stream_responses_response_with_marker_mode_and_observer(
        response,
        ReasoningMarkerMode::Strict,
        on_event,
    )
}

#[cfg(test)]
pub fn stream_responses_response_with_marker_mode_and_observer<F>(
    response: reqwest::Response,
    marker_mode: ReasoningMarkerMode,
    on_event: F,
) -> BoxStream<'static, Result<ProviderEvent, ProviderError>>
where
    F: Fn(&Value) + Send + Sync + 'static,
{
    stream_responses_response_with_context_and_observer(
        response,
        marker_mode,
        ResponsesCorrelation::default(),
        1024 * 1024,
        on_event,
    )
}

pub fn stream_responses_response_with_context_and_observer<F>(
    response: reqwest::Response,
    marker_mode: ReasoningMarkerMode,
    correlation: ResponsesCorrelation,
    max_sse_frame_bytes: u64,
    on_event: F,
) -> BoxStream<'static, Result<ProviderEvent, ProviderError>>
where
    F: Fn(&Value) + Send + Sync + 'static,
{
    stream_responses_response_with_context_and_error_policy(
        response,
        marker_mode,
        correlation,
        max_sse_frame_bytes,
        false,
        on_event,
    )
}

/// Preserve Responses terminal failure events for a matching downstream
/// instead of reducing them to the provider-neutral error taxonomy.
#[cfg(test)]
pub fn stream_native_responses_response_with_provider_observer(
    response: reqwest::Response,
    observer: Option<ProviderRequestObserver>,
    max_sse_frame_bytes: u64,
) -> BoxStream<'static, Result<ProviderEvent, ProviderError>> {
    stream_native_responses_response(response, max_sse_frame_bytes, move |event| {
        notify_stream_metadata(observer.as_ref(), event)
    })
}

pub(crate) fn stream_native_responses_response(
    response: reqwest::Response,
    max_sse_frame_bytes: u64,
    on_event: impl Fn(&Value) + Send + Sync + 'static,
) -> BoxStream<'static, Result<ProviderEvent, ProviderError>> {
    stream_responses_response_with_context_and_error_policy(
        response,
        ReasoningMarkerMode::Strict,
        ResponsesCorrelation::default(),
        max_sse_frame_bytes,
        true,
        on_event,
    )
}

fn stream_responses_response_with_context_and_error_policy<F>(
    response: reqwest::Response,
    _marker_mode: ReasoningMarkerMode,
    correlation: ResponsesCorrelation,
    max_sse_frame_bytes: u64,
    preserve_failed_events: bool,
    on_event: F,
) -> BoxStream<'static, Result<ProviderEvent, ProviderError>>
where
    F: Fn(&Value) + Send + Sync + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<ProviderEvent, ProviderError>>(64);
    let status = response.status().as_u16();
    let chunked = response.version() == reqwest::Version::HTTP_11
        && response
            .headers()
            .get(reqwest::header::TRANSFER_ENCODING)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"chunked"));
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown")
        .to_string();
    let on_event = Arc::new(on_event);

    tokio::spawn(async move {
        let mut started = false;
        let mut decoder = SseDecoder::new(max_sse_frame_bytes);
        let mut byte_stream = response.bytes_stream();
        let mut preview = Vec::new();

        'frames: loop {
            let next = tokio::select! {
                biased;
                _ = tx.closed() => return,
                next = next_upstream_stream_item(byte_stream.next()) => next,
            };
            let chunk_result = match next {
                Ok(Some(chunk_result)) => chunk_result,
                Ok(None) => break,
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
            };

            match chunk_result {
                Ok(chunk) => {
                    append_stream_preview(&mut preview, &chunk);
                    if let Err(error) = decoder.push(&chunk) {
                        let _ = tx
                            .send(Err(ProviderError::ResponseTooLarge(format!(
                                "SSE frame exceeds configured limit of {} bytes",
                                error.limit
                            ))))
                            .await;
                        return;
                    }
                    while let Some(event) = decoder.next_frame() {
                        if is_sse_done(&event) {
                            let _ = tx.send(Err(missing_terminal())).await;
                            return;
                        }
                        if let Some(value) = parse_sse_json(&event) {
                            on_event(&value);
                            match forward_responses_event(
                                &tx,
                                &mut started,
                                &correlation,
                                value,
                                preserve_failed_events,
                            )
                            .await
                            {
                                Forwarded::More => {}
                                Forwarded::Complete if chunked => {
                                    drop(tx); // EOF is independent of transport cleanup.
                                    drain_chunked_tail(byte_stream).await;
                                    return;
                                }
                                _ => return,
                            }
                        } else if event
                            .lines()
                            .any(|line| line.starts_with("data:") && !line[5..].trim().is_empty())
                        {
                            let _ = tx
                                .send(Err(ProviderError::Network(
                                    "invalid Responses SSE data".into(),
                                )))
                                .await;
                            return;
                        }
                    }
                }
                Err(e) => {
                    match decoder.finish() {
                        Ok(Some(event)) => {
                            if is_sse_done(&event) {
                                break 'frames;
                            } else if let Some(value) = parse_sse_json(&event) {
                                on_event(&value);
                                if forward_responses_event(
                                    &tx,
                                    &mut started,
                                    &correlation,
                                    value,
                                    preserve_failed_events,
                                )
                                .await
                                    != Forwarded::More
                                {
                                    return;
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let _ = tx
                                .send(Err(ProviderError::ResponseTooLarge(format!(
                                    "SSE frame exceeds configured limit of {} bytes",
                                    error.limit
                                ))))
                                .await;
                            return;
                        }
                    }

                    let _ = tx
                        .send(Err(ProviderError::Network(fmt_reqwest_err(&e))))
                        .await;
                    return;
                }
            }
        }

        match decoder.finish() {
            Ok(Some(event)) if !is_sse_done(&event) => {
                if let Some(value) = parse_sse_json(&event) {
                    on_event(&value);
                    if forward_responses_event(
                        &tx,
                        &mut started,
                        &correlation,
                        value,
                        preserve_failed_events,
                    )
                    .await
                        != Forwarded::More
                    {
                        return;
                    }
                }
            }
            Ok(_) => {}
            Err(error) => {
                let _ = tx
                    .send(Err(ProviderError::ResponseTooLarge(format!(
                        "SSE frame exceeds configured limit of {} bytes",
                        error.limit
                    ))))
                    .await;
                return;
            }
        }

        let error = if started {
            missing_terminal()
        } else {
            malformed_responses_stream_error(status, &content_type, &preview)
        };
        let _ = tx.send(Err(error)).await;
    });

    Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
}

#[cfg(test)]
#[path = "responses/cancellation_tests.rs"]
mod cancellation_tests;

pub(crate) fn stream_responses_json_events_with_context_and_observer<F>(
    mut events: mpsc::Receiver<Result<Value, ProviderError>>,
    _marker_mode: ReasoningMarkerMode,
    correlation: ResponsesCorrelation,
    on_event: F,
) -> BoxStream<'static, Result<ProviderEvent, ProviderError>>
where
    F: Fn(&Value) + Send + Sync + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<ProviderEvent, ProviderError>>(64);
    let on_event = Arc::new(on_event);

    tokio::spawn(async move {
        let mut started = false;

        while let Some(event) = events.recv().await {
            let value = match event {
                Ok(value) => value,
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
            };

            on_event(&value);
            if forward_responses_event(&tx, &mut started, &correlation, value, false).await
                != Forwarded::More
            {
                return;
            }
        }
        let _ = tx.send(Err(missing_terminal())).await;
    });

    Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
}

fn parse_sse_json(text: &str) -> Option<Value> {
    parse_sse_json_value(text)
}

fn response_sse_event(data: Value) -> SseEvent {
    let event = data["type"].as_str().unwrap_or_default().to_string();
    SseEvent { event, data }
}

/// Stop at the first read exceeding the [DONE]-sized allowance or the time
/// limit. Nothing after the protocol terminal is interpreted or buffered here.
async fn drain_chunked_tail<B: AsRef<[u8]>, E>(
    mut body: impl futures::Stream<Item = Result<B, E>> + Unpin,
) {
    let _ = tokio::time::timeout(std::time::Duration::from_millis(100), async {
        let mut remaining = b"data: [DONE]\r\n\r\n".len();
        while let Some(Ok(chunk)) = body.next().await {
            if chunk.as_ref().is_empty() {
                break;
            }
            let Some(left) = remaining.checked_sub(chunk.as_ref().len()) else {
                break;
            };
            remaining = left;
        }
    })
    .await;
}

#[derive(PartialEq, Eq)]
enum Forwarded {
    More,
    Complete,
    Stop,
}

async fn forward_responses_event(
    tx: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
    started: &mut bool,
    correlation: &ResponsesCorrelation,
    value: Value,
    preserve_failed_events: bool,
) -> Forwarded {
    let native_failure = preserve_failed_events
        && matches!(
            value["type"].as_str(),
            Some("error" | "response.failed" | "response.incomplete")
        );
    if !native_failure && let Some(error) = responses_error_event(&value) {
        let _ = tx.send(Err(error)).await;
        return Forwarded::Stop;
    }

    *started = true;
    let kind = value["type"].as_str();
    let terminal = matches!(
        kind,
        Some("response.completed" | "response.incomplete" | "response.failed" | "error")
    );
    let complete = kind == Some("response.completed");
    if complete
        && (!value["response"].is_object()
            || value["response"]
                .get("status")
                .is_some_and(|v| v != "completed")
            || !value["response"]["error"].is_null())
    {
        let _ = tx
            .send(Err(ProviderError::Network(
                "inconsistent Responses completion".into(),
            )))
            .await;
        return Forwarded::Stop;
    }
    let native = correlation.restore_owned(value);
    if tx
        .send(Ok(ProviderEvent::Responses(response_sse_event(native))))
        .await
        .is_err()
    {
        return Forwarded::Stop;
    }
    if complete {
        Forwarded::Complete
    } else if terminal {
        Forwarded::Stop
    } else {
        Forwarded::More
    }
}

fn missing_terminal() -> ProviderError {
    ProviderError::Network(
        "upstream Responses API stream ended before a terminal response event".into(),
    )
}

pub(crate) fn notify_stream_metadata(observer: Option<&ProviderRequestObserver>, event: &Value) {
    let Some(observer) = observer else {
        return;
    };
    let response = event.get("response").unwrap_or(event);
    let usage = provider_usage_from_responses_response(response);
    let model = response
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_string);
    let request_id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let stop_reason = response_stop_reason_metadata(response);
    if usage.is_none() && model.is_none() && request_id.is_none() && stop_reason.is_none() {
        return;
    }

    observer(ProviderRequestObserverEvent {
        event: ProviderRequestObserverEventKind::StreamMetadata,
        stream_metadata: Some(ProviderStreamMetadata {
            usage,
            model,
            request_id,
            stop_reason,
        }),
        ..ProviderRequestObserverEvent::default()
    });
}

fn provider_usage_from_responses_response(response: &Value) -> Option<ProviderUsageMetadata> {
    response
        .get("usage")
        .map(provider_usage_from_responses_usage)
}

fn response_stop_reason_metadata(response: &Value) -> Option<String> {
    if let Some(reason) = response["incomplete_details"]["reason"].as_str() {
        return Some(reason.to_string());
    }
    response
        .get("status")
        .and_then(Value::as_str)
        .filter(|status| matches!(*status, "completed" | "incomplete" | "failed"))
        .map(str::to_string)
}

fn append_stream_preview(preview: &mut Vec<u8>, chunk: &[u8]) {
    let remaining = MAX_MALFORMED_STREAM_PREVIEW_BYTES.saturating_sub(preview.len());
    if remaining > 0 {
        preview.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
    }
}

fn malformed_responses_stream_error(
    status: u16,
    content_type: &str,
    preview: &[u8],
) -> ProviderError {
    let mut message = format!(
        "empty or malformed Responses API stream from upstream (content-type: {content_type})"
    );
    let preview = String::from_utf8_lossy(preview);
    let preview = preview.trim();
    if preview.is_empty() {
        message.push_str("; response body was empty");
    } else {
        message.push_str("; response preview: ");
        message.push_str(preview);
    }
    message.push_str("; check for a proxy or gateway intercepting the request");

    ProviderError::UpstreamError {
        status,
        body: message,
    }
}

/// Non-streaming JSON is authoritative and must already be terminal.
pub fn decode_document(
    data: Value,
    correlation: ResponsesCorrelation,
) -> Result<ProviderEvent, ProviderError> {
    let kind = match data["status"].as_str() {
        Some("completed") if data["output"].is_array() && data["error"].is_null() => {
            "response.completed"
        }
        Some("incomplete") => "response.incomplete",
        Some("failed" | "cancelled") => "response.failed",
        _ => {
            return Err(ProviderError::Network(
                "missing or invalid Responses terminal document".into(),
            ));
        }
    };
    let event = json!({"type":kind,"response":data});
    if let Some(err) = responses_error_event(&event) {
        return Err(err);
    }
    Ok(ProviderEvent::Responses(response_sse_event(
        correlation.restore_owned(event),
    )))
}

#[cfg(test)]
fn convert_non_streaming_response(data: &Value) -> Vec<SseEvent> {
    convert_non_streaming_response_with_marker_mode(data, ReasoningMarkerMode::Strict)
}
#[cfg(test)]
fn convert_non_streaming_response_with_marker_mode(
    data: &Value,
    mode: ReasoningMarkerMode,
) -> Vec<SseEvent> {
    ResponsesStreamConverter::with_marker_mode(mode)
        .process_event(&json!({"type":"response.completed","response":data}))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    use base64::Engine as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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

    fn thinking_deltas(events: &[SseEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "thinking_delta")
                    .then(|| event.data["delta"]["thinking"].as_str())
                    .flatten()
                    .map(ToOwned::to_owned)
            })
            .collect()
    }

    fn fixture_sse_values(fixture: &str) -> Vec<Value> {
        fixture.split("\n\n").filter_map(parse_sse_json).collect()
    }

    fn convert_fixture_sse(fixture: &str) -> Vec<SseEvent> {
        let mut converter = ResponsesStreamConverter::new();
        fixture_sse_values(fixture)
            .iter()
            .flat_map(|event| converter.process_event(event))
            .collect()
    }

    fn stop_reason(events: &[SseEvent]) -> String {
        events
            .iter()
            .find(|event| event.event == "message_delta")
            .and_then(|event| event.data["delta"]["stop_reason"].as_str())
            .expect("message_delta stop reason")
            .to_string()
    }

    fn tool_input_delta_json(events: &[SseEvent]) -> Value {
        let arguments = events
            .iter()
            .filter_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "input_json_delta")
                    .then(|| event.data["delta"]["partial_json"].as_str())
                    .flatten()
            })
            .collect::<String>();
        serde_json::from_str(&arguments).expect("valid input_json_delta payload")
    }

    async fn response_from_body(content_type: &str, body: &str) -> reqwest::Response {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let content_type = content_type.to_string();
        let body = body.to_string();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
    }

    async fn response_from_unterminated_chunked_body(
        content_type: &str,
        body: &str,
    ) -> reqwest::Response {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let content_type = content_type.to_string();
        let body = body.to_string();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{body}\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
    }

    #[test]
    fn test_parse_sse_json_accepts_data_without_space() {
        let value = parse_sse_json(r#"data:{"type":"response.output_text.delta"}"#).unwrap();
        assert_eq!(value["type"], "response.output_text.delta");
    }

    #[tokio::test]
    async fn test_stream_response_surfaces_sse_error_event() {
        let body = concat!(
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"too long\"}}\n\n",
        );
        let response = response_from_body("text/event-stream", body).await;
        let mut stream = stream_responses_response(response);

        let error = stream
            .next()
            .await
            .expect("stream should emit error")
            .expect_err("error SSE frame should fail the stream");
        match error.without_upstream_metadata() {
            ProviderError::RequestTooLarge(message) => assert_eq!(message, "too long"),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[tokio::test]
    async fn test_stream_response_surfaces_failed_policy_as_invalid_request() {
        let body = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\",\"model\":\"gpt-5.6-sol\"}}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp-1\",\"status\":\"failed\",\"error\":{\"code\":\"bio_policy\",\"message\":\"biological safety policy\"}}}\n\n",
        );
        let response = response_from_body("text/event-stream", body).await;
        let mut stream = stream_responses_response(response);

        stream
            .next()
            .await
            .expect("created event")
            .expect("created event should start the message");
        let error = stream
            .next()
            .await
            .expect("failed event")
            .expect_err("response.failed should fail the stream");

        match error.without_upstream_metadata() {
            ProviderError::InvalidRequest(message) => {
                assert_eq!(message, "biological safety policy");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[tokio::test]
    async fn native_stream_preserves_response_failed_event() {
        let body = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\",\"model\":\"gpt-5.6-sol\"}}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp-1\",\"status\":\"failed\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"retry in 2s\"}}}\n\n",
        );
        let response = response_from_body("text/event-stream", body).await;
        let mut stream =
            stream_native_responses_response_with_provider_observer(response, None, 1024 * 1024);
        let mut failed = None;

        while let Some(event) = stream.next().await {
            let event = event.expect("native failure must remain a protocol event");
            if let Some(native) = event.response()
                && native.event == "response.failed"
            {
                failed = Some(native.data.clone());
            }
        }

        let failed = failed.expect("response.failed event");
        assert_eq!(failed["response"]["error"]["code"], "rate_limit_exceeded");
        assert_eq!(failed["response"]["error"]["message"], "retry in 2s");
    }

    #[tokio::test]
    async fn native_stream_preserves_error_shape_and_stops_before_completion() {
        for failure in [
            json!({"type":"error", "error":{"code":"policy_capacity_unavailable", "message":"busy", "headers":{"Retry-After":"2"}}}),
            json!({"type":"error", "code":"unknown_provider_code", "message":"failed"}),
        ] {
            let body = format!(
                "data: {failure}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"unexpected\"}}}}\n\n"
            );
            let response = response_from_body("text/event-stream", &body).await;
            let mut stream = stream_native_responses_response_with_provider_observer(
                response,
                None,
                1024 * 1024,
            );
            let event = stream.next().await.unwrap().unwrap();
            let Some(event) = event.response() else {
                panic!("expected native error event");
            };
            assert_eq!(event.data, failure);
            assert!(stream.next().await.is_none());
        }
    }

    #[test]
    fn response_failed_event_classifies_known_error_codes() {
        let cases = [
            ("context_length_exceeded", "request_too_large"),
            ("invalid_prompt", "invalid_request"),
            ("bio_policy", "invalid_request"),
            ("cyber_policy", "invalid_request"),
            ("insufficient_quota", "invalid_request"),
            ("usage_not_included", "invalid_request"),
            ("invalid_audio_format", "invalid_request"),
            ("model_not_found", "model_not_found"),
            ("rate_limit_exceeded", "rate_limited"),
            ("server_error", "overloaded"),
            ("server_is_overloaded", "overloaded"),
            ("policy_capacity_unavailable", "policy_capacity"),
            ("slow_down", "rate_limited"),
        ];

        for (code, expected) in cases {
            let event = json!({
                "type": "response.failed",
                "response": {
                    "status": "failed",
                    "error": {"code": code, "message": "upstream failure"}
                }
            });
            let error = responses_error_event(&event).expect("response.failed error");
            let actual = match error.without_upstream_metadata() {
                ProviderError::RequestTooLarge(_) => "request_too_large",
                ProviderError::InvalidRequest(_) => "invalid_request",
                ProviderError::ModelNotFound(_) => "model_not_found",
                ProviderError::RateLimited { .. } => "rate_limited",
                ProviderError::Overloaded { .. } => "overloaded",
                ProviderError::PolicyCapacityUnavailable { .. } => "policy_capacity",
                other => panic!("unexpected error for {code}: {other}"),
            };
            assert_eq!(actual, expected, "error code {code}");
        }
    }

    #[test]
    fn response_failed_event_preserves_unknown_error_payload() {
        let event = json!({
            "type": "response.failed",
            "response": {
                "status": "failed",
                "error": {"code": "new_failure", "message": "new failure shape"}
            }
        });

        let error = responses_error_event(&event).expect("response.failed error");
        match error.without_upstream_metadata() {
            ProviderError::UpstreamError { status, body } => {
                assert_eq!(*status, 200);
                assert!(body.contains("new_failure"));
                assert!(body.contains("new failure shape"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[tokio::test]
    async fn test_stream_response_reports_malformed_http_200_body() {
        let response =
            response_from_body("text/html", "<html><title>login required</title></html>").await;
        let mut stream = stream_responses_response(response);

        let error = stream
            .next()
            .await
            .expect("malformed stream error")
            .expect_err("malformed HTTP 200 body should not finish empty");

        match error.without_upstream_metadata() {
            ProviderError::UpstreamError { status, body } => {
                assert_eq!(*status, 200);
                assert!(body.contains("empty or malformed Responses API stream"));
                assert!(body.contains("content-type: text/html"));
                assert!(body.contains("login required"));
                assert!(body.contains("check for a proxy or gateway"));
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn test_stream_response_ignores_trailing_chunk_eof_after_completed_event() {
        let body = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        );
        let response = response_from_unterminated_chunked_body("text/event-stream", body).await;
        let mut stream = stream_responses_response(response);
        let mut events = Vec::new();

        while let Some(item) = stream.next().await {
            events.push(item.expect("completed stream should ignore trailing chunk EOF"));
        }

        assert!(events.iter().any(|event| event.event == "message_stop"));
        assert!(
            events
                .iter()
                .any(|event| event.data["delta"]["stop_reason"] == "end_turn")
        );
    }

    #[tokio::test]
    async fn test_stream_response_ignores_chunk_eof_after_undelimited_completed_event() {
        let body = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}",
        );
        let response = response_from_unterminated_chunked_body("text/event-stream", body).await;
        let mut stream = stream_responses_response(response);
        let mut events = Vec::new();

        while let Some(item) = stream.next().await {
            events.push(item.expect("terminal frame should be flushed before chunk EOF"));
        }

        assert!(events.iter().any(|event| event.event == "message_stop"));
        assert!(
            events
                .iter()
                .any(|event| event.data["delta"]["stop_reason"] == "end_turn")
        );
    }

    #[tokio::test]
    async fn test_stream_response_rejects_chunk_eof_after_done_without_terminal() {
        let body = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\n",
            "data: [DONE]\n\n",
        );
        let response = response_from_unterminated_chunked_body("text/event-stream", body).await;
        let results: Vec<_> = stream_responses_response(response).collect().await;
        assert!(matches!(
            results.last(),
            Some(Err(ProviderError::Network(_)))
        ));
        assert!(
            !results
                .iter()
                .any(|r| r.as_ref().is_ok_and(|e| e.event == "message_stop"))
        );
    }
    #[tokio::test]
    async fn legacy_done_is_not_a_terminal_for_unfinished_tools() {
        let body = concat!(
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"name\":\"test\",\"call_id\":\"c\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\"}\n\n",
            "data: [DONE]\n\n"
        );
        let response = response_from_body("text/event-stream", body).await;
        let events: Vec<_> = stream_responses_response(response).collect().await;
        assert!(matches!(
            events.last(),
            Some(Err(ProviderError::Network(_)))
        ));
        assert!(
            !events
                .iter()
                .any(|e| e.as_ref().is_ok_and(|e| e.event == "message_stop"))
        );
    }

    #[tokio::test]
    async fn test_stream_response_errors_on_clean_eof_without_terminal_event() {
        let body = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\n",
        );
        let response = response_from_body("text/event-stream", body).await;
        let mut stream = stream_responses_response(response);
        let mut saw_truncated_error = false;

        while let Some(item) = stream.next().await {
            if let Err(ProviderError::Network(message)) = item
                && message.contains("ended before a terminal response event")
            {
                saw_truncated_error = true;
                break;
            }
        }

        assert!(
            saw_truncated_error,
            "clean EOF before response.completed/failed/incomplete or [DONE] must produce an error"
        );
    }

    #[tokio::test]
    async fn test_stream_response_observer_sees_raw_events() {
        let body = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
            "data: {\"type\":\"codex.rate_limits\",\"plan_type\":\"plus\",\"rate_limits\":{\"primary\":{\"used_percent\":55}}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        );
        let response = response_from_body("text/event-stream", body).await;
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_for_hook = std::sync::Arc::clone(&observed);
        let mut stream = stream_responses_response_with_observer(response, move |event| {
            observed_for_hook
                .lock()
                .unwrap()
                .push(event["type"].clone());
        });

        while let Some(item) = stream.next().await {
            item.expect("stream should convert regular Responses events");
        }

        let observed = observed.lock().unwrap();
        assert!(observed.iter().any(|kind| kind == "codex.rate_limits"));
    }

    #[tokio::test]
    async fn test_stream_response_observer_sees_failed_event_before_error() {
        let body = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\"}}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_1\",\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"failed\"}}}\n\n",
        );
        let response = response_from_body("text/event-stream", body).await;
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_for_hook = std::sync::Arc::clone(&observed);
        let mut stream = stream_responses_response_with_observer(response, move |event| {
            observed_for_hook
                .lock()
                .unwrap()
                .push(event["type"].clone());
        });

        while let Some(item) = stream.next().await {
            if item.is_err() {
                break;
            }
        }

        let observed = observed.lock().unwrap();
        assert!(observed.iter().any(|kind| kind == "response.failed"));
    }

    #[test]
    fn responses_usage_accounting_treats_cached_tokens_as_input_subset() {
        let usage = provider_usage_from_responses_usage(&json!({
            "input_tokens": 100,
            "output_tokens": 20,
            "total_tokens": 120,
            "input_tokens_details": {"cached_tokens": 30},
            "output_tokens_details": {"reasoning_tokens": 8}
        }));

        assert_eq!(usage.input_tokens, 70);
        assert_eq!(usage.cache_read_input_tokens, 30);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.reasoning_output_tokens, 8);
        assert_eq!(
            usage.input_tokens + usage.cache_read_input_tokens + usage.output_tokens,
            120
        );
    }

    #[test]
    fn responses_usage_accounting_tracks_cache_write_tokens_as_input_subset() {
        let usage = provider_usage_from_responses_usage(&json!({
            "input_tokens": 100,
            "output_tokens": 10,
            "total_tokens": 110,
            "input_tokens_details": {
                "cached_tokens": 40,
                "cache_write_tokens": 60
            }
        }));

        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.cache_creation_input_tokens, 60);
        assert_eq!(usage.cache_read_input_tokens, 40);
        assert_eq!(usage.output_tokens, 10);
        assert_eq!(
            usage.input_tokens
                + usage.cache_creation_input_tokens
                + usage.cache_read_input_tokens
                + usage.output_tokens,
            110
        );
    }

    #[test]
    fn responses_usage_accounting_preserves_legacy_separate_cache_creation_tokens() {
        let usage = provider_usage_from_responses_usage(&json!({
            "input_tokens": 70,
            "output_tokens": 10,
            "cache_creation_input_tokens": 30
        }));

        assert_eq!(usage.input_tokens, 70);
        assert_eq!(usage.cache_creation_input_tokens, 30);
        assert_eq!(usage.cache_read_input_tokens, 0);
    }

    #[test]
    fn responses_usage_accounting_defaults_missing_cached_details_to_zero() {
        let usage = provider_usage_from_responses_usage(&json!({
            "input_tokens": 11,
            "output_tokens": 7
        }));

        assert_eq!(usage.input_tokens, 11);
        assert_eq!(usage.cache_read_input_tokens, 0);
        assert_eq!(usage.output_tokens, 7);
        assert_eq!(usage.reasoning_output_tokens, 0);
    }

    #[test]
    fn stream_converter_emits_normalized_cached_usage() {
        let mut converter = ResponsesStreamConverter::new();
        let events = converter.process_event(&json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "model": "gpt-5",
                "status": "completed",
                "output": [],
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "input_tokens_details": {
                        "cached_tokens": 30,
                        "cache_write_tokens": 20
                    }
                }
            }
        }));
        let stop = events
            .iter()
            .find(|event| event.event == "message_delta")
            .expect("message_delta");

        assert_eq!(stop.data["usage"]["input_tokens"], 50);
        assert_eq!(stop.data["usage"]["cache_creation_input_tokens"], 20);
        assert_eq!(stop.data["usage"]["cache_read_input_tokens"], 30);
        assert_eq!(stop.data["usage"]["output_tokens"], 20);
    }

    #[test]
    fn test_stream_converter_native_codex_success_fixture() {
        let events = convert_fixture_sse(include_str!(
            "../tests/fixtures/chatgpt_codex/stream_success.sse"
        ));
        let stop = events
            .iter()
            .find(|event| event.event == "message_delta")
            .expect("message_delta");

        assert_eq!(text_deltas(&events), vec!["done"]);
        assert_eq!(stop.data["delta"]["stop_reason"], "end_turn");
        assert_eq!(stop.data["usage"]["input_tokens"], 12);
        assert_eq!(stop.data["usage"]["output_tokens"], 3);
        assert!(events.iter().any(|event| event.event == "message_stop"));
    }

    #[test]
    fn test_stream_converter_native_codex_incomplete_and_failed_fixtures() {
        let incomplete = convert_fixture_sse(include_str!(
            "../tests/fixtures/chatgpt_codex/stream_incomplete.sse"
        ));
        let failed = convert_fixture_sse(include_str!(
            "../tests/fixtures/chatgpt_codex/stream_failed.sse"
        ));

        assert_eq!(text_deltas(&incomplete), vec!["partial"]);
        assert_eq!(stop_reason(&incomplete), "max_tokens");
        assert_eq!(stop_reason(&failed), "error");
        assert!(failed.iter().any(|event| event.event == "message_stop"));
    }

    #[test]
    fn test_stream_converter_native_codex_rate_limit_fixture() {
        let fixture = include_str!("../tests/fixtures/chatgpt_codex/stream_rate_limit.sse");
        let raw_types = fixture_sse_values(fixture)
            .iter()
            .filter_map(|event| event["type"].as_str().map(ToOwned::to_owned))
            .collect::<Vec<_>>();
        let events = convert_fixture_sse(fixture);

        assert!(raw_types.iter().any(|kind| kind == "codex.rate_limits"));
        assert_eq!(stop_reason(&events), "end_turn");
        assert!(events.iter().any(|event| event.event == "message_stop"));
    }

    #[test]
    fn test_stream_converter_native_codex_function_tool_fixture() {
        let events = convert_fixture_sse(include_str!(
            "../tests/fixtures/chatgpt_codex/stream_function_tool.sse"
        ));
        let tool_block = events
            .iter()
            .find(|event| {
                event.event == "content_block_start"
                    && event.data["content_block"]["type"] == "tool_use"
            })
            .expect("tool block");

        assert_eq!(tool_block.data["content_block"]["id"], "call_fixture_1");
        assert_eq!(tool_block.data["content_block"]["name"], "Bash");
        assert_eq!(
            tool_input_delta_json(&events),
            json!({"command": "git status --short", "description": ""})
        );
        assert_eq!(stop_reason(&events), "tool_use");
    }

    #[test]
    fn test_stream_converter_native_codex_custom_tool_fixture() {
        let events = convert_fixture_sse(include_str!(
            "../tests/fixtures/chatgpt_codex/stream_custom_tool.sse"
        ));
        let tool_block = events
            .iter()
            .find(|event| {
                event.event == "content_block_start"
                    && event.data["content_block"]["type"] == "tool_use"
            })
            .expect("tool block");

        assert_eq!(
            tool_block.data["content_block"]["id"],
            "call_custom_fixture_1"
        );
        assert_eq!(tool_block.data["content_block"]["name"], "python");
        assert_eq!(
            tool_input_delta_json(&events),
            json!({"input": "print(\"hi\")\n"})
        );
        assert_eq!(stop_reason(&events), "tool_use");
    }

    #[test]
    fn test_stream_converter_native_codex_custom_tool_output_item_done_fixture() {
        let events = convert_fixture_sse(include_str!(
            "../tests/fixtures/chatgpt_codex/stream_custom_tool_output_item_done.sse"
        ));
        let tool_block = events
            .iter()
            .find(|event| {
                event.event == "content_block_start"
                    && event.data["content_block"]["type"] == "tool_use"
            })
            .expect("tool block");

        assert_eq!(
            tool_block.data["content_block"]["id"],
            "call_custom_fixture_done_1"
        );
        assert_eq!(tool_block.data["content_block"]["name"], "exec");
        assert_eq!(
            tool_input_delta_json(&events),
            json!({"input": "echo ready"})
        );
        assert_eq!(stop_reason(&events), "tool_use");
    }

    #[test]
    fn test_convert_to_responses_maps_tools_and_outputs() {
        let req = MessagesRequest {
            model: "gpt-5".to_string(),
            system: Some(SystemPrompt::Text("Be useful.".to_string())),
            messages: vec![
                Message {
                    role: Role::User,
                    content: MessageContent::Text("Weather?".to_string()),
                },
                Message {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(vec![Content::ToolUse {
                        id: "call_1".to_string(),
                        name: "weather".to_string(),
                        input: json!({"city": "Shanghai"}),
                    }]),
                },
                Message {
                    role: Role::User,
                    content: MessageContent::Blocks(vec![Content::ToolResult {
                        tool_use_id: "call_1".to_string(),
                        content: Some(Value::String("sunny".to_string())),
                        is_error: None,
                    }]),
                },
            ],
            max_tokens: Some(1024),
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: Some(vec![Tool {
                name: "weather".to_string(),
                description: Some("Get weather".to_string()),
                input_schema: json!({"type": "object"}),
                extra: Default::default(),
            }]),
            tool_choice: None,
            thinking: Some(ThinkingConfig {
                r#type: Some("enabled".to_string()),
                budget_tokens: None,
                ..Default::default()
            }),
            metadata: Some(json!({"user_id": "client-user"})),
            extra: HashMap::new(),
        };

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["instructions"], "Be useful.");
        assert_eq!(body["max_output_tokens"], 1024);
        assert_eq!(body["store"], false);
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "weather");
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][2]["type"], "function_call_output");
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert_eq!(body["reasoning"]["effort"], "medium");
        assert_eq!(body["reasoning"]["summary"], "detailed");
        assert!(body.get("metadata").is_none());
    }

    #[test]
    fn test_convert_to_responses_omits_sampling_for_reasoning_requests() {
        let req = MessagesRequest {
            model: "gpt-5.5".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Hello".to_string()),
            }],
            max_tokens: None,
            temperature: Some(0.2),
            top_p: Some(0.9),
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: None,
            thinking: None,
            metadata: None,
            extra: HashMap::new(),
        };

        let body = convert_to_responses(&req).unwrap();

        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
    }

    #[test]
    fn test_convert_to_responses_keeps_sampling_for_non_reasoning_requests() {
        let req = MessagesRequest {
            model: "gpt-4.1".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Hello".to_string()),
            }],
            max_tokens: None,
            temperature: Some(0.2),
            top_p: Some(0.9),
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: None,
            thinking: None,
            metadata: None,
            extra: HashMap::new(),
        };

        let body = convert_to_responses(&req).unwrap();

        assert!((body["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
        assert!((body["top_p"].as_f64().unwrap() - 0.9).abs() < 1e-6);
    }

    #[test]
    fn test_convert_to_responses_maps_anthropic_image_blocks() {
        let req = MessagesRequest {
            model: "gpt-5.3-codex".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![
                    Content::Text {
                        text: "What is in this image?".to_string(),
                    },
                    Content::Unknown(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": "iVBORw0KGgo="
                        }
                    })),
                ]),
            }],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(
            body["input"][0]["content"][0]["text"],
            "What is in this image?"
        );
        assert_eq!(body["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(
            body["input"][0]["content"][1]["image_url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
    }

    #[test]
    fn test_convert_to_responses_accepts_camel_case_image_media_type() {
        let req = MessagesRequest {
            model: "gpt-5.3-codex".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![Content::Unknown(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "mediaType": "image/jpeg",
                        "data": "/9j/4AAQSkZJRg=="
                    }
                }))]),
            }],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["input"][0]["content"][0]["type"], "input_image");
        assert_eq!(
            body["input"][0]["content"][0]["image_url"],
            "data:image/jpeg;base64,/9j/4AAQSkZJRg=="
        );
    }

    #[test]
    fn test_convert_to_responses_maps_anthropic_document_blocks() {
        let req = MessagesRequest {
            model: "gpt-5.3-codex".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![
                    Content::Text {
                        text: "Summarize this PDF.".to_string(),
                    },
                    Content::Unknown(json!({
                        "type": "document",
                        "title": "report.pdf",
                        "source": {
                            "type": "base64",
                            "media_type": "application/pdf",
                            "data": "JVBERi0x"
                        }
                    })),
                ]),
            }],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(body["input"][0]["content"][1]["type"], "input_file");
        assert_eq!(body["input"][0]["content"][1]["file_data"], "JVBERi0x");
        assert_eq!(body["input"][0]["content"][1]["filename"], "report.pdf");
    }

    #[test]
    fn test_convert_to_responses_maps_tool_result_image_content() {
        let req = MessagesRequest {
            model: "gpt-5.3-codex".to_string(),
            system: None,
            messages: vec![
                Message {
                    role: Role::Assistant,
                    content: MessageContent::Blocks(vec![Content::ToolUse {
                        id: "call_1".to_string(),
                        name: "screenshot".to_string(),
                        input: json!({}),
                    }]),
                },
                Message {
                    role: Role::User,
                    content: MessageContent::Blocks(vec![Content::ToolResult {
                        tool_use_id: "call_1".to_string(),
                        content: Some(json!([
                            {"type": "text", "text": "Captured screenshot."},
                            {
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": "image/png",
                                    "data": "iVBORw0KGgo="
                                }
                            }
                        ])),
                        is_error: None,
                    }]),
                },
            ],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert_eq!(body["input"][1]["output"][0]["type"], "input_text");
        assert_eq!(
            body["input"][1]["output"][0]["text"],
            "Captured screenshot."
        );
        assert_eq!(body["input"][1]["output"][1]["type"], "input_image");
        assert_eq!(
            body["input"][1]["output"][1]["image_url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
    }

    #[test]
    fn test_convert_to_responses_preserves_encrypted_mcp_tool_content() {
        let req = MessagesRequest {
            model: "gpt-5.5".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![Content::ToolResult {
                    tool_use_id: "call_1".to_string(),
                    content: Some(json!([
                        {"type": "text", "text": "Lookup completed"},
                        {
                            "type": "text",
                            "text": "gAAAA-test",
                            "_meta": {"codex/encryptedContent": true}
                        }
                    ])),
                    is_error: None,
                }]),
            }],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(
            body["input"][0]["output"],
            json!([
                {"type": "input_text", "text": "Lookup completed"},
                {"type": "encrypted_content", "encrypted_content": "gAAAA-test"}
            ])
        );
    }

    #[test]
    fn test_encrypted_mcp_tool_content_bypasses_history_truncation() {
        let encrypted = "e".repeat((128 * 1024) + 1);
        let content = Some(json!([{
            "type": "text",
            "text": encrypted,
            "_meta": {"codex/encryptedContent": true}
        }]));
        let output = tool_result_output(&content, None);
        assert_eq!(
            output[0]["encrypted_content"].as_str().map(str::len),
            Some((128 * 1024) + 1)
        );
    }

    #[test]
    fn test_convert_to_responses_preserves_json_array_tool_result_as_text() {
        let req = MessagesRequest {
            model: "gpt-5.3-codex".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![Content::ToolResult {
                    tool_use_id: "call_1".to_string(),
                    content: Some(json!([{"path": "README.md"}])),
                    is_error: None,
                }]),
            }],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["input"][0]["output"], r#"[{"path":"README.md"}]"#);
    }

    #[test]
    fn test_convert_to_responses_keeps_error_tool_result_typed() {
        let req = MessagesRequest {
            model: "gpt-5.3-codex".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![Content::ToolResult {
                    tool_use_id: "call_1".to_string(),
                    content: Some(json!([
                        {"type": "text", "text": "Permission denied."},
                        {
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": "iVBORw0KGgo="
                            }
                        }
                    ])),
                    is_error: Some(true),
                }]),
            }],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();

        let output = &body["input"][0]["output"];
        assert_eq!(output[0]["text"], "ERROR:");
        assert_eq!(output[1]["text"], "Permission denied.");
        assert_eq!(output[2]["type"], "input_image");
        assert_eq!(output[2]["image_url"], "data:image/png;base64,iVBORw0KGgo=");
    }

    #[test]
    fn invalid_tool_schemas_fail_without_weakening_constraints() {
        for invalid in [
            json!({"type":"object","properties":{"path":{"type":"string"}},"required":"path"}),
            json!({"type":"string"}),
            json!({"type":"object","properties":42}),
        ] {
            let req=serde_json::from_value(json!({"model":"m","messages":[],"tools":[{"name":"lookup","input_schema":invalid}]})).unwrap();
            assert!(matches!(
                convert_to_responses(&req),
                Err(ProviderError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn preserve_schema_extensions_and_named_properties() {
        let schema = json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{"$schema":{"type":"string"}},"required":["$schema"]});
        let req=serde_json::from_value(json!({"model":"m","messages":[],"tools":[{"name":"lookup","input_schema":schema,"strict":false}]})).unwrap();
        let result = convert_to_responses(&req).unwrap();
        assert_eq!(result["tools"][0]["parameters"], schema);
        assert_eq!(result["tools"][0]["strict"], false);
    }

    #[test]
    fn test_convert_to_responses_normalizes_named_tool_choice() {
        let req = MessagesRequest {
            model: "gpt-5".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Search docs".to_string()),
            }],
            max_tokens: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: Some(json!({"type": "tool", "name": "WebSearch"})),
            thinking: None,
            metadata: None,
            extra: HashMap::new(),
        };

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(
            body["tool_choice"],
            json!({"type": "function", "name": "WebSearch"})
        );
    }

    #[test]
    fn test_convert_to_responses_omits_include_without_reasoning() {
        let req = MessagesRequest {
            model: "gpt-5".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Hi".to_string()),
            }],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();

        assert!(body.get("include").is_none());
        assert!(body.get("parallel_tool_calls").is_none());
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn test_convert_to_responses_preserves_parallel_tool_calls_false() {
        let mut extra = HashMap::new();
        extra.insert("parallel_tool_calls".to_string(), json!(false));
        let req = MessagesRequest {
            model: "gpt-5".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Use one tool".to_string()),
            }],
            max_tokens: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: Some(vec![Tool {
                name: "lookup".to_string(),
                description: None,
                input_schema: json!({"type": "object"}),
                extra: Default::default(),
            }]),
            tool_choice: None,
            thinking: None,
            metadata: None,
            extra,
        };

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["parallel_tool_calls"], false);
    }

    #[test]
    fn test_convert_to_responses_omits_reasoning_summary_for_none_effort() {
        let mut extra = HashMap::new();
        extra.insert("reasoning_effort".to_string(), json!("none"));
        let req = MessagesRequest {
            model: "gpt-5".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Hi".to_string()),
            }],
            max_tokens: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: None,
            thinking: None,
            metadata: None,
            extra,
        };

        let body = convert_to_responses(&req).unwrap();

        assert!(body.get("include").is_none());
        assert_eq!(body["reasoning"], json!({"effort": "none"}));
    }

    #[test]
    fn test_convert_to_responses_omits_reasoning_summary_for_codex_spark() {
        let req = MessagesRequest {
            model: "gpt-5.3-codex-spark".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Hi".to_string()),
            }],
            max_tokens: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: None,
            thinking: Some(ThinkingConfig {
                r#type: Some("enabled".to_string()),
                budget_tokens: None,
                ..Default::default()
            }),
            metadata: None,
            extra: HashMap::new(),
        };

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["reasoning"], json!({"effort": "medium"}));
    }

    #[test]
    fn test_convert_to_responses_maps_thinking_budget_to_reasoning_effort() {
        for (budget_tokens, expected_effort) in [
            (2048, "low"),
            (8192, "medium"),
            (16_384, "high"),
            (16_385, "max"),
        ] {
            let req = MessagesRequest {
                model: "gpt-5".to_string(),
                system: None,
                messages: vec![Message {
                    role: Role::User,
                    content: MessageContent::Text("Hi".to_string()),
                }],
                max_tokens: None,
                temperature: None,
                top_p: None,
                top_k: None,
                stop_sequences: None,
                stream: true,
                tools: None,
                tool_choice: None,
                thinking: Some(ThinkingConfig {
                    r#type: Some("enabled".to_string()),
                    budget_tokens: Some(budget_tokens),
                    ..Default::default()
                }),
                metadata: None,
                extra: HashMap::new(),
            };

            let body = convert_to_responses(&req).unwrap();

            assert_eq!(body["reasoning"]["effort"], expected_effort);
            assert_eq!(body["reasoning"]["summary"], "detailed");
        }
    }

    #[test]
    fn test_converter_never_substitutes_an_explicit_effort_after_planning() {
        let mut extra = HashMap::new();
        extra.insert("reasoning_effort".to_string(), json!("xhigh"));
        let req = MessagesRequest {
            model: "custom-reasoning".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Hi".to_string()),
            }],
            max_tokens: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: None,
            thinking: None,
            metadata: None,
            extra,
        };
        let body = convert_to_responses(&req).unwrap();
        assert_eq!(body["reasoning"]["effort"], "xhigh");
    }

    #[test]
    fn test_convert_to_responses_downgrades_xhigh_budget_without_model_support() {
        let req = MessagesRequest {
            model: "gpt-4.1".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Hi".to_string()),
            }],
            max_tokens: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: None,
            thinking: Some(ThinkingConfig {
                r#type: Some("enabled".to_string()),
                budget_tokens: Some(31_999),
                ..Default::default()
            }),
            metadata: None,
            extra: HashMap::new(),
        };

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["reasoning"]["summary"], "detailed");
    }

    #[test]
    fn test_convert_to_responses_maps_adaptive_thinking_without_budget_to_high_reasoning_effort() {
        let req = MessagesRequest {
            model: "gpt-5".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("Hi".to_string()),
            }],
            max_tokens: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: None,
            thinking: Some(ThinkingConfig {
                r#type: Some("adaptive".to_string()),
                budget_tokens: None,
                ..Default::default()
            }),
            metadata: None,
            extra: HashMap::new(),
        };

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["reasoning"]["summary"], "detailed");
    }

    #[test]
    fn test_convert_to_responses_includes_reasoning_for_history_thinking() {
        let req = MessagesRequest {
            model: "gpt-5".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![Content::Thinking {
                    thinking: "prior thought".to_string(),
                    signature: None,
                }]),
            }],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();

        assert_eq!(body["include"][0], "reasoning.encrypted_content");
    }

    #[test]
    fn test_convert_to_responses_preserves_old_large_tool_outputs() {
        let large_output = "x".repeat((32 * 1024) * 2);
        let mut messages = Vec::new();
        for index in 0..(12 + 2) {
            messages.push(Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![Content::ToolResult {
                    tool_use_id: format!("call_{index}"),
                    content: Some(Value::String(large_output.clone())),
                    is_error: if index == 0 { Some(true) } else { None },
                }]),
            });
        }
        messages.push(Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![Content::ToolResult {
                tool_use_id: "current_call".to_string(),
                content: Some(Value::String(large_output.clone())),
                is_error: None,
            }]),
        });
        let req = MessagesRequest {
            model: "gpt-5.4-mini".to_string(),
            system: None,
            messages,
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();
        let input = body["input"].as_array().expect("input items");

        assert_eq!(input[0]["output"], format!("ERROR: {large_output}"));
        assert_eq!(input[1]["output"], large_output);
        assert_eq!(input[2]["output"], large_output);
        assert_eq!(input.last().unwrap()["output"], large_output);
    }

    #[test]
    fn test_convert_to_responses_preserves_current_oversized_tool_output_with_head_and_tail() {
        let large_output = format!("{}TAIL_SENTINEL", "x".repeat((128 * 1024) * 2));
        let req = MessagesRequest {
            model: "gpt-5.4-mini".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![Content::ToolResult {
                    tool_use_id: "current_call".to_string(),
                    content: Some(Value::String(large_output.clone())),
                    is_error: None,
                }]),
            }],
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();
        let output = body["input"][0]["output"]
            .as_str()
            .expect("tool output string");

        assert_eq!(output, large_output);
        let mut with_note = req;
        with_note.messages.push(Message {
            role: Role::Developer,
            content: MessageContent::Text("later".into()),
        });
        let with_note = convert_to_responses(&with_note).unwrap();
        assert_eq!(with_note["input"][0]["output"], output);
        assert_eq!(with_note["input"][1]["role"], "developer");
    }

    #[test]
    fn test_convert_to_responses_preserves_old_large_text_items() {
        let large_text = "x".repeat((32 * 1024) * 2);
        let mut messages = Vec::new();
        for _ in 0..(12 + 2) {
            messages.push(Message {
                role: Role::User,
                content: MessageContent::Text(large_text.clone()),
            });
        }
        messages.push(Message {
            role: Role::User,
            content: MessageContent::Text(large_text.clone()),
        });
        let req = MessagesRequest {
            model: "gpt-5.4-mini".to_string(),
            system: None,
            messages,
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();
        let input = body["input"].as_array().expect("input items");

        assert_eq!(input[0]["content"], large_text);
        assert_eq!(input[1]["content"], large_text);
        assert_eq!(input[2]["content"], large_text);
        assert_eq!(input.last().unwrap()["content"], large_text);
    }

    #[test]
    fn test_convert_to_responses_preserves_large_model_history_within_budget() {
        let large_text = "x".repeat((32 * 1024) * 2);
        let mut messages = Vec::new();
        for _ in 0..(12 + 2) {
            messages.push(Message {
                role: Role::User,
                content: MessageContent::Text(large_text.clone()),
            });
        }
        messages.push(Message {
            role: Role::User,
            content: MessageContent::Text("current".to_string()),
        });
        let req = MessagesRequest {
            model: "gpt-5.5".to_string(),
            system: None,
            messages,
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();
        let input = body["input"].as_array().expect("input items");

        assert_eq!(input[0]["content"], large_text);
        assert_eq!(input[1]["content"], large_text);
    }

    #[test]
    fn test_convert_to_responses_omits_history_thinking_text_items() {
        let large_text = "x".repeat((32 * 1024) * 2);
        let mut messages = Vec::new();
        for _ in 0..(12 + 20) {
            messages.push(Message {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![Content::Thinking {
                    thinking: large_text.clone(),
                    signature: None,
                }]),
            });
        }
        messages.push(Message {
            role: Role::User,
            content: MessageContent::Text("current".to_string()),
        });
        let req = MessagesRequest {
            model: "gpt-5.4-mini".to_string(),
            system: None,
            messages,
            max_tokens: None,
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

        let body = convert_to_responses(&req).unwrap();
        let input = body["input"].as_array().expect("input items");
        let serialized = serde_json::to_string(input).expect("input json");

        assert!(!serialized.contains("[thinking]"));
        assert!(!serialized.contains(&large_text));
        assert_eq!(input.last().unwrap()["content"], "current");
    }

    #[test]
    fn test_tool_result_text_prefixes_errors() {
        let text = tool_result_text(&Some(Value::String("failed".to_string())), Some(true));

        assert_eq!(text, "ERROR: failed");
    }

    #[test]
    fn test_stream_converter_maps_text_function_and_incomplete() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "hello"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {"type": "function_call", "call_id": "call_1", "name": "weather"}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 1,
            "delta": "{\"city\":\"Shanghai\"}"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "model": "gpt-5",
                "status": "completed",
                "output": [{"type": "function_call"}],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        })));

        assert!(events.iter().any(|event| event.event == "message_start"));
        assert!(events.iter().any(|event| {
            event.event == "content_block_delta"
                && event.data["delta"]["type"] == "input_json_delta"
        }));
        let stop = events
            .iter()
            .find(|event| event.event == "message_delta")
            .expect("message_delta");
        assert_eq!(stop.data["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn test_stream_converter_maps_tagged_output_text_to_thinking() {
        let mut converter =
            ResponsesStreamConverter::with_marker_mode(ReasoningMarkerMode::LegacyTags);
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "hello [thinking]plan[/thinking] world"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "model": "gpt-5",
                "status": "completed",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        })));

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
    fn test_stream_converter_preserves_tagged_output_text_by_default() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "use `<analysis>...</analysis>` here"
        })));

        assert_eq!(
            text_deltas(&events),
            vec!["use `<analysis>...</analysis>` here"]
        );
        assert!(
            text_and_thinking_deltas(&events)
                .iter()
                .all(|(kind, _)| kind == "text_delta")
        );
    }

    #[test]
    fn test_stream_converter_maps_split_tagged_output_text_to_thinking() {
        let mut converter =
            ResponsesStreamConverter::with_marker_mode(ReasoningMarkerMode::LegacyTags);
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "hello [thin"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "king]plan[/thin"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "king] world"
        })));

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
    fn test_stream_converter_drops_unclosed_thinking_marker_in_output_text() {
        let mut converter =
            ResponsesStreamConverter::with_marker_mode(ReasoningMarkerMode::LegacyTags);
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "visible [thinking]secret"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "model": "gpt-5",
                "status": "completed",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        })));

        assert_eq!(text_deltas(&events), vec!["visible "]);
        assert!(!text_deltas(&events).join("").contains("secret"));
        assert!(thinking_deltas(&events).is_empty());
    }

    #[test]
    fn test_stream_converter_preserves_typed_reasoning_delta() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "typed thought"
        })));

        assert_eq!(
            text_and_thinking_deltas(&events),
            vec![("thinking_delta".to_string(), "typed thought".to_string())]
        );
    }

    #[test]
    fn test_stream_converter_preserves_reasoning_summary_delta() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "summary_index": 0,
            "delta": "checked constraints"
        })));

        assert_eq!(thinking_deltas(&events), vec!["checked constraints"]);
    }

    #[test]
    fn test_stream_converter_drops_split_blank_comment_from_reasoning_summary() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        for delta in ["**Planning**\n\n<!--", " -->", "\n"] {
            events.extend(converter.process_event(&json!({
                "type": "response.reasoning_summary_text.delta",
                "output_index": 0,
                "summary_index": 0,
                "delta": delta
            })));
        }
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_text.done",
            "output_index": 0,
            "summary_index": 0,
            "text": "**Planning**\n\n<!-- -->\n"
        })));

        let thinking = thinking_deltas(&events).join("");
        assert_eq!(thinking, "**Planning**\n\n");
        assert!(!thinking.contains("<!--"));
        assert!(!thinking.contains("-->"));
    }

    #[test]
    fn test_stream_converter_preserves_non_placeholder_summary_comments() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "summary_index": 0,
            "delta": "Keep <!-- --> inline\n<!-- note -->\n"
        })));

        assert_eq!(
            thinking_deltas(&events).join(""),
            "Keep <!-- --> inline\n<!-- note -->\n"
        );
    }

    #[test]
    fn test_stream_converter_preserves_blank_comment_in_raw_reasoning_text() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "<!-- -->"
        })));

        assert_eq!(thinking_deltas(&events), vec!["<!-- -->"]);
    }

    #[test]
    fn test_stream_converter_preserves_incomplete_non_marker_summary_text() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "summary_index": 0,
            "delta": "<"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_text.done",
            "output_index": 0,
            "summary_index": 0,
            "text": "<"
        })));

        assert_eq!(thinking_deltas(&events), vec!["<"]);
    }

    #[test]
    fn test_stream_converter_does_not_separate_after_marker_only_summary_part() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_part.done",
            "output_index": 0,
            "summary_index": 0,
            "part": {"type": "summary_text", "text": "<!-- -->"}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "summary_index": 1,
            "delta": "next summary"
        })));

        assert_eq!(thinking_deltas(&events), vec!["next summary"]);
    }

    #[test]
    fn test_stream_converter_deduplicates_reasoning_summary_done_text() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "summary_index": 0,
            "delta": "checked"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_text.done",
            "output_index": 0,
            "summary_index": 0,
            "text": "checked constraints"
        })));

        assert_eq!(thinking_deltas(&events).join(""), "checked constraints");
    }

    #[test]
    fn test_stream_converter_maps_reasoning_summary_part_done() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.reasoning_summary_part.done",
            "output_index": 0,
            "summary_index": 0,
            "part": {"type": "summary_text", "text": "part summary"}
        })));

        assert_eq!(thinking_deltas(&events), vec!["part summary"]);
    }

    #[test]
    fn test_stream_converter_uses_done_function_arguments_without_delta() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"type": "function_call", "call_id": "call_1", "name": "Edit"}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "call_id": "call_1",
            "name": "Edit",
            "arguments": "{\"file_path\":\"src/main.rs\",\"old_string\":\"old\",\"new_string\":\"new\"}"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "call_id": "call_1",
                "name": "Edit"
            }
        })));

        assert!(events.iter().any(|event| {
            event.event == "content_block_start"
                && event.data["content_block"]["type"] == "tool_use"
                && event.data["content_block"]["name"] == "Edit"
                && event.data["content_block"]["id"] == "call_1"
        }));
        assert!(events.iter().any(|event| {
            event.event == "content_block_delta"
                && event.data["delta"]["type"] == "input_json_delta"
                && event.data["delta"]["partial_json"]
                    == "{\"file_path\":\"src/main.rs\",\"old_string\":\"old\",\"new_string\":\"new\"}"
        }));
    }

    #[test]
    fn test_stream_converter_marks_tool_use_when_completed_output_is_empty() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Read", "arguments": ""}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_1",
            "delta": "{\"file_path\":\"src/main.rs\"}"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "Read",
                "arguments": "{\"file_path\":\"src/main.rs\"}"
            }
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "model": "gpt-5",
                "status": "completed",
                "output": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }
        })));

        let stop = events
            .iter()
            .find(|event| event.event == "message_delta")
            .expect("message_delta");
        assert_eq!(stop.data["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn test_stream_converter_preserves_split_read_arguments_on_done() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Read", "arguments": ""}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_1",
            "delta": "{\"file_path\":\"src/main.rs\","
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_1",
            "delta": "\"pages\":\"\"}"
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "item_id": "fc_1",
            "name": "Read",
            "arguments": "{\"file_path\":\"src/main.rs\",\"pages\":\"\"}"
        })));

        let arguments = events
            .iter()
            .filter_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "input_json_delta")
                    .then(|| event.data["delta"]["partial_json"].as_str())
                    .flatten()
            })
            .collect::<String>();
        let arguments: Value = serde_json::from_str(&arguments).expect("valid arguments");
        assert_eq!(arguments, json!({"file_path": "src/main.rs","pages":""}));
    }

    #[test]
    fn test_stream_converter_incrementally_preserves_complete_json() {
        let mut converter = ResponsesStreamConverter::new();

        let mut events = converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        }));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Read", "arguments": ""}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_1",
            "delta": "{\"file_path\":\"src/main.rs\","
        })));

        assert!(!events.iter().any(|event| {
            event.event == "content_block_delta"
                && event.data["delta"]["type"] == "input_json_delta"
        }));

        let events = converter.process_event(&json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 0,
            "item_id": "fc_1",
            "delta": "\"pages\":\"\"}"
        }));
        let arguments = events
            .iter()
            .filter_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "input_json_delta")
                    .then(|| event.data["delta"]["partial_json"].as_str())
                    .flatten()
            })
            .collect::<String>();
        let arguments: Value = serde_json::from_str(&arguments).expect("valid arguments");
        assert_eq!(arguments, json!({"file_path": "src/main.rs","pages":""}));
    }

    #[test]
    fn test_stream_converter_chatgpt_codex_tool_fixture() {
        let mut converter = ResponsesStreamConverter::new();
        let fixture = [
            json!({
                "type": "response.created",
                "response": {"id": "resp_chatgpt_1", "model": "gpt-5.3-codex", "usage": null}
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "id": "fc_chatgpt_1",
                    "call_id": "call_chatgpt_1",
                    "name": "Bash",
                    "arguments": ""
                }
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "item_id": "fc_chatgpt_1",
                "delta": "{\"command\":\"git"
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "item_id": "fc_chatgpt_1",
                "delta": " status --short\",\"description\":\"\"}"
            }),
            json!({
                "type": "response.function_call_arguments.done",
                "output_index": 0,
                "item_id": "fc_chatgpt_1",
                "name": "Bash",
                "arguments": "{\"command\":\"git status --short\",\"description\":\"\"}"
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "id": "fc_chatgpt_1",
                    "call_id": "call_chatgpt_1",
                    "name": "Bash",
                    "arguments": "{\"command\":\"git status --short\",\"description\":\"\"}"
                }
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_chatgpt_1",
                    "model": "gpt-5.3-codex",
                    "status": "completed",
                    "output": [],
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }
            }),
        ];

        let events = fixture
            .iter()
            .flat_map(|event| converter.process_event(event))
            .collect::<Vec<_>>();
        let arguments = events
            .iter()
            .filter_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "input_json_delta")
                    .then(|| event.data["delta"]["partial_json"].as_str())
                    .flatten()
            })
            .collect::<String>();
        let stop = events
            .iter()
            .find(|event| event.event == "message_delta")
            .expect("message_delta");

        assert_eq!(
            serde_json::from_str::<Value>(&arguments).expect("valid arguments"),
            json!({"command":"git status --short","description":""})
        );
        assert_eq!(stop.data["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn test_stream_converter_maps_custom_tool_call_input_delta() {
        let mut converter = ResponsesStreamConverter::new();
        let fixture = [
            json!({
                "type": "response.created",
                "response": {"id": "resp_custom_1", "model": "gpt-5.3-codex", "usage": null}
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "type": "custom_tool_call",
                    "id": "ctc_1",
                    "call_id": "call_custom_1",
                    "name": "python"
                }
            }),
            json!({
                "type": "response.custom_tool_call_input.delta",
                "output_index": 0,
                "item_id": "ctc_1",
                "delta": "print(\""
            }),
            json!({
                "type": "response.custom_tool_call_input.delta",
                "output_index": 0,
                "item_id": "ctc_1",
                "delta": "hi\")\n"
            }),
            json!({
                "type": "response.custom_tool_call_input.done",
                "output_index": 0,
                "item_id": "ctc_1",
                "input": "print(\"hi\")\n"
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_custom_1",
                    "model": "gpt-5.3-codex",
                    "status": "completed",
                    "output": [{"type": "custom_tool_call"}],
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }
            }),
        ];

        let events = fixture
            .iter()
            .flat_map(|event| converter.process_event(event))
            .collect::<Vec<_>>();
        let tool_block = events
            .iter()
            .find(|event| {
                event.event == "content_block_start"
                    && event.data["content_block"]["type"] == "tool_use"
            })
            .expect("tool block");
        let arguments = events
            .iter()
            .filter_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "input_json_delta")
                    .then(|| event.data["delta"]["partial_json"].as_str())
                    .flatten()
            })
            .collect::<String>();
        let stop = events
            .iter()
            .find(|event| event.event == "message_delta")
            .expect("message_delta");

        assert_eq!(tool_block.data["content_block"]["id"], "call_custom_1");
        assert_eq!(tool_block.data["content_block"]["name"], "python");
        assert_eq!(
            serde_json::from_str::<Value>(&arguments).expect("valid arguments"),
            json!({"input": "print(\"hi\")\n"})
        );
        assert_eq!(stop.data["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn test_stream_converter_preserves_custom_bash_as_freeform() {
        let mut converter = ResponsesStreamConverter::new();
        let fixture = [
            json!({
                "type": "response.created",
                "response": {"id": "resp_custom_bash", "model": "gpt-5.3-codex", "usage": null}
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "type": "custom_tool_call",
                    "id": "ctc_bash_1",
                    "call_id": "call_bash_1",
                    "name": "Bash"
                }
            }),
            json!({
                "type": "response.custom_tool_call_input.delta",
                "output_index": 0,
                "item_id": "ctc_bash_1",
                "delta": "git"
            }),
            json!({
                "type": "response.custom_tool_call_input.delta",
                "output_index": 0,
                "item_id": "ctc_bash_1",
                "delta": " status --short"
            }),
            json!({
                "type": "response.custom_tool_call_input.done",
                "output_index": 0,
                "item_id": "ctc_bash_1",
                "input": "git status --short"
            }),
        ];

        let events = fixture
            .iter()
            .flat_map(|event| converter.process_event(event))
            .collect::<Vec<_>>();
        let arguments = events
            .iter()
            .filter_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "input_json_delta")
                    .then(|| event.data["delta"]["partial_json"].as_str())
                    .flatten()
            })
            .collect::<String>();

        assert_eq!(
            serde_json::from_str::<Value>(&arguments).expect("valid arguments"),
            json!({"input": "git status --short"})
        );
    }

    #[test]
    fn test_non_streaming_response_maps_text_and_function() {
        let data = json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "content": [{"type": "output_text", "text": "hello"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "weather",
                    "arguments": "{\"city\":\"Shanghai\"}"
                }
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let events =
            convert_non_streaming_response_with_marker_mode(&data, ReasoningMarkerMode::LegacyTags);

        assert_eq!(
            events.first().map(|event| event.event.as_str()),
            Some("message_start")
        );
        assert!(events.iter().any(|event| {
            event.event == "content_block_start"
                && event.data["content_block"]["type"] == "tool_use"
        }));
        assert_eq!(
            events
                .iter()
                .find(|event| event.event == "message_delta")
                .unwrap()
                .data["delta"]["stop_reason"],
            "tool_use"
        );
    }

    #[test]
    fn test_non_streaming_response_maps_custom_tool_call() {
        let data = json!({
            "id": "resp_1",
            "model": "gpt-5.3-codex",
            "status": "completed",
            "output": [
                {
                    "type": "custom_tool_call",
                    "call_id": "call_custom_1",
                    "name": "python",
                    "input": "print(\"hi\")\n"
                }
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let events = convert_non_streaming_response(&data);
        let tool_block = events
            .iter()
            .find(|event| {
                event.event == "content_block_start"
                    && event.data["content_block"]["type"] == "tool_use"
            })
            .expect("tool block");
        let stop = events
            .iter()
            .find(|event| event.event == "message_delta")
            .expect("message_delta");

        assert_eq!(tool_block.data["content_block"]["id"], "call_custom_1");
        assert_eq!(tool_block.data["content_block"]["name"], "python");
        assert_eq!(
            tool_input_delta_json(&events),
            json!({"input": "print(\"hi\")\n"})
        );
        assert_eq!(stop.data["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn test_non_streaming_response_maps_bash_custom_tool_call_as_freeform() {
        let data = json!({
            "id": "resp_1",
            "model": "gpt-5.3-codex",
            "status": "completed",
            "output": [
                {
                    "type": "custom_tool_call",
                    "call_id": "call_bash_1",
                    "name": "Bash",
                    "input": "git status --short"
                }
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let events = convert_non_streaming_response(&data);
        let tool_block = events
            .iter()
            .find(|event| {
                event.event == "content_block_start"
                    && event.data["content_block"]["type"] == "tool_use"
            })
            .expect("tool block");

        assert_eq!(tool_block.data["content_block"]["id"], "call_bash_1");
        assert_eq!(tool_block.data["content_block"]["name"], "Bash");
        assert_eq!(
            tool_input_delta_json(&events),
            json!({"input": "git status --short"})
        );
    }

    #[test]
    fn test_non_streaming_response_maps_tagged_output_text_to_thinking() {
        let data = json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "content": [{"type": "output_text", "text": "hello [thinking]plan[/thinking] world"}]
                }
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let events =
            convert_non_streaming_response_with_marker_mode(&data, ReasoningMarkerMode::LegacyTags);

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
    fn test_non_streaming_response_drops_unclosed_thinking_marker_in_output_text() {
        let data = json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": [{
                "type": "message",
                "content": [{"type": "output_text", "text": "visible [thinking]secret"}]
            }],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let events =
            convert_non_streaming_response_with_marker_mode(&data, ReasoningMarkerMode::LegacyTags);

        assert_eq!(text_deltas(&events), vec!["visible "]);
        assert!(!text_deltas(&events).join("").contains("secret"));
        assert!(thinking_deltas(&events).is_empty());
    }

    #[test]
    fn test_non_streaming_response_maps_refusal_reasoning_and_incomplete() {
        let data = json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "incomplete",
            "incomplete_details": {"reason": "max_tokens"},
            "output": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "checked constraints"}]
                },
                {
                    "type": "message",
                    "content": [{"type": "refusal", "refusal": "I can’t help with that."}]
                }
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let events = convert_non_streaming_response(&data);
        let stop = events
            .iter()
            .find(|event| event.event == "message_delta")
            .expect("message_delta");

        assert_eq!(thinking_deltas(&events), vec!["checked constraints"]);
        assert_eq!(text_deltas(&events), vec!["I can’t help with that."]);
        assert_eq!(stop.data["delta"]["stop_reason"], "max_tokens");
    }

    #[test]
    fn test_non_streaming_response_drops_blank_summary_comment_lines() {
        let data = json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": [{
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": "**Planning**\n\n<!-- -->"},
                    {"type": "summary_text", "text": "Keep <!-- --> inline"}
                ]
            }],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let events = convert_non_streaming_response(&data);

        assert_eq!(
            thinking_deltas(&events).join(""),
            "**Planning**\nKeep <!-- --> inline"
        );
    }

    #[test]
    fn test_non_streaming_response_prefers_reasoning_text_over_summary() {
        let data = json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": [{
                "type": "reasoning",
                "text": "full reasoning text",
                "summary": [{"type": "summary_text", "text": "summary text"}]
            }],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let events = convert_non_streaming_response(&data);

        assert_eq!(thinking_deltas(&events), vec!["full reasoning text"]);
    }

    #[test]
    fn test_stream_converter_preserves_read_empty_pages_from_done_arguments() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"type": "function_call", "call_id": "call_1", "name": "Read"}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "call_id": "call_1",
            "name": "Read",
            "arguments": "{\"file_path\":\"src/main.rs\",\"pages\":\"\"}"
        })));

        let arguments = events
            .iter()
            .find_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "input_json_delta")
                    .then(|| event.data["delta"]["partial_json"].as_str())
                    .flatten()
            })
            .expect("tool arguments");
        let arguments: Value = serde_json::from_str(arguments).expect("valid arguments");
        assert_eq!(arguments, json!({"file_path": "src/main.rs","pages":""}));
    }

    #[test]
    fn tool_arguments_are_opaque_even_for_read() {
        let mut c = ResponsesStreamConverter::new();
        let args = json!({"offset":123456789,"pages":"","file_path":"client-only"});
        let events=c.process_event(&json!({"type":"response.output_item.done","item":{"name":"Read","type":"function_call","arguments":args.to_string(),"call_id":"c"}}));
        assert_eq!(tool_input_delta_json(&events), args);
    }
    #[test]
    fn test_stream_converter_preserves_read_large_offset_before_tool_use() {
        let path = temp_read_fixture(1_113);
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();
        let arguments = json!({
            "file_path": path.to_string_lossy(),
            "offset": 5_206_854_u64,
            "limit": 5
        })
        .to_string();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"type": "function_call", "call_id": "call_1", "name": "Read"}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "call_id": "call_1",
            "name": "Read",
            "arguments": arguments
        })));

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
    fn test_stream_converter_preserves_bash_command_and_empty_strings() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = Vec::new();

        events.extend(converter.process_event(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "usage": null}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"type": "function_call", "call_id": "call_1", "name": "Bash"}
        })));
        events.extend(converter.process_event(&json!({
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "call_id": "call_1",
            "name": "Bash",
            "arguments": "{\"command\":\"git status --short\",\"description\":\"\",\"run_in_background\":false}"
        })));

        let arguments = events
            .iter()
            .find_map(|event| {
                (event.event == "content_block_delta"
                    && event.data["delta"]["type"] == "input_json_delta")
                    .then(|| event.data["delta"]["partial_json"].as_str())
                    .flatten()
            })
            .expect("tool arguments");
        assert_eq!(
            arguments,
            "{\"command\":\"git status --short\",\"description\":\"\",\"run_in_background\":false}"
        );
    }

    #[test]
    fn test_non_streaming_response_preserves_read_empty_pages_only() {
        let data = json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "Read",
                    "arguments": "{\"file_path\":\"src/main.rs\",\"pages\":\"\"}"
                },
                {
                    "type": "function_call",
                    "call_id": "call_2",
                    "name": "Bash",
                    "arguments": "{\"command\":\"git status --short\",\"description\":\"\"}"
                }
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });

        let events = convert_non_streaming_response(&data);
        let inputs = events
            .iter()
            .filter_map(|e| e.data["delta"]["partial_json"].as_str())
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(inputs[0], json!({"file_path":"src/main.rs","pages":""}));
        assert_eq!(
            inputs[1],
            json!({"command":"git status --short","description":""})
        );
    }

    fn valid_gpt_signature(seed: u8) -> String {
        let mut payload = vec![0_u8; 73];
        payload[0] = 0x80;
        payload[16] = seed;
        base64::engine::general_purpose::URL_SAFE.encode(payload)
    }

    fn assert_anthropic_block_lifecycle(events: &[SseEvent]) {
        let mut open = None;
        let mut stopped = false;
        let mut seen_indices = HashSet::new();
        for event in events {
            assert!(!stopped, "event emitted after message_stop: {event:?}");
            match event.event.as_str() {
                "content_block_start" => {
                    assert!(open.is_none(), "content blocks overlap");
                    let index = event.data["index"].as_u64().expect("block index");
                    assert!(seen_indices.insert(index), "block index reused");
                    open = Some(index);
                }
                "content_block_delta" => {
                    assert_eq!(
                        open,
                        event.data["index"].as_u64(),
                        "delta targets a block that is not open"
                    );
                }
                "content_block_stop" => {
                    assert_eq!(open, event.data["index"].as_u64());
                    open = None;
                }
                "message_delta" => assert!(open.is_none()),
                "message_stop" => {
                    assert!(open.is_none());
                    stopped = true;
                }
                _ => {}
            }
        }
    }

    #[test]
    fn signed_reasoning_round_trips_through_request_stream_and_non_stream() {
        let signature = valid_gpt_signature(7);
        let request: MessagesRequest = serde_json::from_value(json!({
            "model": "gpt-5",
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "thinking",
                    "thinking": "summary",
                    "signature": signature
                }]
            }]
        }))
        .unwrap();
        let body = convert_to_responses(&request).unwrap();
        assert_eq!(body["input"][0]["type"], "reasoning");
        assert_eq!(body["input"][0]["encrypted_content"], signature);

        let early_signature = valid_gpt_signature(8);
        let final_signature = valid_gpt_signature(9);
        let mut converter = ResponsesStreamConverter::new();
        let upstream = [
            json!({"type":"response.created","response":{"id":"resp_1","model":"gpt-5"}}),
            json!({
                "type":"response.output_item.added",
                "output_index":0,
                "item":{"type":"reasoning","encrypted_content":early_signature}
            }),
            json!({
                "type":"response.reasoning_summary_text.delta",
                "output_index":0,
                "summary_index":0,
                "delta":"summary"
            }),
            json!({
                "type":"response.output_item.done",
                "output_index":0,
                "item":{
                    "type":"reasoning",
                    "summary":[{"type":"summary_text","text":"summary"}],
                    "encrypted_content":final_signature
                }
            }),
            json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
        ];
        let events = upstream
            .iter()
            .flat_map(|event| converter.process_event(event))
            .collect::<Vec<_>>();
        assert_anthropic_block_lifecycle(&events);
        let signatures = events
            .iter()
            .filter_map(|event| event.data["delta"]["signature"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(signatures, vec![final_signature.as_str()]);

        let data = json!({
            "id":"resp_1",
            "model":"gpt-5",
            "status":"completed",
            "output":[{"type":"reasoning","summary":[],"encrypted_content":final_signature}],
            "usage":{}
        });
        let events = convert_non_streaming_response(&data);
        assert_anthropic_block_lifecycle(&events);
        assert!(events.iter().any(|event| {
            event.data["delta"]["type"] == "signature_delta"
                && event.data["delta"]["signature"] == final_signature
        }));
    }

    #[test]
    fn parallel_function_calls_are_serialized_and_deferred_text_is_replayed() {
        let mut converter = ResponsesStreamConverter::new();
        let upstream = [
            json!({"type":"response.created","response":{"id":"resp_1","model":"gpt-5"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"item_a","call_id":"call_a","name":"first"}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"item_b","call_id":"call_b","name":"second"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"item_b","delta":"{\"b\":2}"}),
            json!({"type":"response.output_text.delta","output_index":2,"content_index":0,"delta":"after tools"}),
            json!({"type":"response.function_call_arguments.done","call_id":"call_b","arguments":"{\"b\":2}"}),
            json!({"type":"response.function_call_arguments.done","call_id":"call_a","arguments":"{\"a\":1}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
        ];
        let events = upstream
            .iter()
            .flat_map(|event| converter.process_event(event))
            .collect::<Vec<_>>();
        assert_anthropic_block_lifecycle(&events);
        let block_types = events
            .iter()
            .filter_map(|event| {
                (event.event == "content_block_start")
                    .then(|| event.data["content_block"]["type"].as_str())
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(block_types, vec!["tool_use", "tool_use", "text"]);
    }

    #[test]
    fn function_block_waits_for_name_from_output_item_done() {
        let mut converter = ResponsesStreamConverter::new();
        let mut events = converter.process_event(&json!({
            "type":"response.created",
            "response":{"id":"resp_1","model":"gpt-5"}
        }));
        events.extend(converter.process_event(&json!({
            "type":"response.output_item.added",
            "output_index":0,
            "item":{"type":"function_call","id":"item_1","call_id":"call_1"}
        })));
        events.extend(converter.process_event(&json!({
            "type":"response.function_call_arguments.done",
            "item_id":"item_1",
            "arguments":"{\"path\":\"a\"}"
        })));
        assert!(
            !events
                .iter()
                .any(|event| { event.data["content_block"]["type"] == "tool_use" })
        );

        events.extend(converter.process_event(&json!({
            "type":"response.output_item.done",
            "output_index":0,
            "item":{
                "type":"function_call",
                "id":"item_1",
                "call_id":"call_1",
                "name":"Read",
                "arguments":"{\"path\":\"a\"}"
            }
        })));
        assert_anthropic_block_lifecycle(&events);
        let start = events
            .iter()
            .find(|event| event.data["content_block"]["type"] == "tool_use")
            .unwrap();
        assert_eq!(start.data["content_block"]["name"], "Read");
    }

    #[test]
    fn community_tool_reference_results_preserve_call_output_pairing() {
        // LiteLLM#36540 reports dropping the entire result when its content
        // includes tool_reference. Keep the call paired through this adapter.
        let request: MessagesRequest = serde_json::from_value(json!({
            "model":"gpt-5.5",
            "messages":[
                {"role":"user","content":"find a tool"},
                {"role":"assistant","content":[{"type":"tool_use","id":"toolu_search","name":"ToolSearch","input":{"query":"lookup"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_search","content":[
                    {"type":"text","text":"Available:"},
                    {"type":"tool_reference","tool_name":"lookup_record_001"}
                ]}]}
            ],
            "tools":[
                {"name":"ToolSearch","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},
                {"name":"lookup_record_001","defer_loading":true,"input_schema":{"type":"object","properties":{"query":{"type":"string"}}}}
            ]
        })).unwrap();
        let body = convert_to_responses(&request).unwrap();
        let input = body["input"].as_array().unwrap();
        let calls: Vec<_> = input
            .iter()
            .filter(|item| item["type"] == "function_call")
            .collect();
        let outputs: Vec<_> = input
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0]["call_id"], calls[0]["call_id"]);
        let output = outputs[0]["output"].to_string();
        assert!(output.contains("Available:"));
        assert!(output.contains("lookup_record_001"));
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "lookup_record_001"
                    && tool["parameters"]["properties"]["query"]["type"] == "string")
        );
    }

    #[test]
    fn request_maps_native_web_search_parallel_choice_effort_and_identifiers() {
        let long_name = "tool/".repeat(20);
        let request: MessagesRequest = serde_json::from_value(json!({
            "model":"gpt-5",
            "messages":[{"role":"user","content":"search"}],
            "thinking":{"type":"adaptive"},
            "output_config":{"effort":"low"},
            "tool_choice":{"type":"auto","disable_parallel_tool_use":true},
            "tools":[
                {
                    "type":"web_search_20250305",
                    "name":"web_search",
                    "allowed_domains":[" Example.COM ", "", "example.com"],
                    "blocked_domains":[],
                    "user_location":{"type":"approximate","country":"CN"}
                },
                {
                    "name":long_name,
                    "input_schema":{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object"}
                }
            ]
        }))
        .unwrap();
        let body = convert_to_responses(&request).unwrap();
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["tools"][0]["type"], "web_search");
        assert_eq!(
            body["tools"][0]["filters"]["allowed_domains"][0],
            "example.com"
        );
        assert_eq!(
            body["tools"][0]["filters"]["allowed_domains"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(body["tools"][0]["filters"].get("blocked_domains").is_none());
        assert_eq!(body["tools"][0]["user_location"]["country"], "CN");
        let mapped_name = body["tools"][1]["name"].as_str().unwrap();
        assert!(mapped_name.len() <= RESPONSES_IDENTIFIER_MAX_BYTES);
        assert!(
            body["tools"][1]["parameters"]
                .as_object()
                .unwrap()
                .contains_key("$schema")
        );
    }

    #[test]
    fn request_omits_empty_native_web_search_filters() {
        let request: MessagesRequest = serde_json::from_value(json!({
            "model":"gpt-5",
            "messages":[{"role":"user","content":"search"}],
            "tools":[{
                "type":"web_search_20250305",
                "name":"web_search",
                "allowed_domains":[],
                "blocked_domains":["", "   "]
            }]
        }))
        .unwrap();

        let body = convert_to_responses(&request).unwrap();

        assert_eq!(body["tools"][0]["type"], "web_search");
        assert!(body["tools"][0].get("filters").is_none());
    }

    #[test]
    fn request_preserves_normalized_native_web_search_blocklist() {
        let request: MessagesRequest = serde_json::from_value(json!({
            "model":"gpt-5",
            "messages":[{"role":"user","content":"search"}],
            "tools":[{
                "type":"web_search_20250305",
                "name":"web_search",
                "blocked_domains":[" Bad.Example ", "bad.example"]
            }]
        }))
        .unwrap();

        let body = convert_to_responses(&request).unwrap();

        assert_eq!(
            body["tools"][0]["filters"]["blocked_domains"],
            json!(["bad.example"])
        );
        assert!(body["tools"][0]["filters"].get("allowed_domains").is_none());
    }

    #[test]
    fn request_rejects_conflicting_native_web_search_filters() {
        let request: MessagesRequest = serde_json::from_value(json!({
            "model":"gpt-5",
            "messages":[{"role":"user","content":"search"}],
            "tools":[{
                "type":"web_search_20250305",
                "name":"web_search",
                "allowed_domains":["example.com"],
                "blocked_domains":["bad.example"]
            }]
        }))
        .unwrap();

        let error = convert_to_responses(&request).unwrap_err();

        assert!(matches!(error, ProviderError::InvalidRequest(_)));
        assert_eq!(
            error.to_string(),
            "invalid request: tools[0] cannot specify both allowed_domains and blocked_domains"
        );
    }

    #[test]
    fn request_rejects_malformed_native_web_search_filters() {
        let cases = [
            (
                json!({"allowed_domains":"example.com"}),
                "invalid request: tools[0].allowed_domains must be an array",
            ),
            (
                json!({"allowed_domains":["example.com", 42]}),
                "invalid request: tools[0].allowed_domains[1] must be a string",
            ),
        ];

        for (fields, expected) in cases {
            let mut tool = json!({
                "type":"web_search_20250305",
                "name":"web_search"
            });
            tool.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let request: MessagesRequest = serde_json::from_value(json!({
                "model":"gpt-5",
                "messages":[{"role":"user","content":"search"}],
                "tools":[tool]
            }))
            .unwrap();

            let error = convert_to_responses(&request).unwrap_err();

            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn request_replays_native_web_search_history_as_a_responses_output_item() {
        let request: MessagesRequest = serde_json::from_value(json!({
            "model":"gpt-5",
            "messages":[
                {
                    "role":"assistant",
                    "content":[
                        {
                            "type":"server_tool_use",
                            "id":"ws_1",
                            "name":"web_search",
                            "input":{"query":"rust"}
                        },
                        {
                            "type":"web_search_tool_result",
                            "tool_use_id":"ws_1",
                            "content":[{"type":"web_search_result","title":"Rust","url":"https://www.rust-lang.org/"}]
                        }
                    ]
                },
                {"role":"user","content":"continue"}
            ]
        }))
        .unwrap();
        let body = convert_to_responses(&request).unwrap();
        assert_eq!(body["input"][0]["type"], "web_search_call");
        assert_eq!(body["input"][0]["id"], "ws_1");
        assert_eq!(body["input"][0]["action"]["query"], "rust");
        assert_eq!(
            body["input"][0]["results"][0]["url"],
            "https://www.rust-lang.org/"
        );
    }

    #[test]
    fn non_streaming_web_search_maps_to_anthropic_server_blocks() {
        let data = json!({
            "id":"resp_1",
            "model":"gpt-5",
            "status":"completed",
            "output":[{
                "type":"web_search_call",
                "id":"ws_1",
                "action":{
                    "query":"rust",
                    "sources":[{"title":"Rust","url":"https://www.rust-lang.org/"}]
                }
            }],
            "usage":{}
        });
        let events = convert_non_streaming_response(&data);
        assert_anthropic_block_lifecycle(&events);
        let types = events
            .iter()
            .filter_map(|event| event.data["content_block"]["type"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(types, vec!["server_tool_use", "web_search_tool_result"]);
        assert!(events.iter().any(|event| {
            event.data["content_block"]["content"][0]["url"] == "https://www.rust-lang.org/"
        }));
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

    fn temp_read_fixture(lines: usize) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "aisub2api-read-fixture-{}-{}.txt",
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
