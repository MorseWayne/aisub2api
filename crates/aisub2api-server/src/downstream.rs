use aisub2api_core::ErrorResponse;
use aisub2api_protocol::SseEvent;
use aisub2api_providers::provider::{ProviderError, ProviderEvent, UpstreamErrorMetadata};
use axum::Json;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use aisub2api_protocol::Protocol;
#[cfg(test)]
mod chat_contract_tests;

#[derive(Debug, Clone)]
pub(crate) enum DownstreamProtocol {
    Anthropic,
    ChatCompletions(ChatCompletionsOptions),
    Responses(ResponsesOptions),
}

use aisub2api_protocol::output::*;
impl DownstreamProtocol {
    pub(crate) fn anthropic() -> Self {
        Self::Anthropic
    }

    pub(crate) fn chat_completions(model: impl Into<String>, include_usage: bool) -> Self {
        Self::ChatCompletions(ChatCompletionsOptions {
            model: model.into(),
            include_usage,
        })
    }

    pub(crate) fn responses(model: impl Into<String>, response_fields: Map<String, Value>) -> Self {
        Self::Responses(ResponsesOptions {
            model: model.into(),
            response_fields,
        })
    }

    pub(crate) fn target(&self) -> Protocol {
        match self {
            Self::Anthropic => Protocol::Messages,
            Self::ChatCompletions(_) => Protocol::Chat,
            Self::Responses(_) => Protocol::Responses,
        }
    }
    pub(crate) fn stream_encoder(&self) -> StreamEncoder {
        match self {
            Self::Anthropic => StreamEncoder::Anthropic,
            Self::ChatCompletions(options) => {
                StreamEncoder::Chat(Box::new(ChatStreamEncoder::new(options.clone())))
            }
            Self::Responses(options) => {
                StreamEncoder::Responses(ResponsesStreamEncoder::new(options.clone()))
            }
        }
    }

    pub(crate) fn non_stream_response(&self, mut events: Vec<ProviderEvent>) -> Response {
        match self {
            Self::Anthropic => {
                let normalized = message_frames(events);
                match crate::non_stream::response_from_events(&normalized) {
                    Some(message) => Json(message).into_response(),
                    None => protocol_error_response(
                        self,
                        StatusCode::BAD_GATEWAY,
                        &ErrorResponse::api_error("missing Messages response"),
                    ),
                }
            }
            Self::ChatCompletions(options) => {
                if let [ProviderEvent::Chat(e)] = events.as_mut_slice() {
                    e.data["model"] = json!(options.model);
                    return Json(e.data.take()).into_response();
                }
                match native_chat_completion_response(&events, options) {
                    Ok(Some(response)) => return Json(response).into_response(),
                    Err(message) => {
                        return openai_error_response(
                            StatusCode::BAD_GATEWAY,
                            message,
                            "server_error",
                            Some("upstream_stream_error"),
                            None,
                        );
                    }
                    Ok(None) => {}
                }
                let normalized = message_frames(events);
                let Some(message) = crate::non_stream::response_from_events(&normalized) else {
                    return protocol_error_response(
                        self,
                        StatusCode::BAD_GATEWAY,
                        &ErrorResponse::api_error("no response from provider"),
                    );
                };
                Json(chat_completion_response(options, &message)).into_response()
            }
            Self::Responses(options) => {
                if let Some(err) = events
                    .last()
                    .and_then(ProviderEvent::response)
                    .and_then(|e| aisub2api_providers::native_responses_error(&e.data))
                {
                    return provider_error_response(self, &err);
                }
                if let Some(response) = native_responses_response(&mut events, options) {
                    return Json(response).into_response();
                }
                protocol_error_response(
                    self,
                    StatusCode::BAD_GATEWAY,
                    &ErrorResponse::api_error("missing native Responses terminal"),
                )
            }
        }
    }
}

fn message_frames(events: Vec<ProviderEvent>) -> Vec<SseEvent> {
    events
        .into_iter()
        .filter_map(|e| {
            if let ProviderEvent::Messages(e) = e {
                Some(e)
            } else {
                None
            }
        })
        .collect()
}

pub(crate) enum StreamEncoder {
    Anthropic,
    Chat(Box<ChatStreamEncoder>),
    Responses(ResponsesStreamEncoder),
}

impl StreamEncoder {
    pub(crate) fn encode_provider_error(
        &mut self,
        error: &ProviderError,
        message: impl Into<String>,
    ) -> Vec<Vec<u8>> {
        let message = message.into();
        if let Self::Chat(encoder) = self
            && error.upstream_metadata().is_some()
        {
            let failure = OpenAiFailure::from_provider(error, true);
            return encoder.encode_error_fields(
                failure.message,
                failure.kind,
                failure.code.unwrap_or("upstream_stream_error"),
            );
        }
        if !matches!(self, Self::Anthropic) {
            return self.encode_error(message);
        }
        let error_type = match error.without_upstream_metadata() {
            ProviderError::Overloaded { .. } | ProviderError::PolicyCapacityUnavailable { .. } => {
                "overloaded_error"
            }
            ProviderError::RateLimited { .. } => "rate_limit_error",
            ProviderError::Authentication(_) => "authentication_error",
            ProviderError::InvalidRequest(_) | ProviderError::RequestTooLarge(_) => {
                "invalid_request_error"
            }
            ProviderError::ModelNotFound(_) => "not_found_error",
            _ => "api_error",
        };
        vec![format_anthropic_event(&SseEvent {
            event: "error".to_string(),
            data: json!({"type": "error", "error": {"type": error_type, "message": message}}),
        })]
    }

    pub(crate) fn failed(&self) -> bool {
        matches!(self,Self::Chat(c) if c.failed())
    }
    pub(crate) fn encode_event(&mut self, event: &ProviderEvent) -> Vec<Vec<u8>> {
        match (self, event) {
            (Self::Anthropic, ProviderEvent::Messages(e)) => vec![format_anthropic_event(e)],
            (Self::Chat(c), ProviderEvent::Responses(e)) => c.encode_native_event(e),
            (Self::Chat(c), ProviderEvent::Messages(e)) => c.encode_event(e),
            (Self::Chat(c), ProviderEvent::Chat(e)) => c.forward(e),
            (Self::Responses(c), ProviderEvent::Responses(e)) => c.encode_native_event(e),
            (encoder, _) => encoder.encode_error("unexpected upstream protocol"),
        }
    }
    pub(crate) fn encode_error(&mut self, message: impl Into<String>) -> Vec<Vec<u8>> {
        let message = message.into();
        match self {
            Self::Anthropic => vec![format_anthropic_event(&SseEvent {
                event: "error".to_string(),
                data: json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": message,
                    }
                }),
            })],
            Self::Chat(encoder) => encoder.encode_error(message),
            Self::Responses(encoder) => encoder.encode_error(message),
        }
    }

    pub(crate) fn finish(&mut self) -> Vec<Vec<u8>> {
        match self {
            Self::Anthropic => Vec::new(),
            Self::Chat(encoder) => encoder.finish(),
            Self::Responses(_) => Vec::new(),
        }
    }
}

pub(crate) fn protocol_error_response(
    protocol: &DownstreamProtocol,
    status: StatusCode,
    error: &ErrorResponse,
) -> Response {
    let api = match protocol {
        DownstreamProtocol::Anthropic => InferenceApi::Anthropic,
        DownstreamProtocol::ChatCompletions(_) | DownstreamProtocol::Responses(_) => {
            InferenceApi::OpenAi
        }
    };
    api.error_response(status, error)
}

#[derive(Clone, Copy)]
pub(crate) enum InferenceApi {
    Anthropic,
    OpenAi,
}

impl InferenceApi {
    pub(crate) fn error_response(self, status: StatusCode, error: &ErrorResponse) -> Response {
        match self {
            Self::Anthropic => (status, Json(error)).into_response(),
            Self::OpenAi => {
                let (error_type, code) = openai_error_mapping(&error.error.error_type);
                openai_error_response(status, &error.error.message, error_type, code, None)
            }
        }
    }
}

pub(crate) fn openai_error_response(
    status: StatusCode,
    message: &str,
    error_type: &str,
    code: Option<&str>,
    param: Option<&str>,
) -> Response {
    Json(json!({
        "error": {
            "message": message,
            "type": error_type,
            "param": param,
            "code": code,
        }
    }))
    .into_response_with_status(status)
}

pub(crate) fn provider_error_response(
    protocol: &DownstreamProtocol,
    error: &ProviderError,
) -> Response {
    if matches!(protocol, DownstreamProtocol::Anthropic) {
        unreachable!("Anthropic provider errors use the established route mapping");
    }

    let metadata = error.upstream_metadata();
    let failure = OpenAiFailure::from_provider(
        error,
        matches!(protocol, DownstreamProtocol::ChatCompletions(_)),
    );
    let mut response = openai_error_response(
        failure.status,
        &failure.message,
        failure.kind,
        failure.code,
        None,
    );
    if let Some(retry) = failure.should_retry {
        response.headers_mut().insert(
            "x-should-retry",
            HeaderValue::from_static(if retry { "true" } else { "false" }),
        );
    }
    if let Some(seconds) = failure.retry_after
        && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
    {
        response.headers_mut().insert("retry-after", value);
    }
    attach_upstream_error_headers(&mut response, metadata);
    if let Some(metadata) = metadata
        .filter(|m| is_gateway_spend(m) && matches!(protocol, DownstreamProtocol::Responses(_)))
    {
        for header in &metadata.headers {
            if header.name.starts_with("x-codex-")
                && let Ok(name) = HeaderName::from_bytes(header.name.as_bytes())
                && let Ok(value) = HeaderValue::from_str(&header.value)
            {
                response.headers_mut().insert(name, value);
            }
        }
    }
    if let Some(request_id) = metadata.and_then(|metadata| metadata.request_id.as_deref())
        && let Ok(value) = HeaderValue::from_str(request_id)
    {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

fn is_gateway_spend(meta: &UpstreamErrorMetadata) -> bool {
    matches!(meta.status, 200 | 429)
        && meta.error_type.as_deref() == Some("usage_limit_reached")
        && meta.code.as_deref() == Some("spend_limit_reached")
}

struct OpenAiFailure<'a> {
    status: StatusCode,
    kind: &'a str,
    code: Option<&'a str>,
    message: String,
    retry_after: Option<u64>,
    should_retry: Option<bool>,
}

impl<'a> OpenAiFailure<'a> {
    fn from_provider(error: &'a ProviderError, preserve_http_status: bool) -> Self {
        let metadata = error.upstream_metadata();
        let wire_code = metadata.and_then(|m| m.code.as_deref());
        let (status, response_error, retry_after, should_retry) =
            match error.without_upstream_metadata() {
                ProviderError::Authentication(message) => (
                    StatusCode::UNAUTHORIZED,
                    ErrorResponse::authentication(message),
                    None,
                    false,
                ),
                ProviderError::RateLimited { retry_after } => (
                    StatusCode::TOO_MANY_REQUESTS,
                    ErrorResponse::rate_limit("rate limited by upstream"),
                    *retry_after,
                    true,
                ),
                ProviderError::InvalidRequest(message) => (
                    StatusCode::BAD_REQUEST,
                    ErrorResponse::invalid_request(message),
                    None,
                    false,
                ),
                ProviderError::RequestTooLarge(message) => (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    ErrorResponse::invalid_request(message),
                    None,
                    false,
                ),
                ProviderError::ResponseTooLarge(message) => (
                    StatusCode::BAD_GATEWAY,
                    ErrorResponse::api_error(message),
                    None,
                    false,
                ),
                ProviderError::Overloaded {
                    message,
                    retry_after,
                } => (
                    overloaded_status(),
                    overloaded_error(message),
                    *retry_after,
                    true,
                ),
                ProviderError::PolicyCapacityUnavailable {
                    message,
                    retry_after,
                } => (
                    overloaded_status(),
                    overloaded_error(message),
                    *retry_after,
                    true,
                ),
                ProviderError::ModelNotFound(message) => (
                    StatusCode::NOT_FOUND,
                    ErrorResponse::not_found(message),
                    None,
                    false,
                ),
                ProviderError::Timeout => (
                    StatusCode::GATEWAY_TIMEOUT,
                    ErrorResponse::timeout("upstream request timed out"),
                    None,
                    true,
                ),
                ProviderError::UpstreamError { status, body } => {
                    let message = metadata
                        .and_then(|metadata| metadata.message.clone())
                        .unwrap_or_else(|| extract_upstream_error_message(body));
                    match *status {
                        400 => (
                            StatusCode::BAD_REQUEST,
                            ErrorResponse::invalid_request(&message),
                            None,
                            false,
                        ),
                        403 => (
                            StatusCode::FORBIDDEN,
                            ErrorResponse::permission(&message),
                            None,
                            false,
                        ),
                        422 => (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            ErrorResponse::invalid_request(&message),
                            None,
                            false,
                        ),
                        413 => (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            ErrorResponse::invalid_request(&message),
                            None,
                            false,
                        ),
                        status if is_retryable_upstream_error_status(status) => {
                            (overloaded_status(), overloaded_error(&message), None, true)
                        }
                        _ => (
                            StatusCode::BAD_GATEWAY,
                            ErrorResponse::api_error(&message),
                            None,
                            false,
                        ),
                    }
                }
                ProviderError::FlexUnavailable(message) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    ErrorResponse::api_error(message),
                    None,
                    false,
                ),
                ProviderError::ServiceUnavailable(message) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    ErrorResponse::api_error(message),
                    None,
                    true,
                ),
                ProviderError::Network(message) => (
                    StatusCode::BAD_GATEWAY,
                    ErrorResponse::api_error(&format!("network error: {message}")),
                    None,
                    true,
                ),
                ProviderError::WithUpstreamMetadata { .. } => unreachable!(),
            };

        let wire_status = metadata
            .and_then(|m| StatusCode::from_u16(m.status).ok())
            .filter(|s| s.is_client_error() || s.is_server_error());
        let gateway_spend = metadata.is_some_and(is_gateway_spend);
        let spend = gateway_spend
            || (wire_status.is_none_or(|s| s == StatusCode::TOO_MANY_REQUESTS)
                && wire_code.is_some_and(aisub2api_providers::http::is_spend_limit_code));
        let terminal_quota = wire_status == Some(StatusCode::TOO_MANY_REQUESTS)
            && matches!(
                error.without_upstream_metadata(),
                ProviderError::InvalidRequest(_)
            );
        let keep_status = preserve_http_status
            || (wire_code == Some("context_length_exceeded")
                && wire_status == Some(StatusCode::BAD_REQUEST));
        let effective_status = if spend {
            StatusCode::TOO_MANY_REQUESTS
        } else if keep_status {
            wire_status.unwrap_or(status)
        } else {
            status
        };
        let (mut kind, default_code) = openai_error_mapping(&response_error.error.error_type);
        if gateway_spend {
            kind = "usage_limit_reached";
        } else if spend || (preserve_http_status && terminal_quota) {
            kind = "rate_limit_error";
        }
        let forbid_retry = spend
            || terminal_quota
            || matches!(
                error.without_upstream_metadata(),
                ProviderError::FlexUnavailable(_)
                    | ProviderError::UpstreamError { status: 403, .. }
            )
            || metadata.is_some_and(|m| {
                m.headers
                    .iter()
                    .any(|h| h.name == "x-should-retry" && h.value.eq_ignore_ascii_case("false"))
            });
        let message = metadata
            .filter(|_| gateway_spend)
            .and_then(|m| m.message.clone())
            .unwrap_or(response_error.error.message);
        Self {
            status: effective_status,
            kind,
            code: wire_code.or(default_code),
            message,
            retry_after,
            should_retry: if forbid_retry {
                Some(false)
            } else {
                should_retry.then_some(true)
            },
        }
    }
}

trait JsonStatusResponse {
    fn into_response_with_status(self, status: StatusCode) -> Response;
}

impl JsonStatusResponse for Json<Value> {
    fn into_response_with_status(self, status: StatusCode) -> Response {
        (status, self).into_response()
    }
}

fn openai_error_mapping(error_type: &str) -> (&'static str, Option<&'static str>) {
    match error_type {
        "authentication_error" => ("invalid_request_error", Some("invalid_api_key")),
        "request_too_large" => ("invalid_request_error", Some("request_too_large")),
        "permission_error" => ("permission_error", None),
        "rate_limit_error" => ("rate_limit_error", Some("rate_limit_exceeded")),
        "invalid_request_error" => ("invalid_request_error", None),
        "not_found_error" => ("invalid_request_error", Some("model_not_found")),
        "overloaded_error" => ("server_error", Some("server_overloaded")),
        "timeout_error" => ("server_error", Some("upstream_timeout")),
        _ => ("server_error", None),
    }
}

fn overloaded_status() -> StatusCode {
    StatusCode::from_u16(529).unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
}

fn overloaded_error(message: &str) -> ErrorResponse {
    ErrorResponse {
        r#type: "error".to_string(),
        error: aisub2api_core::AnthropicError {
            error_type: "overloaded_error".to_string(),
            message: message.to_string(),
        },
    }
}

fn is_retryable_upstream_error_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 500..=599)
}

fn extract_upstream_error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| {
            if body.trim().is_empty() {
                "upstream unavailable".to_string()
            } else {
                body.to_string()
            }
        })
}

fn attach_upstream_error_headers(
    response: &mut Response,
    metadata: Option<&UpstreamErrorMetadata>,
) {
    let Some(metadata) = metadata else {
        return;
    };
    if let Ok(value) = HeaderValue::from_str(&metadata.status.to_string()) {
        response.headers_mut().insert("x-upstream-status", value);
    }
    if let Some(request_id) = metadata.request_id.as_deref()
        && let Ok(value) = HeaderValue::from_str(request_id)
    {
        response
            .headers_mut()
            .insert("x-upstream-request-id", value);
    }
    if let Some(seconds) = metadata.retry_after
        && !response.headers().contains_key("retry-after")
        && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
    {
        response.headers_mut().insert("retry-after", value);
    }
}

#[cfg(test)]
mod tests {
    use aisub2api_protocol::SseEvent;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn native_responses_preserves_terminal_http_error_codes_and_statuses() {
        for (status, code, error) in [
            (
                429,
                "api_key_spend_limit_exceeded",
                ProviderError::InvalidRequest("fixture".into()),
            ),
            (
                400,
                "context_length_exceeded",
                ProviderError::RequestTooLarge("fixture".into()),
            ),
            (
                403,
                "invalid_workspace_selected",
                ProviderError::UpstreamError {
                    status: 403,
                    body: "fixture".into(),
                },
            ),
        ] {
            let error = error.with_upstream_metadata(UpstreamErrorMetadata {
                status,
                code: Some(code.into()),
                request_id: Some("req-test".into()),
                ..Default::default()
            });
            let protocol = DownstreamProtocol::responses("model", Default::default());
            let response = provider_error_response(&protocol, &error);
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(response.headers()["x-request-id"], "req-test");
            if status != 400 {
                assert_eq!(response.headers()["x-should-retry"], "false");
            }
            let data = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(body["error"]["code"], code);
        }
    }

    #[test]
    fn anthropic_stream_provider_errors_keep_type_and_safe_message() {
        let errors = [
            (
                ProviderError::Overloaded {
                    message: "busy".into(),
                    retry_after: Some(2),
                },
                "overloaded_error",
            ),
            (
                ProviderError::PolicyCapacityUnavailable {
                    message: "capacity".into(),
                    retry_after: None,
                },
                "overloaded_error",
            ),
            (
                ProviderError::RateLimited { retry_after: None },
                "rate_limit_error",
            ),
            (
                ProviderError::InvalidRequest("policy".into()),
                "invalid_request_error",
            ),
            (ProviderError::Network("disconnected".into()), "api_error"),
        ];
        for (error, error_type) in errors {
            let error = error.with_upstream_metadata(UpstreamErrorMetadata {
                status: 503,
                body_preview: Some("private upstream diagnostics".into()),
                ..Default::default()
            });
            let frames =
                StreamEncoder::Anthropic.encode_provider_error(&error, "client-facing message");
            assert_eq!(frames.len(), 1);
            let frame = std::str::from_utf8(&frames[0]).unwrap();
            let data = frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(data).unwrap(),
                json!({
                    "type": "error", "error": {"type": error_type, "message": "client-facing message"}
                })
            );
        }
    }

    fn text_events() -> Vec<SseEvent> {
        vec![
            SseEvent {
                event: "message_start".to_string(),
                data: json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_test",
                        "type": "message",
                        "role": "assistant",
                        "content": [],
                        "model": "upstream-model",
                        "stop_reason": null,
                        "usage": {"input_tokens": 4, "output_tokens": 0}
                    }
                }),
            },
            SseEvent {
                event: "content_block_start".to_string(),
                data: json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "text", "text": ""}
                }),
            },
            SseEvent {
                event: "content_block_delta".to_string(),
                data: json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": "hello"}
                }),
            },
            SseEvent {
                event: "content_block_stop".to_string(),
                data: json!({"type": "content_block_stop", "index": 0}),
            },
            SseEvent {
                event: "message_delta".to_string(),
                data: json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "end_turn"},
                    "usage": {"output_tokens": 2}
                }),
            },
            SseEvent {
                event: "message_stop".to_string(),
                data: json!({"type": "message_stop"}),
            },
        ]
    }

    fn native_text_delta_events_with_empty_terminal_output() -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::Responses(SseEvent {
                event: "response.output_text.delta".to_string(),
                data: json!({
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": "hello"
                }),
            }),
            ProviderEvent::Responses(SseEvent {
                event: "response.completed".to_string(),
                data: json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_empty_terminal",
                        "object": "response",
                        "model": "upstream-model",
                        "status": "completed",
                        "output": [],
                        "usage": {
                            "input_tokens": 4,
                            "output_tokens": 2,
                            "total_tokens": 6
                        }
                    }
                }),
            }),
        ]
    }

    #[test]
    fn chat_stream_uses_requested_model_and_done_marker() {
        let mut encoder =
            DownstreamProtocol::chat_completions("client-model", true).stream_encoder();
        let frames = text_events()
            .iter()
            .flat_map(|event| encoder.encode_event(&event.clone().into()))
            .collect::<Vec<_>>();
        let body = String::from_utf8(frames.concat()).unwrap();

        assert!(body.contains("\"model\":\"client-model\""));
        assert!(body.contains("\"content\":\"hello\""));
        assert!(body.contains("\"prompt_tokens\":4"));
        assert!(body.ends_with("data: [DONE]\n\n"));
    }

    #[test]
    fn native_stream_never_invents_an_id_or_success_on_disconnect() {
        let mut encoder = DownstreamProtocol::responses("client", Map::new()).stream_encoder();
        let mut frames = native_text_delta_events_with_empty_terminal_output();
        let delta = encoder.encode_event(&frames.remove(0));
        assert_eq!(delta.len(), 1);
        assert!(encoder.finish().is_empty());
    }

    #[test]
    fn responses_stream_preserves_native_web_search_events() {
        let mut encoder =
            DownstreamProtocol::responses("client-model", Map::new()).stream_encoder();
        let event = ProviderEvent::Responses(SseEvent {
            event: "response.output_item.added".to_string(),
            data: json!({
                "type": "response.output_item.added",
                "output_index": 2,
                "sequence_number": 17,
                "item": {
                    "id": "ws_native",
                    "type": "web_search_call",
                    "status": "in_progress",
                    "action": {"type": "search", "query": "rust"}
                }
            }),
        });

        let reasoning = ProviderEvent::Responses(SseEvent {
            event: "response.reasoning_text.delta".to_string(),
            data: json!({
                "type": "response.reasoning_text.delta",
                "item_id": "rs_native",
                "output_index": 3,
                "content_index": 0,
                "delta": "reasoning"
            }),
        });
        let mut frames = encoder.encode_event(&event);
        frames.extend(encoder.encode_event(&reasoning));
        let body = String::from_utf8(frames.concat()).unwrap();
        assert!(body.contains("event: response.output_item.added"));
        assert!(body.contains("\"type\":\"web_search_call\""));
        assert!(body.contains("\"sequence_number\":17"));
        assert!(body.contains("event: response.reasoning_text.delta"));
        assert!(body.contains("\"sequence_number\":18"));
        assert!(!body.contains("\"type\":\"function_call\""));
    }

    #[test]
    fn chat_stream_reads_parallel_native_tool_events_without_anthropic_serialization() {
        let mut encoder =
            DownstreamProtocol::chat_completions("client-model", true).stream_encoder();
        let provider_events = [
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "function_call", "call_id": "call_a", "name": "first"}
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": {"type": "function_call", "call_id": "call_b", "name": "second"}
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 1,
                "delta": "{\"b\":2}"
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "delta": "{\"a\":1}"
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 2,
                "item": {"type": "function_call", "id": "fc_c"}
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 2,
                "item": {
                    "type": "function_call",
                    "call_id": "call_c",
                    "name": "third",
                    "arguments": "{\"c\":3}"
                }
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "usage": {
                        "input_tokens": 10,
                        "input_tokens_details": {"cached_tokens": 3},
                        "output_tokens": 5,
                        "output_tokens_details": {"reasoning_tokens": 2}
                    }
                }
            }),
        ]
        .map(|data| {
            ProviderEvent::Responses(SseEvent {
                event: data["type"].as_str().unwrap().to_string(),
                data,
            })
        });
        let mut frames = Vec::new();
        for event in &provider_events {
            frames.extend(encoder.encode_event(event));
        }
        frames.extend(encoder.finish());
        let body = String::from_utf8(frames.concat()).unwrap();
        let chunks = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|line| *line != "[DONE]")
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        let tool_calls = chunks
            .iter()
            .flat_map(|chunk| {
                chunk["choices"][0]["delta"]["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
            })
            .collect::<Vec<_>>();

        assert!(tool_calls.iter().any(|call| {
            call["index"] == 0 && call["id"] == "call_a" && call["function"]["name"] == "first"
        }));
        assert!(tool_calls.iter().any(|call| {
            call["index"] == 1 && call["id"] == "call_b" && call["function"]["name"] == "second"
        }));
        assert!(
            tool_calls
                .iter()
                .any(|call| { call["index"] == 1 && call["function"]["arguments"] == "{\"b\":2}" })
        );
        assert!(
            tool_calls
                .iter()
                .any(|call| { call["index"] == 0 && call["function"]["arguments"] == "{\"a\":1}" })
        );
        assert!(tool_calls.iter().any(|call| {
            call["index"] == 2 && call["id"] == "call_c" && call["function"]["name"] == "third"
        }));
        assert!(
            tool_calls
                .iter()
                .any(|call| { call["index"] == 2 && call["function"]["arguments"] == "{\"c\":3}" })
        );
        assert!(body.contains("\"finish_reason\":\"tool_calls\""));
        assert!(body.contains("\"prompt_tokens\":10"));
        assert!(body.contains("\"reasoning_tokens\":2"));
    }

    #[test]
    fn native_non_stream_response_preserves_items_and_applies_client_fields() {
        let output = json!([
            {
                "id": "rs_native",
                "type": "reasoning",
                "status": "completed",
                "summary": [],
                "encrypted_content": "signed"
            },
            {
                "id": "ws_native",
                "type": "web_search_call",
                "status": "completed",
                "action": {
                    "type": "search",
                    "query": "rust",
                    "sources": [{"title": "Rust", "url": "https://rust-lang.org"}]
                }
            },
            {
                "id": "fc_a",
                "type": "function_call",
                "status": "completed",
                "call_id": "call_a",
                "name": "first",
                "arguments": "{}"
            },
            {
                "id": "fc_b",
                "type": "function_call",
                "status": "completed",
                "call_id": "call_b",
                "name": "second",
                "arguments": "{}"
            }
        ]);
        let event = ProviderEvent::Responses(SseEvent {
            event: "response.completed".to_string(),
            data: json!({
                "type": "response.completed",
                "sequence_number": 23,
                "response": {
                    "id": "resp_native",
                    "object": "response",
                    "model": "upstream-model",
                    "status": "completed",
                    "parallel_tool_calls": true,
                    "output": output,
                    "usage": {"input_tokens": 4, "output_tokens": 8, "total_tokens": 12}
                }
            }),
        });
        let options = ResponsesOptions {
            model: "client-model".to_string(),
            response_fields: Map::from_iter([(
                "parallel_tool_calls".to_string(),
                Value::Bool(false),
            )]),
        };

        let response = native_responses_response(&mut vec![event], &options).unwrap();
        assert_eq!(response["id"], "resp_native");
        assert_eq!(response["model"], "client-model");
        assert_eq!(response["parallel_tool_calls"], false);
        assert_eq!(response["output"], output);
    }

    #[test]
    fn native_non_stream_response_preserves_empty_output_without_known_items() {
        let mut events = native_text_delta_events_with_empty_terminal_output();
        let options = ResponsesOptions {
            model: "client-model".to_string(),
            response_fields: Map::new(),
        };

        let response = native_responses_response(&mut events, &options).unwrap();

        assert_eq!(response["id"], "resp_empty_terminal");
        assert_eq!(response["model"], "client-model");
        assert_eq!(response["status"], "completed");
        assert_eq!(response["usage"]["input_tokens"], 4);
        assert_eq!(response["output"], json!([]));
    }

    #[test]
    fn native_non_stream_chat_preserves_parallel_tool_calls_and_reasoning() {
        let event = ProviderEvent::Responses(SseEvent {
            event: "response.completed".to_string(),
            data: json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [
                        {
                            "type": "reasoning",
                            "summary": [{"type": "summary_text", "text": "summary"}]
                        },
                        {
                            "type": "function_call",
                            "call_id": "call_a",
                            "name": "first",
                            "arguments": "{\"a\":1}"
                        },
                        {
                            "type": "function_call",
                            "call_id": "call_b",
                            "name": "second",
                            "arguments": "{\"b\":2}"
                        }
                    ],
                    "usage": {
                        "input_tokens": 10,
                        "input_tokens_details": {"cached_tokens": 3},
                        "output_tokens": 5,
                        "output_tokens_details": {"reasoning_tokens": 2}
                    }
                }
            }),
        });
        let response = native_chat_completion_response(
            &[event],
            &ChatCompletionsOptions {
                model: "client-model".to_string(),
                include_usage: false,
            },
        )
        .unwrap()
        .unwrap();

        assert_eq!(response["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            response["choices"][0]["message"]["reasoning_content"],
            "summary"
        );
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["id"],
            "call_a"
        );
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][1]["id"],
            "call_b"
        );
        assert_eq!(response["usage"]["prompt_tokens"], 10);
        assert_eq!(
            response["usage"]["completion_tokens_details"]["reasoning_tokens"],
            2
        );
    }

    #[test]
    fn native_non_stream_chat_reconstructs_empty_terminal_output_from_deltas() {
        let events = native_text_delta_events_with_empty_terminal_output();

        let response = native_chat_completion_response(
            &events,
            &ChatCompletionsOptions {
                model: "client-model".to_string(),
                include_usage: false,
            },
        )
        .unwrap()
        .unwrap();

        assert_eq!(response["model"], "client-model");
        assert_eq!(response["choices"][0]["message"]["content"], "hello");
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
        assert_eq!(response["usage"]["prompt_tokens"], 4);
        assert_eq!(response["usage"]["completion_tokens"], 2);
    }

    #[test]
    fn non_stream_chat_maps_tools_and_usage() {
        let mut events = text_events();
        events.insert(
            4,
            SseEvent {
                event: "content_block_start".to_string(),
                data: json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {
                        "type": "tool_use",
                        "id": "call_1",
                        "name": "lookup",
                        "input": {"q": "rust"}
                    }
                }),
            },
        );
        events.insert(
            5,
            SseEvent {
                event: "content_block_stop".to_string(),
                data: json!({"type": "content_block_stop", "index": 1}),
            },
        );

        let message = crate::non_stream::response_from_events(&events).unwrap();
        let response = chat_completion_response(
            &ChatCompletionsOptions {
                model: "client-model".to_string(),
                include_usage: false,
            },
            &message,
        );

        assert_eq!(response["model"], "client-model");
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "lookup"
        );
        assert_eq!(response["usage"]["prompt_tokens"], 4);
        assert_eq!(response["usage"]["completion_tokens"], 2);
    }

    #[test]
    fn openai_error_shape_has_no_anthropic_wrapper() {
        let response = protocol_error_response(
            &DownstreamProtocol::chat_completions("model", false),
            StatusCode::UNAUTHORIZED,
            &ErrorResponse::authentication("bad key"),
        );
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
