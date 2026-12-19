use aisub2api_engine::{
    ExecutionPlan,
    execution::{Execution, Limits as StreamResponseConfig},
};
use aisub2api_protocol::{Inbound, Protocol, lifecycle::Outcome};
use std::convert::Infallible;
use std::sync::{Arc, Mutex as StdMutex};

use aisub2api_config::settings::{
    ModelReasoningEffort, ProviderType, REASONING_MARKER_MODE_EXTRA_KEY, ReasoningMarkerMode,
};
use aisub2api_core::*;
use aisub2api_protocol::SseEvent;
use aisub2api_protocol::messages::*;
use aisub2api_providers::chatgpt::{CLAUDE_CODE_CONTEXT_1M_BETA, VIRTUAL_CONTEXT_1M_EXTRA_KEY};
use aisub2api_providers::provider::{
    Provider, ProviderError, ProviderEvent, ProviderRequestMetadata, ProviderRequestObserver,
    ProviderRequestObserverEvent, ProviderRequestObserverEventKind, ProviderUsageMetadata,
    UpstreamErrorMetadata,
};
use axum::Json;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State, rejection::JsonRejection};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
#[cfg(test)]
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};

use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::MissedTickBehavior;
use tracing::{Instrument, error, info, warn};
use uuid::Uuid;

use crate::app::{
    AppState, ConcurrencyAcquireError, ConcurrencyLimiter, RequestObservabilityEvent,
    RequestPayloadStats, TokenUsage,
};
use crate::downstream::{
    DownstreamProtocol, InferenceApi, openai_error_response, protocol_error_response,
    provider_error_response,
};
use crate::persistence::CompletedUsageRecord;

const SSE_HEARTBEAT_FRAME: &[u8] = b": ping\n\n";
fn check_auth(headers: &HeaderMap, auth_token: &str) -> bool {
    if auth_token.is_empty() {
        return true;
    }
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok())
        && key == auth_token
    {
        return true;
    }
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok())
        && let Some(token) = auth.strip_prefix("Bearer ")
        && token == auth_token
    {
        return true;
    }
    false
}

fn attach_client_session_metadata(request: &mut MessagesRequest, headers: &HeaderMap) {
    if request_has_stable_client_session(request) {
        return;
    }
    let Some(session_id) = client_session_id_from_headers(headers) else {
        return;
    };
    request
        .extra
        .insert("client_session_id".to_string(), json!(session_id));
}
fn attach_virtual_context_metadata(request: &mut MessagesRequest, headers: &HeaderMap) {
    let virtual_context = headers
        .get_all("anthropic-beta")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|betas| {
            betas
                .split(',')
                .map(str::trim)
                .any(|beta| beta == CLAUDE_CODE_CONTEXT_1M_BETA)
        });
    if virtual_context {
        request
            .extra
            .insert(VIRTUAL_CONTEXT_1M_EXTRA_KEY.to_string(), Value::Bool(true));
    }
}

fn request_has_stable_client_session(request: &MessagesRequest) -> bool {
    const KEYS: &[&str] = &["session_id", "client_session_id", "x-client-session-id"];
    KEYS.iter().any(|key| {
        request.extra.get(*key).and_then(Value::as_str).is_some()
            || request
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get(*key))
                .and_then(Value::as_str)
                .is_some()
    })
}

fn client_session_id_from_headers(headers: &HeaderMap) -> Option<String> {
    const HEADER_NAMES: &[&str] = &[
        "x-client-session-id",
        "x-claude-session-id",
        "x-session-id",
        "session-id",
        "session_id",
        "x-client-conversation-id",
        "x-claude-conversation-id",
        "x-client-thread-id",
        "x-claude-thread-id",
    ];
    HEADER_NAMES.iter().find_map(|name| {
        headers
            .get(*name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    })
}

/// Check authorization header against admin token.
fn check_admin_auth(headers: &HeaderMap, admin_token: &str) -> bool {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let provided = auth.strip_prefix("Bearer ").unwrap_or(auth);
    provided == admin_token
}

/// GET /health
pub async fn health() -> &'static str {
    "ok"
}

/// Authenticate before buffering, and use one settings snapshot for this body.
pub(crate) async fn read_inference_json<T: serde::de::DeserializeOwned>(
    state: &AppState,
    mut request: Request,
    api: InferenceApi,
) -> Result<(T, u64), Box<Response>> {
    let start = std::time::Instant::now();
    let (limit, generation) = {
        let settings = state.settings.read().await;
        if !check_auth(request.headers(), &settings.server.auth_token) {
            state.metrics.record_request();
            record_request_error(state, start);
            return Err(Box::new(api.error_response(
                StatusCode::UNAUTHORIZED,
                &ErrorResponse::authentication("invalid API key"),
            )));
        }
        (
            settings.limits.max_request_body_bytes,
            state.generation.load(std::sync::atomic::Ordering::Acquire),
        )
    };
    DefaultBodyLimit::max(limit).apply(&mut request);
    let path = request.uri().path().to_owned();
    let declared_bytes = request
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    match Json::<T>::from_request(request, state).await {
        Ok(Json(value)) => Ok((value, generation)),
        Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            state.metrics.record_request();
            record_request_error(state, start);
            warn!(
                path,
                limit, declared_bytes, "Inference request body exceeded ingress limit"
            );
            let message = format!(
                "Request body exceeds the aisub2api limit of {limit} bytes (limits.max_request_body_bytes)"
            );
            Err(Box::new(api.error_response(
                error.status(),
                &ErrorResponse::request_too_large(&message),
            )))
        }
        Err(error) => Err(Box::new(match api {
            InferenceApi::Anthropic => error.into_response(),
            InferenceApi::OpenAi => {
                let code = match error {
                    JsonRejection::JsonSyntaxError(_) | JsonRejection::JsonDataError(_) => {
                        Some("invalid_json")
                    }
                    JsonRejection::MissingJsonContentType(_) => Some("unsupported_media_type"),
                    _ => None,
                };
                openai_error_response(
                    error.status(),
                    &error.body_text(),
                    "invalid_request_error",
                    code,
                    None,
                )
            }
        })),
    }
}

/// POST /v1/messages — Anthropic Messages API proxy
pub async fn messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let (raw, generation): (Value, u64) =
        match read_inference_json(&state, request, InferenceApi::Anthropic).await {
            Ok(request) => request,
            Err(response) => return *response,
        };
    let request = match <MessagesRequest as serde::Deserialize>::deserialize(&raw) {
        Ok(m) => m,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &ErrorResponse::invalid_request(&e.to_string()),
            );
        }
    };
    execute(
        state,
        headers,
        generation,
        Inbound::Messages(Box::new(request), Some(raw)),
        DownstreamProtocol::anthropic(),
    )
    .await
}

pub(crate) async fn execute(
    state: AppState,
    headers: HeaderMap,
    generation: u64,
    mut input: Inbound,
    protocol: DownstreamProtocol,
) -> Response {
    let start = std::time::Instant::now();
    let request_id = Uuid::new_v4().to_string();
    let stream = input.stream();
    let native = input.protocol() == Protocol::Responses;
    state.metrics.record_request();
    let request_permit = match acquire_request_permit(&state, start, &protocol).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let settings = {
        let snapshot = state.settings.read().await;
        if generation != state.generation.load(std::sync::atomic::Ordering::Acquire) {
            record_request_error(&state, start);
            return protocol_error_response(
                &protocol,
                StatusCode::SERVICE_UNAVAILABLE,
                &ErrorResponse::api_error("routing configuration changed while waiting"),
            );
        }
        snapshot.clone()
    };
    let mut stream_config = stream_limits(&settings);
    let intent = match &input {
        Inbound::Messages(m, _) => request_intent(m),
        Inbound::Chat(b) | Inbound::Responses(b) => {
            b.pointer("/metadata/intent").and_then(Value::as_str)
        }
    };
    let model = settings.resolve_model_with_intent(input.model(), intent);
    let provider_id = model.provider_id.clone();
    let config = settings.providers.get(&provider_id);
    stream_config.marker_mode = model
        .reasoning_marker_mode
        .or_else(|| config.map(|c| c.reasoning_markers))
        .unwrap_or_default();
    let kind = config
        .map(|c| c.resolve_type(&provider_id))
        .unwrap_or_else(|| ProviderType::parse(&provider_id));
    let provider = match get_provider(&state, &provider_id).await {
        Ok(p) => p,
        Err(e) => {
            record_request_error(&state, start);
            return protocol_error_response(
                &protocol,
                StatusCode::NOT_FOUND,
                &ErrorResponse::not_found(&format!("provider not available: {e}")),
            );
        }
    };
    let provider_permit =
        match acquire_provider_permit(&state, &provider_id, start, &protocol).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    if settings.log.raw_api_payloads {
        let (path, body) = match &input {
            Inbound::Messages(m, _) => {
                ("/v1/messages", serde_json::to_value(m).unwrap_or_default())
            }
            Inbound::Chat(v) => ("/v1/chat/completions", v.clone()),
            Inbound::Responses(v) => ("/v1/responses", v.clone()),
        };
        aisub2api_providers::log_raw_api_payload(
            "downstream_request",
            &provider_id,
            path,
            Some(&request_id),
            &body,
        );
    }
    let (initiator, protocol_headers, payload_stats) = match &mut input {
        Inbound::Messages(m, _) => {
            let initiator = resolve_request_initiator(&settings, &provider_id, m);
            let before = std::mem::replace(&mut m.model, model.upstream_model.clone());
            configure_messages(m, &headers, &kind);
            apply_alias_reasoning_effort(m, model.reasoning_effort);
            apply_reasoning_marker_mode(m, &kind, stream_config.marker_mode);
            info!(
                initiator,
                requested_model = before,
                provider = provider_id,
                model = m.model,
                "Bound Messages route"
            );
            let stats = if settings.observability.enabled {
                request_payload_stats(m)
            } else {
                Default::default()
            };
            (
                initiator,
                anthropic_messages_request_headers(&headers, &kind),
                stats,
            )
        }
        Inbound::Chat(body) | Inbound::Responses(body) => {
            let initiator = responses_request_initiator(&headers, body);
            let obj = body.as_object_mut().expect("validated OpenAI document");
            obj.insert("model".into(), json!(model.upstream_model));
            if native {
                apply_responses_alias_reasoning_effort(obj, model.reasoning_effort);
                if kind == ProviderType::ChatGPT
                    && !obj.contains_key("prompt_cache_key")
                    && let Some(id) = client_session_id_from_headers(&headers)
                {
                    obj.insert(
                        "prompt_cache_key".into(),
                        json!(aisub2api_providers::chatgpt::native_session_cache_key(
                            &provider_id,
                            &settings.server.auth_token,
                            &id
                        )),
                    );
                }
            } else {
                if let Some(effort) = model
                    .reasoning_effort
                    .and_then(ModelReasoningEffort::request_value)
                {
                    obj.insert("reasoning_effort".into(), json!(effort));
                }
                if kind == ProviderType::ChatGPT
                    && let Some(id) = client_session_id_from_headers(&headers)
                    && let Some(meta) = obj
                        .entry("metadata")
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                {
                    meta.entry("session_id").or_insert(json!(id));
                }
            }
            let stats = if settings.observability.enabled {
                responses_payload_stats(body)
            } else {
                Default::default()
            };
            (
                initiator,
                if native {
                    native_responses_request_headers(&headers)
                } else {
                    HeaderMap::new()
                },
                stats,
            )
        }
    };
    // A reload may have retired this binding while the request waited for
    // a permit. Do not mix a previous route with the next provider instance.
    if state.generation.load(std::sync::atomic::Ordering::Acquire) != generation {
        record_request_error(&state, start);
        return protocol_error_response(
            &protocol,
            StatusCode::SERVICE_UNAVAILABLE,
            &ErrorResponse::api_error("routing configuration changed before dispatch"),
        );
    }
    let cached_model = state
        .provider_registry
        .read()
        .await
        .cached_models(&provider_id)
        .and_then(|models| models.iter().find(|m| m.model_id == input.model()))
        .cloned();
    let plan = match ExecutionPlan::bind_with_model(
        provider.as_ref(),
        input,
        protocol_headers,
        cached_model.as_ref(),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            record_request_error(&state, start);
            return provider_error_for_protocol(&protocol, &e);
        }
    };
    if generation != state.generation.load(std::sync::atomic::Ordering::Acquire) {
        record_request_error(&state, start);
        return protocol_error_response(
            &protocol,
            StatusCode::SERVICE_UNAVAILABLE,
            &ErrorResponse::api_error("routing configuration changed while planning"),
        );
    }
    let budget_unsupported = kind == ProviderType::ChatGPT
        && match &plan.payload {
            Inbound::Messages(m, _) => m.max_tokens.is_some(),
            Inbound::Responses(b) => b.get("max_output_tokens").is_some(),
            _ => false,
        };
    let context = RequestMetricsContext {
        provider_id: provider_id.clone(),
        model: plan.model.clone(),
        initiator,
    };
    let setup = start.elapsed().as_millis() as u64;
    let observer_state = Arc::new(StdMutex::new(RequestObserverState {
        attempts: Some(plan.budget.clone()),
        ..Default::default()
    }));
    let observer = Some(provider_request_observer(observer_state.clone()));
    let observability = settings
        .observability
        .enabled
        .then(|| ObservabilityContext {
            native_chatgpt: native && kind == ProviderType::ChatGPT,
            request_id: request_id.clone(),
            provider_id,
            initiator,
            model: context.model.clone(),
            stream,
            start,
            provider_setup_ms: setup,
            upstream_connect_ms: 0,
            idle_gap_ms: settings.observability.idle_gap_ms,
            payload_stats,
            observer_state: observer_state.clone(),
        });
    let mut settlement = Settlement::new(&state, &context, start, observer_state, observability);
    let connect = std::time::Instant::now();
    let result = tokio::time::timeout(
        stream_config
            .overall_timeout
            .saturating_sub(start.elapsed()),
        plan.execute(provider.as_ref(), observer)
            .instrument(tracing::info_span!("inference",proxy_request_id=%request_id)),
    )
    .await
    .unwrap_or(Err(ProviderError::Timeout));
    stream_config.overall_timeout = stream_config
        .overall_timeout
        .saturating_sub(start.elapsed());
    if let Some(obs) = &mut settlement.observability {
        obs.upstream_connect_ms = connect.elapsed().as_millis() as u64;
    }
    let upstream = match result {
        Ok(v) => v,
        Err(error) => {
            error!("Provider error: {error}");
            settlement
                .finish(
                    "provider_error",
                    provider_error_kind(&error),
                    error.upstream_metadata().cloned(),
                    Some(error.to_string()),
                )
                .await;
            return provider_error_for_protocol(&protocol, &error);
        }
    };
    let delivery = DeliveryContext {
        permits: StreamPermits {
            _request: request_permit,
            _provider: Some(provider_permit),
        },
        settlement,
        stream_config,
        protocol,
    };
    let mut response = if stream {
        stream_response(&state, &context, upstream.stream, delivery).await
    } else {
        collect_response(&state, &context, upstream.stream, delivery).await
    };
    if native {
        attach_native_responses_headers(&mut response, &upstream.headers)
    }
    if budget_unsupported {
        response.headers_mut().insert(
            "x-aisub2api-output-limit",
            HeaderValue::from_static("not-enforced"),
        );
    }
    response
}

fn apply_responses_alias_reasoning_effort(
    object: &mut serde_json::Map<String, Value>,
    effort: Option<ModelReasoningEffort>,
) {
    let Some(effort) = effort.and_then(ModelReasoningEffort::request_value) else {
        return;
    };
    let reasoning = object
        .entry("reasoning".to_string())
        .or_insert_with(|| json!({}));
    if !reasoning.is_object() {
        *reasoning = json!({});
    }
    if let Some(reasoning) = reasoning.as_object_mut() {
        reasoning.insert("effort".to_string(), Value::String(effort.to_string()));
    }
}

fn responses_request_initiator(headers: &HeaderMap, body: &Value) -> &'static str {
    let header_marks_subagent = headers
        .get("x-openai-subagent")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.trim().is_empty());
    let metadata_marks_subagent = body
        .pointer("/client_metadata/x-codex-turn-metadata")
        .and_then(Value::as_str)
        .and_then(|value| serde_json::from_str::<Value>(value).ok())
        .and_then(|value| value.get("subagent_kind").cloned())
        .and_then(|value| value.as_str().map(str::to_string))
        .is_some_and(|value| !value.trim().is_empty());
    if header_marks_subagent || metadata_marks_subagent {
        "agent"
    } else {
        "user"
    }
}

fn native_responses_request_headers(headers: &HeaderMap) -> HeaderMap {
    const FORWARDED: &[&str] = &[
        "openai-beta",
        "x-codex-beta-features",
        "x-codex-exclude",
        "x-codex-exclude-stream-fields",
        "x-openai-internal-codex-responses-lite",
        "x-codex-turn-state",
        "x-codex-turn-metadata",
        "x-codex-window-id",
        "x-codex-installation-id",
        "x-codex-parent-thread-id",
        "x-openai-subagent",
        "x-openai-memgen-request",
        "x-responsesapi-include-timing-metrics",
        "session-id",
        "thread-id",
        "traceparent",
        "tracestate",
    ];
    let mut forwarded = HeaderMap::new();
    for name in FORWARDED {
        let name = HeaderName::from_static(name);
        for value in headers.get_all(&name) {
            forwarded.append(name.clone(), value.clone());
        }
    }
    forwarded
}

fn anthropic_messages_request_headers(
    headers: &HeaderMap,
    provider_type: &ProviderType,
) -> HeaderMap {
    let mut forwarded = HeaderMap::new();
    if matches!(
        provider_type,
        ProviderType::Anthropic | ProviderType::CustomAnthropic(_)
    ) {
        for name in ["anthropic-beta", "anthropic-version"] {
            for value in headers.get_all(name) {
                forwarded.append(HeaderName::from_static(name), value.clone());
            }
        }
    }
    forwarded
}

fn attach_native_responses_headers(response: &mut Response, upstream: &HeaderMap) {
    for (name, value) in upstream {
        let name_text = name.as_str();
        let allowed = matches!(
            name_text,
            "x-request-id"
                | "x-oai-request-id"
                | "x-openai-request-id"
                | "x-ms-request-id"
                | "cf-ray"
                | "openai-model"
                | "x-openai-model"
                | "x-codex-turn-state"
                | "x-models-etag"
                | "x-reasoning-included"
                | "x-codex-active-limit"
                | "x-codex-rate-limit-reached-type"
                | "x-codex-safety-buffering-enabled"
                | "x-codex-safety-buffering-faster-model"
                | "retry-after"
        ) || name_text.starts_with("x-ratelimit-")
            || name_text.starts_with("x-codex-primary-")
            || name_text.starts_with("x-codex-secondary-")
            || name_text.starts_with("x-codex-credits-");
        if allowed {
            response.headers_mut().append(name.clone(), value.clone());
        }
    }
}

fn responses_payload_stats(body: &Value) -> RequestPayloadStats {
    let input = body.get("input");
    let mut stats = RequestPayloadStats {
        text_bytes: input.map_or(0, json_text_bytes),
        ..Default::default()
    };
    let Some(items) = input.and_then(Value::as_array) else {
        stats.content_blocks = u64::from(input.is_some());
        return stats;
    };
    stats.messages = items.len() as u64;
    for item in items {
        let content = item.get("content");
        stats.content_blocks += content.and_then(Value::as_array).map_or(1, Vec::len) as u64;
        if item.get("role").and_then(Value::as_str) == Some("user") && content.is_some() {
            stats.history_tool_result_bytes = stats.tool_result_bytes;
        }
        if item
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.ends_with("_call_output"))
        {
            stats.record_tool_result(item.get("output").or(content));
        }
    }
    stats
}

#[cfg(test)]
use aisub2api_engine::capability::{RequestFeatures, validate_request_capabilities};
#[derive(Clone)]
struct RequestMetricsContext {
    provider_id: String,
    model: String,
    initiator: &'static str,
}

#[derive(Clone)]
struct ObservabilityContext {
    native_chatgpt: bool,
    request_id: String,
    provider_id: String,
    initiator: &'static str,
    model: String,
    stream: bool,
    start: std::time::Instant,
    provider_setup_ms: u64,
    upstream_connect_ms: u64,
    idle_gap_ms: u64,
    payload_stats: RequestPayloadStats,
    observer_state: Arc<StdMutex<RequestObserverState>>,
}

#[derive(Debug, Clone, Default)]
struct RequestObserverState {
    attempts: Option<aisub2api_engine::retry::UpstreamRetryBudget>,
    attempt_count: Option<u64>,
    submitted_body_bytes: u64,
    stream_usage: TokenUsage,
    request_metadata: ProviderRequestMetadata,
}

impl RequestObserverState {
    fn record(&mut self, event: &ProviderRequestObserverEvent) {
        match event.event {
            ProviderRequestObserverEventKind::StreamMetadata => {
                if let Some(usage) = event
                    .stream_metadata
                    .as_ref()
                    .and_then(|metadata| metadata.usage.as_ref())
                {
                    merge_provider_usage_metadata(usage, &mut self.stream_usage);
                }
            }
            ProviderRequestObserverEventKind::RequestMetadata => {
                if let Some(metadata) = event.request_metadata.as_ref() {
                    self.submitted_body_bytes = self
                        .submitted_body_bytes
                        .saturating_add(metadata.submitted_attempt_body_bytes.unwrap_or(0));
                    merge_provider_request_metadata(metadata, &mut self.request_metadata);
                }
            }
        }
    }
}

fn merge_provider_request_metadata(
    metadata: &ProviderRequestMetadata,
    target: &mut ProviderRequestMetadata,
) {
    if metadata.transport.is_some() {
        target.transport = metadata.transport.clone();
    }
    if metadata.responses_lite.is_some() {
        target.responses_lite = metadata.responses_lite;
    }
    if metadata.prompt_cache_key_present.is_some() {
        target.prompt_cache_key_present = metadata.prompt_cache_key_present;
    }
    if metadata.prompt_cache_key_source.is_some() {
        target.prompt_cache_key_source = metadata.prompt_cache_key_source.clone();
    }
    if metadata.stable_client_conversation_id_present.is_some() {
        target.stable_client_conversation_id_present =
            metadata.stable_client_conversation_id_present;
    }
    if metadata.synthetic_stable_client_conversation_id.is_some() {
        target.synthetic_stable_client_conversation_id =
            metadata.synthetic_stable_client_conversation_id;
    }
    if metadata.websocket_reused.is_some() {
        target.websocket_reused = metadata.websocket_reused;
    }
    if metadata.continuation_used.is_some() {
        target.continuation_used = metadata.continuation_used;
    }
    if metadata.continuation_disabled_reason.is_some() {
        target.continuation_disabled_reason = metadata.continuation_disabled_reason.clone();
    }
    if metadata.continuation_fallback_used.is_some() {
        target.continuation_fallback_used = metadata.continuation_fallback_used;
    }
    if metadata.fallback_reason.is_some() {
        target.fallback_reason = metadata.fallback_reason.clone();
    }
    if metadata.request_body_bytes.is_some() {
        target.request_body_bytes = metadata.request_body_bytes;
    }
    if metadata.upstream_send_body_bytes.is_some() {
        target.upstream_send_body_bytes = metadata.upstream_send_body_bytes;
    }
    if metadata.virtual_context_1m.is_some() {
        target.virtual_context_1m = metadata.virtual_context_1m;
    }
    if metadata.context_estimated_tokens.is_some() {
        target.context_estimated_tokens = metadata.context_estimated_tokens;
    }
    if metadata.context_safe_input_limit.is_some() {
        target.context_safe_input_limit = metadata.context_safe_input_limit;
    }
    if metadata.context_model_window.is_some() {
        target.context_model_window = metadata.context_model_window;
    }
    if metadata.context_estimator_source.is_some() {
        target.context_estimator_source = metadata.context_estimator_source.clone();
    }
    if metadata.context_compact_kind.is_some() {
        target.context_compact_kind = metadata.context_compact_kind.clone();
    }
    if metadata.context_compressible_history.is_some() {
        target.context_compressible_history = metadata.context_compressible_history;
    }
    if metadata.context_local_blocked.is_some() {
        target.context_local_blocked = metadata.context_local_blocked;
    }
    if metadata.context_upstream_overflow.is_some() {
        target.context_upstream_overflow = metadata.context_upstream_overflow;
    }
}

#[derive(Debug, Clone, Default)]
struct ObservabilityTiming {
    stream_duration_ms: u64,
    first_event_ms: Option<u64>,
    first_content_ms: Option<u64>,
    last_event_gap_ms: u64,
    max_event_gap_ms: u64,
    idle_gap_count: u64,
    event_count: u64,
    last_event_at: Option<std::time::Instant>,
}

/// Keep only the event names needed to explain a slow first content frame.
#[derive(Default)]
struct BeforeContentGaps {
    last: String,
    longest_from: String,
    longest_to: String,
    longest_ms: u64,
}

impl BeforeContentGaps {
    fn record(&mut self, event_type: &str, event: &ProviderEvent, gap_ms: u64) {
        fn type_name(value: &str) -> &str {
            if !value.is_empty()
                && value.len() <= 80
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
            {
                value
            } else {
                "unknown"
            }
        }
        let longest =
            !self.last.is_empty() && (self.longest_from.is_empty() || gap_ms > self.longest_ms);
        if longest {
            self.longest_from.clone_from(&self.last);
        }
        self.last.clear();
        self.last.push_str(type_name(event_type));
        if matches!(
            event_type,
            "response.output_item.added" | "response.output_item.done"
        ) && let Some(native) = event.response()
            && let Some(item_type) = native.data["item"]["type"].as_str()
        {
            self.last.push('/');
            self.last.push_str(type_name(item_type));
        }
        if longest {
            self.longest_to.clone_from(&self.last);
            self.longest_ms = gap_ms;
        }
    }

    fn log_if_slow(
        &self,
        proxy_request_id: &str,
        model: &str,
        first_event_ms: u64,
        first_content_ms: u64,
    ) {
        let wait_ms = first_content_ms.saturating_sub(first_event_ms);
        if wait_ms > 3_000 {
            info!(
                proxy_request_id, model,
                first_event_ms, first_content_ms, wait_ms,
                first_content_type = %self.last,
                max_gap_ms = self.longest_ms,
                max_gap_from = %self.longest_from,
                max_gap_to = %self.longest_to,
                "Slow native Responses first content"
            );
        }
    }
}

fn native_response_has_content(event: &ProviderEvent) -> bool {
    let Some(native) = event.response() else {
        return false;
    };
    let data = &native.data;
    match data["type"].as_str().unwrap_or(&native.event) {
        "response.output_text.delta"
        | "response.refusal.delta"
        | "response.function_call_arguments.delta"
        | "response.custom_tool_call_input.delta" => data["delta"]
            .as_str()
            .is_some_and(|delta| !delta.is_empty()),
        "response.output_item.added" => {
            matches!(
                data["item"]["type"].as_str(),
                Some("function_call" | "custom_tool_call")
            ) && data["item"]["name"]
                .as_str()
                .is_some_and(|name| !name.trim().is_empty())
        }
        _ => false,
    }
}

impl ObservabilityTiming {
    fn record_event(
        &mut self,
        request_start: std::time::Instant,
        event_at: std::time::Instant,
        idle_gap_ms: u64,
    ) {
        self.event_count += 1;
        self.first_event_ms
            .get_or_insert_with(|| event_at.duration_since(request_start).as_millis() as u64);
        if let Some(last_event_at) = self.last_event_at {
            let gap_ms = event_at.duration_since(last_event_at).as_millis() as u64;
            self.last_event_gap_ms = gap_ms;
            self.max_event_gap_ms = self.max_event_gap_ms.max(gap_ms);
            if idle_gap_ms > 0 && gap_ms >= idle_gap_ms {
                self.idle_gap_count += 1;
            }
        }
        self.last_event_at = Some(event_at);
    }
}

fn provider_request_observer(
    state: Arc<StdMutex<RequestObserverState>>,
) -> ProviderRequestObserver {
    Arc::new(move |event| {
        if let Ok(mut state) = state.lock() {
            state.record(&event);
        }
    })
}

fn build_observability_event(
    context: ObservabilityContext,
    timing: ObservabilityTiming,
    is_error: bool,
    terminal_reason: &str,
    error_metadata: Option<&UpstreamErrorMetadata>,
) -> RequestObservabilityEvent {
    let observer_state = context
        .observer_state
        .lock()
        .map(|state| state.clone())
        .unwrap_or_default();
    let request_body_bytes = observer_state
        .request_metadata
        .request_body_bytes
        .unwrap_or(0);
    let upstream_send_body_bytes = observer_state
        .request_metadata
        .upstream_send_body_bytes
        .unwrap_or(0);
    RequestObservabilityEvent {
        request_id: context.request_id,
        provider: context.provider_id,
        initiator: context.initiator.to_string(),
        model: context.model,
        stream: context.stream,
        is_error,
        terminal_reason: terminal_reason.to_string(),
        total_latency_ms: context.start.elapsed().as_millis() as u64,
        provider_setup_ms: context.provider_setup_ms,
        upstream_connect_ms: context.upstream_connect_ms,
        stream_duration_ms: timing.stream_duration_ms,
        first_event_ms: timing.first_event_ms,
        first_content_ms: timing.first_content_ms,
        upstream_attempts: observer_state.attempt_count,
        upstream_submitted_body_bytes: context
            .native_chatgpt
            .then_some(observer_state.submitted_body_bytes),
        last_event_gap_ms: timing.last_event_gap_ms,
        max_event_gap_ms: timing.max_event_gap_ms,
        idle_gap_count: timing.idle_gap_count,
        event_count: timing.event_count,
        transport: observer_state.request_metadata.transport,
        websocket_reused: observer_state.request_metadata.websocket_reused,
        continuation_used: observer_state.request_metadata.continuation_used,
        continuation_disabled_reason: observer_state.request_metadata.continuation_disabled_reason,
        continuation_fallback_used: observer_state.request_metadata.continuation_fallback_used,
        fallback_reason: observer_state.request_metadata.fallback_reason,
        upstream_error_status: error_metadata.map(|metadata| metadata.status as u64),
        upstream_error_code: upstream_error_code(error_metadata),
        upstream_error_message_class: upstream_error_message_class(error_metadata),
        request_body_bytes,
        upstream_send_body_bytes,
        continuation_saved_bytes: request_body_bytes.saturating_sub(upstream_send_body_bytes),
        responses_lite: observer_state.request_metadata.responses_lite,
        prompt_cache_key_present: observer_state.request_metadata.prompt_cache_key_present,
        prompt_cache_key_source: observer_state.request_metadata.prompt_cache_key_source,
        stable_client_conversation_id_present: observer_state
            .request_metadata
            .stable_client_conversation_id_present,
        synthetic_stable_client_conversation_id: observer_state
            .request_metadata
            .synthetic_stable_client_conversation_id,
        virtual_context_1m: observer_state.request_metadata.virtual_context_1m,
        context_estimated_tokens: observer_state.request_metadata.context_estimated_tokens,
        context_safe_input_limit: observer_state.request_metadata.context_safe_input_limit,
        context_model_window: observer_state.request_metadata.context_model_window,
        context_estimator_source: observer_state.request_metadata.context_estimator_source,
        context_compact_kind: observer_state.request_metadata.context_compact_kind,
        context_compressible_history: observer_state.request_metadata.context_compressible_history,
        context_local_blocked: observer_state.request_metadata.context_local_blocked,
        context_upstream_overflow: observer_state.request_metadata.context_upstream_overflow,
        // Keep historical SQLite columns readable. This engine never shrinks a request.
        prompt_too_long_retries: 0,
        prompt_too_long_original_body_bytes: 0,
        prompt_too_long_shrunk_body_bytes: 0,
        prompt_too_long_dropped_items: 0,
        request_messages: context.payload_stats.messages,
        request_content_blocks: context.payload_stats.content_blocks,
        request_tool_results: context.payload_stats.tool_results,
        request_tool_result_bytes: Some(context.payload_stats.tool_result_bytes),
        request_history_tool_result_bytes: Some(context.payload_stats.history_tool_result_bytes),
        request_largest_tool_result_bytes: Some(context.payload_stats.largest_tool_result_bytes),
        request_text_bytes: context.payload_stats.text_bytes,
    }
}

fn upstream_error_code(error_metadata: Option<&UpstreamErrorMetadata>) -> Option<String> {
    let metadata = error_metadata?;
    metadata.code.clone().or_else(|| {
        let value = serde_json::from_str::<Value>(metadata.body_preview.as_deref()?).ok()?;
        [
            "/error/code",
            "/detail/code",
            "/response/error/code",
            "/code",
            "/error/type",
            "/type",
        ]
        .iter()
        .filter_map(|pointer| value.pointer(pointer).and_then(Value::as_str))
        .find(|code| !matches!(*code, "error" | "response.failed"))
        .map(str::to_string)
    })
}

fn upstream_error_message_class(error_metadata: Option<&UpstreamErrorMetadata>) -> Option<String> {
    let metadata = error_metadata?;
    if let Some(code) = upstream_error_code(Some(metadata)) {
        return Some(code);
    }

    let text = [
        metadata.message.as_deref(),
        metadata.body_preview.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
    .to_ascii_lowercase();
    if text.contains("previous response") && text.contains("not found") {
        return Some("previous_response_not_found".to_string());
    }
    if text.contains("context_length_exceeded")
        || text.contains("prompt is too long")
        || text.contains("context window")
    {
        return Some("context_length_exceeded".to_string());
    }
    if text.contains("rate limit") || text.contains("too many requests") {
        return Some("rate_limited".to_string());
    }
    if text.contains("overloaded") || text.contains("server_error") {
        return Some("upstream_overloaded".to_string());
    }

    Some("other".to_string())
}

fn request_payload_stats(request: &MessagesRequest) -> RequestPayloadStats {
    let mut stats = RequestPayloadStats {
        messages: request.messages.len() as u64,
        ..RequestPayloadStats::default()
    };
    if let Some(system) = &request.system {
        match system {
            SystemPrompt::Text(text) => {
                stats.content_blocks += 1;
                stats.text_bytes += text.len() as u64;
            }
            SystemPrompt::Blocks(blocks) => {
                for block in blocks {
                    add_content_stats(block, &mut stats);
                }
            }
        }
    }
    for message in &request.messages {
        if message.role == Role::User
            && match &message.content {
                MessageContent::Text(text) => !text.is_empty(),
                MessageContent::Blocks(blocks) => blocks.iter().any(|block| match block {
                    Content::Text { text } => !text.is_empty(),
                    Content::Unknown(value) => {
                        matches!(value["type"].as_str(), Some("image" | "document"))
                    }
                    _ => false,
                }),
            }
        {
            stats.history_tool_result_bytes = stats.tool_result_bytes;
        }
        match &message.content {
            MessageContent::Text(text) => {
                stats.content_blocks += 1;
                stats.text_bytes += text.len() as u64;
            }
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    add_content_stats(block, &mut stats);
                }
            }
        }
    }
    stats
}

fn add_content_stats(content: &Content, stats: &mut RequestPayloadStats) {
    stats.content_blocks += 1;
    match content {
        Content::Text { text } => {
            stats.text_bytes += text.len() as u64;
        }
        Content::Thinking { thinking, .. } => {
            stats.text_bytes += thinking.len() as u64;
        }
        Content::ToolResult { content, .. } => {
            stats.record_tool_result(content.as_ref());
            if let Some(content) = content {
                stats.text_bytes += json_text_bytes(content);
            }
        }
        Content::Unknown(value) => {
            stats.text_bytes += json_text_bytes(value);
        }
        Content::WebSearchToolResult { content, .. } => {
            stats.text_bytes += json_text_bytes(content);
        }
        Content::ToolUse { .. } | Content::ServerToolUse { .. } => {}
    }
}

fn json_text_bytes(value: &Value) -> u64 {
    match value {
        Value::String(text) => text.len() as u64,
        Value::Array(values) => values.iter().map(json_text_bytes).sum(),
        Value::Object(object) => object
            .iter()
            .filter(|(key, _)| key.as_str() != "type")
            .map(|(_, value)| json_text_bytes(value))
            .sum(),
        _ => 0,
    }
}

fn configure_messages(request: &mut MessagesRequest, headers: &HeaderMap, provider: &ProviderType) {
    if provider == &ProviderType::ChatGPT {
        attach_client_session_metadata(request, headers);
        attach_virtual_context_metadata(request, headers);
    } else {
        request.extra.remove(VIRTUAL_CONTEXT_1M_EXTRA_KEY);
    }
}

fn request_intent(request: &MessagesRequest) -> Option<&str> {
    request
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("intent"))
        .and_then(Value::as_str)
}

fn apply_alias_reasoning_effort(
    request: &mut MessagesRequest,
    effort: Option<ModelReasoningEffort>,
) {
    if let Some(value) = effort.and_then(ModelReasoningEffort::request_value) {
        request.extra.remove("reasoning");
        request
            .extra
            .insert("reasoning_effort".to_string(), json!(value));
        request.thinking = None;
    }
}

fn apply_reasoning_marker_mode(
    request: &mut MessagesRequest,
    provider_type: &ProviderType,
    mode: ReasoningMarkerMode,
) {
    if !openai_compatible_marker_mode(provider_type) {
        return;
    }
    request.extra.insert(
        REASONING_MARKER_MODE_EXTRA_KEY.to_string(),
        json!(mode.as_config_value()),
    );
}

fn openai_compatible_marker_mode(provider_type: &ProviderType) -> bool {
    matches!(
        provider_type,
        ProviderType::OpenAI
            | ProviderType::ChatGPT
            | ProviderType::OpenRouter
            | ProviderType::Google
            | ProviderType::Custom(_)
    )
}

fn resolve_request_initiator(
    settings: &aisub2api_config::Settings,
    provider_id: &str,
    request: &MessagesRequest,
) -> &'static str {
    let agent_marking_enabled = settings
        .providers
        .get(provider_id)
        .is_some_and(|config| config.resolve_type(provider_id) == ProviderType::ChatGPT);

    if agent_marking_enabled && has_subagent_marker(&request.system) {
        "agent"
    } else {
        "user"
    }
}

fn has_subagent_marker(system: &Option<SystemPrompt>) -> bool {
    let text = match system {
        Some(SystemPrompt::Text(text)) => text.as_str(),
        Some(SystemPrompt::Blocks(blocks)) => blocks.first().map_or("", |block| match block {
            Content::Text { text } => text.as_str(),
            _ => "",
        }),
        None => return false,
    };

    text.contains("__SUBAGENT_MARKER__")
}

async fn get_provider(state: &AppState, provider_id: &str) -> Result<Arc<dyn Provider>, String> {
    state.get_or_create_provider(provider_id).await
}

fn record_request_error(state: &AppState, start: std::time::Instant) {
    state.metrics.record_error();
    state
        .metrics
        .record_latency(start.elapsed().as_millis() as u64);
}

struct StreamPermits {
    _request: OwnedSemaphorePermit,
    _provider: Option<OwnedSemaphorePermit>,
}

fn stream_limits(settings: &aisub2api_config::Settings) -> StreamResponseConfig {
    StreamResponseConfig {
        marker_mode: Default::default(),
        heartbeat_interval: seconds_duration(settings.server.sse_heartbeat_interval_seconds),
        idle_timeout: seconds_duration(settings.server.stream_idle_timeout_seconds),
        overall_timeout: seconds_duration(settings.server.stream_overall_timeout_seconds),
        tool_use_terminal_timeout: seconds_duration(
            settings.server.tool_use_terminal_timeout_seconds,
        ),
        max_non_stream_response_bytes: settings.limits.max_non_stream_response_bytes,
        max_retained_state_bytes: settings.limits.max_retained_state_bytes,
    }
}

fn seconds_duration(seconds: u64) -> Duration {
    Duration::from_secs(seconds.max(1))
}

struct DeliveryContext {
    permits: StreamPermits,
    settlement: Settlement,
    stream_config: StreamResponseConfig,
    protocol: DownstreamProtocol,
}

fn concurrency_queue_full_response(protocol: &DownstreamProtocol, message: &str) -> Response {
    let mut response = protocol_error_response(
        protocol,
        StatusCode::TOO_MANY_REQUESTS,
        &ErrorResponse::rate_limit(message),
    );
    response
        .headers_mut()
        .insert("x-should-retry", HeaderValue::from_static("false"));
    response
}

fn concurrency_closed_response(protocol: &DownstreamProtocol) -> Response {
    let mut response = protocol_error_response(
        protocol,
        StatusCode::SERVICE_UNAVAILABLE,
        &ErrorResponse::api_error("concurrency controller unavailable"),
    );
    response
        .headers_mut()
        .insert("x-should-retry", HeaderValue::from_static("false"));
    response
}

#[allow(
    clippy::result_large_err,
    reason = "HTTP admission returns a ready-to-send protocol rejection directly"
)]
async fn acquire_request_permit(
    state: &AppState,
    start: std::time::Instant,
    protocol: &DownstreamProtocol,
) -> Result<OwnedSemaphorePermit, Response> {
    let limiter = state.concurrency_limiter.read().await.clone();
    match limiter.acquire().await {
        Ok(permit) => Ok(permit),
        Err(ConcurrencyAcquireError::Closed) => {
            error!("Semaphore closed unexpectedly");
            record_request_error(state, start);
            Err(concurrency_closed_response(protocol))
        }
        Err(ConcurrencyAcquireError::QueueFull) => {
            warn!("Global concurrency queue is full");
            record_request_error(state, start);
            Err(concurrency_queue_full_response(
                protocol,
                "too many requests waiting for local concurrency",
            ))
        }
    }
}

#[allow(
    clippy::result_large_err,
    reason = "HTTP admission returns a ready-to-send protocol rejection directly"
)]
async fn acquire_provider_permit(
    state: &AppState,
    provider_id: &str,
    start: std::time::Instant,
    protocol: &DownstreamProtocol,
) -> Result<OwnedSemaphorePermit, Response> {
    let (max_concurrency, max_queue) = {
        let settings = state.settings.read().await;
        (
            settings.limits.provider_max_concurrency as usize,
            settings.limits.provider_max_concurrency_queue as usize,
        )
    };
    let limiter = {
        let mut limiters = state.provider_concurrency_limiters.lock().await;
        limiters
            .entry(provider_id.to_string())
            .or_insert_with(|| Arc::new(ConcurrencyLimiter::new(max_concurrency, max_queue)))
            .clone()
    };

    match limiter.acquire().await {
        Ok(permit) => Ok(permit),
        Err(ConcurrencyAcquireError::Closed) => {
            error!("Provider semaphore closed unexpectedly");
            record_request_error(state, start);
            Err(concurrency_closed_response(protocol))
        }
        Err(ConcurrencyAcquireError::QueueFull) => {
            warn!("Provider concurrency queue is full for {provider_id}");
            record_request_error(state, start);
            Err(concurrency_queue_full_response(
                protocol,
                "too many requests waiting for provider concurrency",
            ))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamSendError {
    Full,
    Closed,
}

fn try_send_stream_frames(
    sender: &tokio::sync::mpsc::Sender<Result<Vec<u8>, Infallible>>,
    mut frames: Vec<Vec<u8>>,
) -> Result<(), StreamSendError> {
    let batch = match frames.len() {
        0 => return Ok(()),
        1 => frames.pop().unwrap(),
        _ => {
            let total_len = frames.iter().map(Vec::len).sum();
            let mut batch = Vec::with_capacity(total_len);
            for frame in frames {
                batch.extend_from_slice(&frame);
            }
            batch
        }
    };

    sender.try_send(Ok(batch)).map_err(|error| match error {
        tokio::sync::mpsc::error::TrySendError::Full(_) => StreamSendError::Full,
        tokio::sync::mpsc::error::TrySendError::Closed(_) => StreamSendError::Closed,
    })
}

async fn stream_response(
    state: &AppState,
    request: &RequestMetricsContext,
    stream: BoxStream<'static, Result<ProviderEvent, ProviderError>>,
    context: DeliveryContext,
) -> Response {
    let (sender, body) = tokio::sync::mpsc::channel(64);
    let state = state.clone();
    let request = request.clone();
    tokio::spawn(async move {
        deliver(&state, &request, stream, context, Some(sender)).await;
    });
    sse_body_response(body)
}

async fn collect_response(
    state: &AppState,
    request: &RequestMetricsContext,
    stream: BoxStream<'static, Result<ProviderEvent, ProviderError>>,
    context: DeliveryContext,
) -> Response {
    deliver(state, request, stream, context, None)
        .await
        .expect("buffered delivery returns an HTTP response")
}

type FrameSender = tokio::sync::mpsc::Sender<Result<Vec<u8>, Infallible>>;

/// One execution and one settlement for buffered and incremental responses.
/// Only HTTP delivery and observability belong to this adapter.
async fn deliver(
    state: &AppState,
    request: &RequestMetricsContext,
    stream: BoxStream<'static, Result<ProviderEvent, ProviderError>>,
    context: DeliveryContext,
    sender: Option<FrameSender>,
) -> Option<Response> {
    let DeliveryContext {
        permits: _permits,
        mut settlement,
        stream_config,
        protocol,
    } = context;
    let start = settlement.start;
    let observability = &settlement.observability;
    let task_start = std::time::Instant::now();
    let request_id = observability
        .as_ref()
        .map(|ctx| ctx.request_id.clone())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let metrics = &state.metrics;
    let provider_id = &request.provider_id;
    if sender.is_some() {
        metrics
            .register_active_stream(
                request_id.clone(),
                provider_id.clone(),
                request.initiator.to_owned(),
                request.model.clone(),
            )
            .await;
    }
    let mut engine = Execution::new(stream, protocol.target(), stream_config, sender.is_none());
    let usage = &mut settlement.usage;
    let timing = &mut settlement.timing;
    let mut gaps = BeforeContentGaps::default();
    let mut encoder = protocol.stream_encoder();
    let mut buffered = Vec::new();
    let mut failure = None;
    let mut metadata = None;
    let mut closed = None;
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + stream_config.heartbeat_interval,
        stream_config.heartbeat_interval,
    );
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let result = if let Some(tx) = &sender {
            tokio::select! {
                biased;
                _=tx.closed()=>{closed=Some(StreamSendError::Closed);break;},
                r=engine.next_frame()=>r,
                _=heartbeat.tick()=>{
                    if let Err(e)=try_send_stream_frames(tx,vec![SSE_HEARTBEAT_FRAME.to_vec()]){closed=Some(e);break}
                    continue;
                },
            }
        } else {
            engine.next_frame().await
        };
        merge_provider_usage_metadata(engine.usage(), usage);
        let event = match result {
            Ok(Some(event)) => event,
            Ok(None) => {
                if let Some(tx) = &sender {
                    closed = try_send_stream_frames(tx, encoder.finish()).err();
                }
                break;
            }
            Err(err) => {
                if let Some(tx) = &sender {
                    let _ = try_send_stream_frames(
                        tx,
                        encoder.encode_provider_error(&err.error, &err.message),
                    );
                }
                failure = Some(err);
                break;
            }
        };
        let name = sse_event_type(event.event());
        if let Some(ctx) = &observability {
            timing.record_event(ctx.start, std::time::Instant::now(), ctx.idle_gap_ms);
        }
        if let Some(m) = native_response_failure_metadata(&event) {
            metadata = Some(m);
        }
        if let Some(tx) = &sender {
            metrics
                .update_active_stream(&request_id, name.clone(), engine.tool_pending())
                .await;
            let before = observability
                .as_ref()
                .is_some_and(|ctx| ctx.native_chatgpt && timing.first_content_ms.is_none());
            if before {
                gaps.record(&name, &event, timing.last_event_gap_ms);
            }
            let frames = encoder.encode_event(&event);
            let content = before && !frames.is_empty() && native_response_has_content(&event);
            if let Err(error) = try_send_stream_frames(tx, frames) {
                closed = Some(error);
                break;
            }
            if encoder.failed() {
                break;
            }
            if content {
                let ms = start.elapsed().as_millis() as u64;
                timing.first_content_ms = Some(ms);
                if let Some(first) = timing.first_event_ms {
                    gaps.log_if_slow(&request_id, &request.model, first, ms);
                }
            }
        } else {
            buffered.push(event)
        }
    }
    let outcome = engine.outcome();
    drop(engine);
    let response = if sender.is_some() {
        metrics.remove_active_stream(&request_id).await;
        None
    } else if let Some(err) = &failure {
        Some(provider_error_for_protocol(&protocol, &err.error))
    } else {
        Some(protocol.non_stream_response(buffered))
    };
    let (terminal_reason, error_kind) = if let Some(err) = &failure {
        metadata = err.error.upstream_metadata().cloned();
        (
            if err.reason == "stream_error" {
                provider_stream_error_terminal_reason(&err.error)
            } else {
                err.reason
            },
            provider_error_kind(&err.error),
        )
    } else if let Some(e) = closed {
        match e {
            StreamSendError::Closed => ("client_disconnected", ""),
            StreamSendError::Full => ("downstream_backpressure", "downstream_backpressure"),
        }
    } else if outcome == Some(Outcome::Failed) || metadata.is_some() {
        ("response_failed", "stream")
    } else if response.as_ref().is_some_and(|r| !r.status().is_success()) || encoder.failed() {
        ("projection_error", "projection")
    } else if outcome == Some(Outcome::Incomplete) {
        ("incomplete", "")
    } else {
        ("completed", "")
    };
    timing.stream_duration_ms = task_start.elapsed().as_millis() as u64;
    let message = failure
        .as_ref()
        .map(|e| e.message.clone())
        .or_else(|| metadata.as_ref()?.message.clone());
    let receipt = settlement
        .observer_state
        .lock()
        .expect("request state")
        .attempts
        .as_ref()
        .map(|b| b.delivery.clone());
    settlement
        .finish(terminal_reason, error_kind, metadata, message)
        .await;
    if terminal_reason == "completed"
        && outcome == Some(Outcome::Completed)
        && sender.as_ref().is_none_or(|tx| !tx.is_closed())
        && let Some(receipt) = receipt
    {
        receipt.commit();
    }
    response
}

/// Owns the only right to settle a bound request, from dispatch through
/// delivery. Dropping a handler cancels the transport immediately. Accounting
/// runs independently so a disconnect during an await cannot split the record.
struct Settlement {
    owner: Option<(AppState, RequestMetricsContext)>,
    observer_state: Arc<StdMutex<RequestObserverState>>,
    start: std::time::Instant,
    observability: Option<ObservabilityContext>,
    usage: TokenUsage,
    timing: ObservabilityTiming,
}
impl Settlement {
    fn new(
        state: &AppState,
        request: &RequestMetricsContext,
        start: std::time::Instant,
        observer_state: Arc<StdMutex<RequestObserverState>>,
        observability: Option<ObservabilityContext>,
    ) -> Self {
        Self {
            owner: Some((state.clone(), request.clone())),
            observer_state,
            start,
            observability,
            usage: Default::default(),
            timing: Default::default(),
        }
    }
    async fn finish(
        mut self,
        reason: &'static str,
        kind: &'static str,
        metadata: Option<UpstreamErrorMetadata>,
        message: Option<String>,
    ) {
        if let Err(err) = self.submit(reason, kind, metadata, message).await {
            error!("Request settlement failed: {err}")
        }
    }
    fn submit(
        &mut self,
        terminal_reason: &'static str,
        error_kind: &'static str,
        metadata: Option<UpstreamErrorMetadata>,
        message: Option<String>,
    ) -> tokio::task::JoinHandle<()> {
        let (state, request) = self.owner.take().expect("settled once");
        // Detach the attempt ledger even when a live transport still holds
        // its observer callback. Only the owner of delivery can confirm it.
        if let Ok(mut obs) = self.observer_state.lock() {
            obs.attempt_count = obs.attempts.take().map(|b| b.attempt_count() as u64);
        }
        let observability = self.observability.take();
        let timing = std::mem::take(&mut self.timing);
        let mut usage = std::mem::take(&mut self.usage);
        merge_observer_usage(&self.observer_state, &mut usage);
        let latency_ms = self.start.elapsed().as_millis() as u64;
        let is_error = !error_kind.is_empty();
        tokio::spawn(async move {
            let metrics = &state.metrics;
            if is_error {
                metrics.record_error();
            }
            if !matches!(
                terminal_reason,
                "client_disconnected" | "downstream_backpressure"
            ) {
                if is_error {
                    state
                        .record_provider_error_with_metadata(
                            &request.provider_id,
                            message.as_deref().unwrap_or(terminal_reason),
                            metadata.clone(),
                        )
                        .await;
                } else {
                    state.record_provider_success(&request.provider_id).await;
                }
            }
            metrics.record_latency(latency_ms);
            metrics
                .record_completed_request(CompletedUsageRecord {
                    provider: &request.provider_id,
                    initiator: request.initiator,
                    model: &request.model,
                    usage: &usage,
                    is_error,
                    latency_ms,
                    terminal_reason,
                    error_kind,
                })
                .await;
            if let Some(ctx) = observability {
                metrics
                    .record_observability(
                        build_observability_event(
                            ctx,
                            timing,
                            is_error,
                            terminal_reason,
                            metadata.as_ref(),
                        ),
                        true,
                    )
                    .await;
            }
        })
    }
}
impl Drop for Settlement {
    fn drop(&mut self) {
        if self.owner.is_some() && tokio::runtime::Handle::try_current().is_ok() {
            drop(self.submit("client_disconnected", "", None, None));
        }
    }
}

fn provider_error_for_protocol(protocol: &DownstreamProtocol, error: &ProviderError) -> Response {
    if matches!(protocol, DownstreamProtocol::Anthropic) {
        provider_error_to_response(error)
    } else {
        provider_error_response(protocol, error)
    }
}

fn sse_body_response(body: tokio::sync::mpsc::Receiver<Result<Vec<u8>, Infallible>>) -> Response {
    let stream_body = tokio_stream::wrappers::ReceiverStream::new(body);
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache, no-transform")
        .header("connection", "keep-alive")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(stream_body))
        .unwrap()
}

/// GET /v1/models — list available models
pub async fn list_models(State(state): State<AppState>) -> Json<Value> {
    refresh_missing_model_caches(&state).await;

    let registry = state.provider_registry.read().await;
    let models = registry.all_cached_models_with_provider();

    let entries: Vec<_> = models
        .into_iter()
        .map(|(id, m)| {
            let provider = registry.get(&id);
            (id, m, provider)
        })
        .collect();
    drop(registry);
    let mut data = Vec::with_capacity(entries.len());
    for (provider_id, m, provider) in entries {
        let paths = if let Some(p) = &provider {
            p.endpoints(&m.model_id).await.public_paths()
        } else {
            Vec::new()
        };
        data.push(json!({
            "id":m.model_id,"object":"model","provider":provider_id,
            "qualified_id":format!("{provider_id}/{}",m.model_id),
            "catalog_source":if provider.as_ref().is_none_or(|p|p.catalog_is_fallback()){"fallback"}else{"provider"},
            "vendor":m.vendor,"is_chat_default":m.is_chat_default,
            "supported_endpoints":paths,
            "upstream_endpoints":m.capabilities.endpoints.supported_paths(),
            "capabilities":m.capabilities,
        }));
    }

    Json(json!({
        "data": data,
        "object": "list"
    }))
}

async fn refresh_missing_model_caches(state: &AppState) {
    let provider_ids: Vec<String> = {
        let settings = state.settings.read().await;
        settings.providers.keys().cloned().collect()
    };

    for provider_id in provider_ids {
        if let Err(error) = state.get_or_refresh_models(&provider_id).await {
            warn!("{error}");
        }
    }
}

/// GET /admin/config — get current config (keys masked)
pub async fn admin_get_config(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state.settings.read().await;
    if !check_admin_auth(&headers, settings.admin_auth_token()) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            &ErrorResponse::authentication("invalid admin token"),
        );
    }
    let toml_str = settings.to_toml();
    let masked = mask_toml_keys(&toml_str);
    Json(json!({
        "config": masked,
        "revision": settings.revision(),
        "restart_required": state.startup.restart_required(&settings),
        "log_filter_active": state.log_filter.is_some(),
        "log_level_from_env": tracing_subscriber::EnvFilter::try_from_default_env().is_ok(),
    }))
    .into_response()
}

/// PUT /admin/config — update config
pub async fn admin_update_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(update): Json<Value>,
) -> Response {
    let _io = state.config_io.lock().await;
    let settings = state.settings.read().await;
    if !check_admin_auth(&headers, settings.admin_auth_token()) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            &ErrorResponse::authentication("invalid admin token"),
        );
    }
    drop(settings);

    let toml_str = match update.get("config").and_then(|c| c.as_str()) {
        Some(s) => s.to_string(),
        None => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &ErrorResponse::invalid_request("expected {\"config\": \"<toml>\"}"),
            );
        }
    };

    match aisub2api_config::Settings::from_toml(&toml_str, std::path::Path::new("admin-update")) {
        Ok(new_settings) => {
            if let Err(e) = new_settings.validate() {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &ErrorResponse::invalid_request(&format!("validation failed: {e}")),
                );
            }

            let config_toml = new_settings.to_toml();
            if let Some(path) = aisub2api_config::Settings::config_file_path()
                && let Err(e) = std::fs::write(&path, config_toml)
            {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &ErrorResponse::api_error(&format!("failed to save config: {e}")),
                );
            }
            if let Err(e) = state.apply_settings(new_settings).await {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &ErrorResponse::api_error(&format!("failed to apply config: {e}")),
                );
            }

            info!("Config updated via admin API");
            Json(json!({"status": "ok"})).into_response()
        }
        Err(e) => error_response(
            StatusCode::BAD_REQUEST,
            &ErrorResponse::invalid_request(&format!("invalid config: {e}")),
        ),
    }
}

/// POST /admin/restart — trigger config reload
pub async fn admin_restart(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state.settings.read().await;
    if !check_admin_auth(&headers, settings.admin_auth_token()) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            &ErrorResponse::authentication("invalid admin token"),
        );
    }
    drop(settings);

    if let Some(path) = aisub2api_config::Settings::config_file_path() {
        match state.reload_from_disk(&path, true).await {
            Ok(()) => Json(json!({"status": "reloaded"})).into_response(),
            Err(e)
                if matches!(
                    e.downcast_ref::<aisub2api_config::ConfigError>(),
                    Some(aisub2api_config::ConfigError::Validation(_))
                ) =>
            {
                error_response(
                    StatusCode::BAD_REQUEST,
                    &ErrorResponse::invalid_request(&e.to_string()),
                )
            }
            Err(e) => {
                error!("Config reload failed: {e}");
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &ErrorResponse::api_error(&format!("reload failed: {e}")),
                )
            }
        }
    } else {
        error_response(
            StatusCode::NOT_FOUND,
            &ErrorResponse::not_found("no config file found"),
        )
    }
}

/// GET /admin/metrics
pub async fn admin_metrics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state.settings.read().await;
    if !check_admin_auth(&headers, settings.admin_auth_token()) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            &ErrorResponse::authentication("invalid admin token"),
        );
    }
    let provider_ids = settings.providers.keys().cloned().collect::<Vec<_>>();
    let rate_limit_provider_ids = settings
        .providers
        .iter()
        .filter(|(provider_id, config)| config.resolve_type(provider_id) == ProviderType::ChatGPT)
        .map(|(provider_id, _)| provider_id.clone())
        .collect::<Vec<_>>();
    drop(settings);

    let (model_capabilities, model_cache) = {
        let registry = state.provider_registry.read().await;
        (
            registry.model_capabilities(),
            registry.model_cache_status(&provider_ids),
        )
    };
    let provider_rate_limits = provider_rate_limit_snapshots(&state, rate_limit_provider_ids).await;
    let provider_health = state.provider_health_snapshot(provider_ids).await;
    let mut metrics = state.metrics.to_json().await;
    if let Some(object) = metrics.as_object_mut() {
        object.insert(
            "server_version".to_string(),
            json!(env!("CARGO_PKG_VERSION")),
        );
        object.insert("model_capabilities".to_string(), model_capabilities);
        object.insert(
            "model_cache".to_string(),
            serde_json::to_value(model_cache).unwrap_or_default(),
        );
        object.insert(
            "provider_rate_limits".to_string(),
            serde_json::to_value(provider_rate_limits).unwrap_or_default(),
        );
        object.insert(
            "provider_health".to_string(),
            serde_json::to_value(provider_health).unwrap_or_default(),
        );
    }
    Json(metrics).into_response()
}

/// POST /admin/models/refresh — force refresh model caches for all configured providers
pub async fn admin_refresh_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state.settings.read().await;
    if !check_admin_auth(&headers, settings.admin_auth_token()) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            &ErrorResponse::authentication("invalid admin token"),
        );
    }
    let provider_ids = settings.providers.keys().cloned().collect::<Vec<_>>();
    drop(settings);

    let mut refreshed = serde_json::Map::new();
    let mut errors = serde_json::Map::new();
    for provider_id in &provider_ids {
        match state.refresh_models(provider_id).await {
            Ok(models) => {
                refreshed.insert(provider_id.clone(), json!(models.len()));
            }
            Err(error) => {
                warn!("{error}");
                errors.insert(provider_id.clone(), json!(error));
            }
        }
    }

    let model_cache = state
        .provider_registry
        .read()
        .await
        .model_cache_status(&provider_ids);
    let status = if errors.is_empty() { "ok" } else { "partial" };

    Json(json!({
        "status": status,
        "refreshed": refreshed,
        "errors": errors,
        "model_cache": model_cache,
    }))
    .into_response()
}

async fn provider_rate_limit_snapshots(
    state: &AppState,
    provider_ids: Vec<String>,
) -> std::collections::HashMap<String, Vec<aisub2api_providers::provider::RateLimitSnapshot>> {
    let mut snapshots = std::collections::HashMap::new();
    for provider_id in provider_ids {
        let Ok(provider) = state.get_or_create_provider(&provider_id).await else {
            continue;
        };
        if let Ok(provider_snapshots) = provider.rate_limit_snapshots().await
            && !provider_snapshots.is_empty()
        {
            snapshots.insert(provider_id, provider_snapshots);
        }
    }
    snapshots
}

#[cfg(test)]
fn stream_api_error_event(message: impl Into<String>) -> SseEvent {
    SseEvent {
        event: "error".to_string(),
        data: json!({
            "type": "error",
            "error": {
                "type": "api_error",
                "message": message.into()
            }
        }),
    }
}

fn sse_event_type(event: &SseEvent) -> String {
    event
        .data
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| (!event.event.is_empty()).then_some(event.event.as_str()))
        .unwrap_or("unknown")
        .to_string()
}

fn native_response_failure_metadata(event: &ProviderEvent) -> Option<UpstreamErrorMetadata> {
    aisub2api_providers::native_responses_failure_metadata(&event.response()?.data)
}
fn overloaded_status() -> StatusCode {
    StatusCode::from_u16(529).unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
}

fn overloaded_error(message: &str) -> ErrorResponse {
    ErrorResponse {
        r#type: "error".to_string(),
        error: AnthropicError {
            error_type: "overloaded_error".to_string(),
            message: message.to_string(),
        },
    }
}

fn overloaded_response(message: &str, retry_after: Option<u64>) -> Response {
    let mut response = error_response(overloaded_status(), &overloaded_error(message));
    response
        .headers_mut()
        .insert("x-should-retry", HeaderValue::from_static("true"));
    if let Some(secs) = retry_after
        && let Ok(header_value) = HeaderValue::from_str(&secs.to_string())
    {
        response.headers_mut().insert("retry-after", header_value);
    }
    response
}

fn is_retryable_upstream_error_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 500..=599)
}

fn provider_stream_error_terminal_reason(error: &ProviderError) -> &'static str {
    match error.without_upstream_metadata() {
        ProviderError::InvalidRequest(_) | ProviderError::RequestTooLarge(_) => "provider_error",
        _ => "stream_error",
    }
}

fn provider_error_kind(error: &ProviderError) -> &'static str {
    match error.without_upstream_metadata() {
        ProviderError::Authentication(_) => "authentication",
        ProviderError::RateLimited { .. } => "rate_limited",
        ProviderError::InvalidRequest(_) => "invalid_request",
        ProviderError::RequestTooLarge(_) => "request_too_large",
        ProviderError::ResponseTooLarge(_) => "response_too_large",
        ProviderError::Overloaded { .. } => "overloaded",
        ProviderError::PolicyCapacityUnavailable { .. } => "policy_capacity_unavailable",
        ProviderError::ModelNotFound(_) => "model_not_found",
        ProviderError::Timeout => "timeout",
        ProviderError::UpstreamError { .. } => "upstream",
        ProviderError::ServiceUnavailable(_) => "service_unavailable",
        ProviderError::FlexUnavailable(_) => "flex_unavailable",
        ProviderError::Network(_) => "network",
        ProviderError::WithUpstreamMetadata { .. } => unreachable!(),
    }
}

fn provider_error_to_response(error: &ProviderError) -> Response {
    let metadata = error.upstream_metadata();
    let mut response = match error.without_upstream_metadata() {
        ProviderError::Authentication(msg) => error_response(
            StatusCode::UNAUTHORIZED,
            &ErrorResponse::authentication(msg),
        ),
        ProviderError::RateLimited { retry_after } => {
            let mut response = error_response(
                StatusCode::TOO_MANY_REQUESTS,
                &ErrorResponse::rate_limit("rate limited by upstream"),
            );
            if let Some(secs) = retry_after
                && let Ok(header_value) = axum::http::HeaderValue::from_str(&secs.to_string())
            {
                response.headers_mut().insert("retry-after", header_value);
            }
            response
        }
        ProviderError::InvalidRequest(msg) => error_response(
            StatusCode::BAD_REQUEST,
            &ErrorResponse::invalid_request(msg),
        ),
        ProviderError::RequestTooLarge(msg) => error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &ErrorResponse::invalid_request(msg),
        ),
        ProviderError::ResponseTooLarge(msg) => {
            error_response(StatusCode::BAD_GATEWAY, &ErrorResponse::api_error(msg))
        }
        ProviderError::Overloaded {
            message,
            retry_after,
        } => overloaded_response(message, *retry_after),
        ProviderError::PolicyCapacityUnavailable {
            message,
            retry_after,
        } => overloaded_response(message, *retry_after),
        ProviderError::ModelNotFound(msg) => {
            error_response(StatusCode::NOT_FOUND, &ErrorResponse::not_found(msg))
        }
        ProviderError::Timeout => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            &ErrorResponse::timeout("upstream request timed out"),
        ),
        ProviderError::UpstreamError { status, body } => {
            error!("Upstream error (HTTP {status}): {body}");
            upstream_error_to_response(*status, body)
        }
        ProviderError::FlexUnavailable(msg) => {
            let mut response = error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &ErrorResponse::api_error(msg),
            );
            response
                .headers_mut()
                .insert("x-should-retry", HeaderValue::from_static("false"));
            response
        }
        ProviderError::ServiceUnavailable(msg) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &ErrorResponse::api_error(msg),
        ),
        ProviderError::Network(msg) => error_response(
            StatusCode::BAD_GATEWAY,
            &ErrorResponse::api_error(&format!("network error: {msg}")),
        ),
        ProviderError::WithUpstreamMetadata { .. } => unreachable!(),
    };
    attach_upstream_error_headers(&mut response, metadata);
    response
}

fn upstream_error_to_response(status: u16, body: &str) -> Response {
    let message = extract_upstream_error_message(body);
    match status {
        400 => error_response(
            StatusCode::BAD_REQUEST,
            &ErrorResponse::invalid_request(&message),
        ),
        403 => {
            let mut response =
                error_response(StatusCode::FORBIDDEN, &ErrorResponse::permission(&message));
            response
                .headers_mut()
                .insert("x-should-retry", HeaderValue::from_static("false"));
            response
        }
        422 => error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            &ErrorResponse::invalid_request(&message),
        ),
        413 => error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &ErrorResponse::invalid_request(&message),
        ),
        status if is_retryable_upstream_error_status(status) => overloaded_response(&message, None),
        _ => error_response(StatusCode::BAD_GATEWAY, &ErrorResponse::api_error(&message)),
    }
}

fn attach_upstream_error_headers(
    response: &mut Response,
    metadata: Option<&UpstreamErrorMetadata>,
) {
    let Some(metadata) = metadata else {
        return;
    };
    if let Ok(header_value) = HeaderValue::from_str(&metadata.status.to_string()) {
        response
            .headers_mut()
            .insert("x-upstream-status", header_value);
    }
    if let Some(request_id) = metadata.request_id.as_deref()
        && let Ok(header_value) = HeaderValue::from_str(request_id)
    {
        response
            .headers_mut()
            .insert("x-upstream-request-id", header_value);
    }
    if let Some(secs) = metadata.retry_after
        && !response.headers().contains_key("retry-after")
        && let Ok(header_value) = HeaderValue::from_str(&secs.to_string())
    {
        response.headers_mut().insert("retry-after", header_value);
    }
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

fn error_response(status: StatusCode, error: &ErrorResponse) -> Response {
    let body = serde_json::to_string(error).unwrap_or_default();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

fn mask_toml_keys(toml_str: &str) -> String {
    let mut result = String::new();
    for line in toml_str.lines() {
        let trimmed = line.trim();
        if (trimmed.starts_with("api_key") || trimmed.starts_with("auth_token"))
            && trimmed.contains('=')
            && let Some((key, _)) = trimmed.split_once('=')
        {
            result.push_str(&format!("{} = \"***\"", key.trim()));
            result.push('\n');
            continue;
        }
        result.push_str(line);
        result.push('\n');
    }
    result
}

#[cfg(test)]
fn extract_usage_from_event(data: &Value, usage: &mut TokenUsage) {
    let mut upstream = ProviderUsageMetadata::default();
    upstream.observe_messages(&data["message"]["usage"]);
    upstream.observe_messages(&data["usage"]);
    merge_provider_usage_metadata(&upstream, usage);
}

fn merge_observer_usage(state: &Arc<StdMutex<RequestObserverState>>, usage: &mut TokenUsage) {
    if let Ok(state) = state.lock() {
        merge_usage_snapshot(&state.stream_usage, usage);
    }
}

fn merge_provider_usage_metadata(provider_usage: &ProviderUsageMetadata, usage: &mut TokenUsage) {
    usage.input_tokens = usage.input_tokens.max(provider_usage.input_tokens);
    usage.output_tokens = usage.output_tokens.max(provider_usage.output_tokens);
    usage.reasoning_output_tokens = usage
        .reasoning_output_tokens
        .max(provider_usage.reasoning_output_tokens);
    usage.cache_creation_input_tokens = usage
        .cache_creation_input_tokens
        .max(provider_usage.cache_creation_input_tokens);
    usage.cache_read_input_tokens = usage
        .cache_read_input_tokens
        .max(provider_usage.cache_read_input_tokens);
}

fn merge_usage_snapshot(snapshot: &TokenUsage, usage: &mut TokenUsage) {
    usage.input_tokens = usage.input_tokens.max(snapshot.input_tokens);
    usage.output_tokens = usage.output_tokens.max(snapshot.output_tokens);
    usage.reasoning_output_tokens = usage
        .reasoning_output_tokens
        .max(snapshot.reasoning_output_tokens);
    usage.cache_creation_input_tokens = usage
        .cache_creation_input_tokens
        .max(snapshot.cache_creation_input_tokens);
    usage.cache_read_input_tokens = usage
        .cache_read_input_tokens
        .max(snapshot.cache_read_input_tokens);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use aisub2api_config::settings::{
        AdminConfig, HttpConfig, LimitsConfig, LogConfig, ModelAliasConfig, ModelConfig,
        ObservabilityConfig, ProviderConfig, ProviderType, ServerConfig,
    };
    use axum::body::to_bytes;

    use super::*;

    fn settings_with_provider(provider_type: ProviderType) -> aisub2api_config::Settings {
        let mut providers = HashMap::new();
        providers.insert(
            "test".to_string(),
            ProviderConfig {
                api_key: String::new(),
                base_url: String::new(),
                proxy: String::new(),
                provider_type: Some(provider_type),
                chatgpt: None,
                runtime: Default::default(),
                reasoning_markers: Default::default(),
            },
        );

        aisub2api_config::Settings {
            providers,
            model: ModelConfig {
                default: ModelAliasConfig::new("test/model"),
                reasoning: None,
                opus: None,
                sonnet: None,
                haiku: None,
            },
            server: ServerConfig {
                host: "127.0.0.1".to_string(),
                port: 0,
                auth_token: String::new(),
                ..ServerConfig::default()
            },
            admin: AdminConfig { auth_token: None },
            limits: LimitsConfig::default(),
            http: HttpConfig::default(),
            log: LogConfig::default(),
            observability: ObservabilityConfig::default(),
        }
    }

    fn test_stream_config() -> StreamResponseConfig {
        StreamResponseConfig {
            marker_mode: Default::default(),
            heartbeat_interval: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(120),
            overall_timeout: Duration::from_secs(600),
            tool_use_terminal_timeout: Duration::from_millis(50),
            max_non_stream_response_bytes: 32 * 1024 * 1024,
            max_retained_state_bytes: 32 * 1024 * 1024,
        }
    }

    #[test]
    fn stream_frame_batches_are_atomic() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);

        try_send_stream_frames(&tx, vec![b"first".to_vec(), b"second".to_vec()]).unwrap();
        assert_eq!(rx.try_recv().unwrap().unwrap(), b"firstsecond");

        tx.try_send(Ok(b"occupied".to_vec())).unwrap();
        assert_eq!(
            try_send_stream_frames(&tx, vec![b"third".to_vec(), b"fourth".to_vec()]),
            Err(StreamSendError::Full)
        );
        assert_eq!(rx.try_recv().unwrap().unwrap(), b"occupied");
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn non_stream_idle_watchdog_returns_504() {
        let state = AppState::new(settings_with_provider(ProviderType::OpenAI), None);
        let request = RequestMetricsContext {
            provider_id: "test".to_string(),
            model: "model".to_string(),
            initiator: "user",
        };
        let (_event_tx, event_rx) =
            tokio::sync::mpsc::channel::<Result<ProviderEvent, ProviderError>>(1);
        let request_permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        let stream_config = StreamResponseConfig {
            idle_timeout: Duration::from_millis(20),
            overall_timeout: Duration::from_secs(1),
            ..test_stream_config()
        };

        let response = collect_response(
            &state,
            &request,
            tokio_stream::wrappers::ReceiverStream::new(event_rx).boxed(),
            DeliveryContext {
                permits: StreamPermits {
                    _request: request_permit,
                    _provider: None,
                },
                settlement: Settlement::new(
                    &state,
                    &request,
                    std::time::Instant::now(),
                    Arc::new(StdMutex::new(RequestObserverState::default())),
                    None,
                ),
                stream_config,
                protocol: DownstreamProtocol::anthropic(),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            state
                .metrics
                .errors_total
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[tokio::test]
    async fn non_stream_eof_with_unfinished_tool_use_returns_504() {
        let state = AppState::new(settings_with_provider(ProviderType::OpenAI), None);
        let request = RequestMetricsContext {
            provider_id: "test".to_string(),
            model: "model".to_string(),
            initiator: "user",
        };
        let (event_tx, event_rx) =
            tokio::sync::mpsc::channel::<Result<ProviderEvent, ProviderError>>(2);
        event_tx.send(Ok(SseEvent{event:"message_start".into(),data:json!({"type":"message_start","message":{"type":"message","id":"msg","role":"assistant","content":[]}})}.into())).await.unwrap();
        event_tx
            .send(Ok(SseEvent {
                event: "content_block_start".to_string(),
                data: json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "call_1",
                        "name": "Read",
                        "input": {}
                    }
                }),
            }
            .into()))
            .await
            .unwrap();
        drop(event_tx);
        let request_permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();

        let response = collect_response(
            &state,
            &request,
            tokio_stream::wrappers::ReceiverStream::new(event_rx).boxed(),
            DeliveryContext {
                permits: StreamPermits {
                    _request: request_permit,
                    _provider: None,
                },
                settlement: Settlement::new(
                    &state,
                    &request,
                    std::time::Instant::now(),
                    Arc::new(StdMutex::new(RequestObserverState::default())),
                    None,
                ),
                stream_config: test_stream_config(),
                protocol: DownstreamProtocol::anthropic(),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test]
    async fn non_stream_response_budget_rejects_single_oversize_event() {
        let state = AppState::new(settings_with_provider(ProviderType::OpenAI), None);
        let request = RequestMetricsContext {
            provider_id: "test".to_string(),
            model: "model".to_string(),
            initiator: "user",
        };
        let event = ProviderEvent::from(SseEvent {
            event: "content_block_delta".to_string(),
            data: json!({
                "type": "content_block_delta",
                "delta": {"text": "oversize"}
            }),
        });
        let request_permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        let stream_config = StreamResponseConfig {
            max_non_stream_response_bytes: 1,
            ..test_stream_config()
        };

        let response = collect_response(
            &state,
            &request,
            futures::stream::iter([Ok(event)]).boxed(),
            DeliveryContext {
                permits: StreamPermits {
                    _request: request_permit,
                    _provider: None,
                },
                settlement: Settlement::new(
                    &state,
                    &request,
                    std::time::Instant::now(),
                    Arc::new(StdMutex::new(RequestObserverState::default())),
                    None,
                ),
                stream_config,
                protocol: DownstreamProtocol::anthropic(),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn non_stream_response_budget_counts_cumulative_events() {
        let state = AppState::new(settings_with_provider(ProviderType::OpenAI), None);
        let request = RequestMetricsContext {
            provider_id: "test".to_string(),
            model: "model".to_string(),
            initiator: "user",
        };
        let event = ProviderEvent::from(SseEvent {
            event: "content_block_delta".to_string(),
            data: json!({
                "type": "content_block_delta",
                "delta": {"text": "small"}
            }),
        });
        let event_size = event.retained_size_bytes().unwrap();
        let request_permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        let stream_config = StreamResponseConfig {
            max_non_stream_response_bytes: event_size,
            ..test_stream_config()
        };

        let response = collect_response(
            &state,
            &request,
            futures::stream::iter([Ok(event.clone()), Ok(event)]).boxed(),
            DeliveryContext {
                permits: StreamPermits {
                    _request: request_permit,
                    _provider: None,
                },
                settlement: Settlement::new(
                    &state,
                    &request,
                    std::time::Instant::now(),
                    Arc::new(StdMutex::new(RequestObserverState::default())),
                    None,
                ),
                stream_config,
                protocol: DownstreamProtocol::anthropic(),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn non_stream_tool_terminal_watchdog_returns_504() {
        let state = AppState::new(settings_with_provider(ProviderType::OpenAI), None);
        let request = RequestMetricsContext {
            provider_id: "test".to_string(),
            model: "model".to_string(),
            initiator: "user",
        };
        let (event_tx, event_rx) =
            tokio::sync::mpsc::channel::<Result<ProviderEvent, ProviderError>>(2);
        event_tx.send(Ok(SseEvent{event:"message_start".into(),data:json!({"type":"message_start","message":{"type":"message","id":"msg","role":"assistant","content":[]}})}.into())).await.unwrap();
        event_tx
            .send(Ok(SseEvent {
                event: "content_block_start".to_string(),
                data: json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "call_1",
                        "name": "Read",
                        "input": {}
                    }
                }),
            }
            .into()))
            .await
            .unwrap();
        let request_permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        let stream_config = StreamResponseConfig {
            idle_timeout: Duration::from_secs(1),
            overall_timeout: Duration::from_secs(1),
            tool_use_terminal_timeout: Duration::from_millis(20),
            ..test_stream_config()
        };

        let response = collect_response(
            &state,
            &request,
            tokio_stream::wrappers::ReceiverStream::new(event_rx).boxed(),
            DeliveryContext {
                permits: StreamPermits {
                    _request: request_permit,
                    _provider: None,
                },
                settlement: Settlement::new(
                    &state,
                    &request,
                    std::time::Instant::now(),
                    Arc::new(StdMutex::new(RequestObserverState::default())),
                    None,
                ),
                stream_config,
                protocol: DownstreamProtocol::anthropic(),
            },
        )
        .await;
        drop(event_tx);

        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    }

    #[derive(Clone, Default)]
    pub(super) struct BufferWriter(pub(super) Arc<StdMutex<Vec<u8>>>);

    impl std::io::Write for BufferWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufferWriter {
        type Writer = BufferWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn slow_content_summary_reports_only_the_longest_event_gap_and_content_type() {
        let mut gaps = BeforeContentGaps::default();
        for (kind, item, gap_ms) in [
            ("response.created", "", 0),
            ("response.output_item.added", "reasoning", 1),
            ("response.reasoning_summary_part.added", "", 2_900),
            ("response.output_item.added", "function_call", 100),
        ] {
            let event = ProviderEvent::Responses(SseEvent {
                event: kind.into(),
                data: json!({"type":kind,"item":{"type":item,"name":"private-name"},
                             "delta":"private-content"}),
            });
            gaps.record(kind, &event, gap_ms);
        }
        let buffer = BufferWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            gaps.log_if_slow("fast", "test-model", 500, 3_500);
            gaps.log_if_slow("slow", "test-model", 500, 3_501);
        });
        let log = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.lines().count(), 1);
        for field in [
            "slow",
            "wait_ms=3001",
            "max_gap_ms=2900",
            "max_gap_from=response.output_item.added/reasoning",
            "max_gap_to=response.reasoning_summary_part.added",
            "first_content_type=response.output_item.added/function_call",
        ] {
            assert!(log.contains(field), "missing {field}");
        }
        assert!(!log.contains("private-"));
    }

    #[tokio::test]
    async fn native_first_content_requires_successful_downstream_enqueue() {
        let created = json!({"type":"response.created"});
        let reasoning = json!({"type":"response.reasoning_text.delta","output_index":0,"item_id":"r","delta":"thinking"});
        let empty =
            json!({"type":"response.output_text.delta","output_index":1,"item_id":"m","delta":""});
        let text = json!({"type":"response.output_text.delta","output_index":1,"item_id":"m","delta":"answer"});
        let tool = json!({"type":"response.output_item.added","item":{"type":"function_call","name":"list"}});
        let completed = json!({"type":"response.completed","response":{"status":"completed"}});
        let mut blocked = vec![created.clone(); 64];
        blocked.push(text.clone());
        for (events, native_chatgpt, expected_content) in [
            (
                vec![created.clone(), reasoning.clone(), empty, completed.clone()],
                true,
                false,
            ),
            (
                vec![created, reasoning, text.clone(), completed.clone()],
                true,
                true,
            ),
            (vec![tool, completed.clone()], true, true),
            (vec![text, completed], false, false),
            (blocked, true, false),
        ] {
            let state = AppState::new(settings_with_provider(ProviderType::ChatGPT), None);
            let start = std::time::Instant::now() - Duration::from_millis(100);
            let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
            let permit = semaphore.clone().acquire_owned().await.unwrap();
            let observer_state = Arc::new(StdMutex::new(RequestObserverState::default()));
            let request = RequestMetricsContext {
                provider_id: "test".into(),
                model: "model".into(),
                initiator: "user",
            };
            let stream = futures::stream::iter(events.into_iter().map(|data| {
                Ok(ProviderEvent::Responses(SseEvent {
                    event: data["type"].as_str().unwrap().into(),
                    data,
                }))
            }))
            .boxed();
            let response = stream_response(
                &state,
                &request,
                stream,
                DeliveryContext {
                    permits: StreamPermits {
                        _request: permit,
                        _provider: None,
                    },
                    settlement: Settlement::new(
                        &state,
                        &request,
                        start,
                        observer_state.clone(),
                        Some(ObservabilityContext {
                            native_chatgpt,
                            request_id: "test".into(),
                            provider_id: "test".into(),
                            initiator: "user",
                            model: "model".into(),
                            stream: true,
                            start,
                            provider_setup_ms: 0,
                            upstream_connect_ms: 0,
                            idle_gap_ms: 30_000,
                            payload_stats: Default::default(),
                            observer_state,
                        }),
                    ),
                    stream_config: test_stream_config(),
                    protocol: DownstreamProtocol::responses("model", Default::default()),
                },
            )
            .await;
            // Hold the body unread until forwarding finishes to exercise the full queue.
            let _finished = semaphore.acquire().await.unwrap();
            let snapshot = state.metrics.to_json().await;
            let row = &snapshot["observability"]["recent"][0];
            assert!(row["first_event_ms"].is_number());
            if expected_content {
                assert!(row["first_content_ms"].as_u64().unwrap() >= 100);
            } else {
                assert_eq!(row["first_content_ms"], Value::Null);
            }
            assert_eq!(
                row["upstream_submitted_body_bytes"].as_u64(),
                native_chatgpt.then_some(0)
            );
            drop(response);
        }
    }

    #[tokio::test]
    async fn stream_latency_includes_time_before_upstream_stream_started() {
        let state = AppState::new(settings_with_provider(ProviderType::OpenAI), None);
        let request = RequestMetricsContext {
            provider_id: "test".to_string(),
            model: "model".to_string(),
            initiator: "user",
        };
        let permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        // Represents time already spent routing/connecting before Provider::send
        // returns its stream; no wall-clock sleep is needed for this regression.
        let start = std::time::Instant::now() - Duration::from_millis(500);
        let stream = futures::stream::iter([
            json!({"type":"message_start","message":{"type":"message","id":"m","role":"assistant","content":[]}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"})
        ].into_iter().map(|data|Ok(SseEvent{event:data["type"].as_str().unwrap().into(),data}.into())))
        .boxed();
        let response = stream_response(
            &state,
            &request,
            stream,
            DeliveryContext {
                permits: StreamPermits {
                    _request: permit,
                    _provider: None,
                },
                settlement: Settlement::new(
                    &state,
                    &request,
                    start,
                    Arc::new(StdMutex::new(RequestObserverState::default())),
                    Some(ObservabilityContext {
                        native_chatgpt: false,
                        request_id: "latency-fixture".to_string(),
                        provider_id: "test".to_string(),
                        initiator: "user",
                        model: "model".to_string(),
                        stream: true,
                        start,
                        provider_setup_ms: 0,
                        upstream_connect_ms: 500,
                        idle_gap_ms: 30_000,
                        payload_stats: Default::default(),
                        observer_state: Arc::new(StdMutex::new(RequestObserverState::default())),
                    }),
                ),
                stream_config: test_stream_config(),
                protocol: DownstreamProtocol::anthropic(),
            },
        )
        .await;
        to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let snapshot = state.metrics.to_json().await;
        let total = snapshot["avg_latency_ms"].as_u64().unwrap();
        assert!(
            total >= 500,
            "routing/upstream time was excluded: {total} ms"
        );
        let observed = &snapshot["observability"]["recent"][0];
        let stream_duration = observed["stream_duration_ms"].as_u64().unwrap();
        assert!(total.saturating_sub(stream_duration) >= 500);
        assert!(observed["total_latency_ms"].as_u64().unwrap() >= total);
    }

    #[tokio::test]
    async fn non_stream_overall_watchdog_fires_while_events_continue() {
        let state = AppState::new(settings_with_provider(ProviderType::OpenAI), None);
        let request = RequestMetricsContext {
            provider_id: "test".to_string(),
            model: "model".to_string(),
            initiator: "user",
        };
        let stream = tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(
            Duration::from_millis(5),
        ))
        .map(|_| {
            Ok(SseEvent {
                event: String::new(),
                data: json!({
                    "type": "content_block_delta",
                    "delta": {"text": "still running"}
                }),
            }
            .into())
        })
        .boxed();
        let request_permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();
        let stream_config = StreamResponseConfig {
            idle_timeout: Duration::from_millis(20),
            overall_timeout: Duration::from_millis(50),
            tool_use_terminal_timeout: Duration::from_secs(1),
            ..test_stream_config()
        };

        let response = collect_response(
            &state,
            &request,
            stream,
            DeliveryContext {
                permits: StreamPermits {
                    _request: request_permit,
                    _provider: None,
                },
                settlement: Settlement::new(
                    &state,
                    &request,
                    std::time::Instant::now(),
                    Arc::new(StdMutex::new(RequestObserverState::default())),
                    None,
                ),
                stream_config,
                protocol: DownstreamProtocol::anthropic(),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test]
    async fn concurrency_queue_full_response_is_not_retryable_for_all_protocols() {
        let protocols = [
            DownstreamProtocol::anthropic(),
            DownstreamProtocol::chat_completions("model", false),
            DownstreamProtocol::responses("model", serde_json::Map::new()),
        ];

        for protocol in protocols {
            let response = concurrency_queue_full_response(
                &protocol,
                "too many requests waiting for local concurrency",
            );

            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(response.headers().get("retry-after").is_none());
            assert_eq!(
                response.headers().get("x-should-retry").unwrap(),
                HeaderValue::from_static("false")
            );

            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["type"], "rate_limit_error");
            assert_eq!(
                body["error"]["message"],
                "too many requests waiting for local concurrency"
            );
        }
    }

    #[tokio::test]
    async fn concurrency_limiter_queues_until_capacity_is_available() {
        let limiter = ConcurrencyLimiter::new(1, 1);
        let active = limiter.acquire().await.unwrap();
        let waiting = limiter.acquire();
        tokio::pin!(waiting);

        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        assert_eq!(limiter.available_queue_slots(), 0);
        assert_eq!(
            limiter.acquire().await.unwrap_err(),
            ConcurrencyAcquireError::QueueFull
        );

        drop(active);
        let admitted = tokio::time::timeout(Duration::from_secs(1), &mut waiting)
            .await
            .expect("queued request should be admitted")
            .unwrap();
        assert_eq!(limiter.available_queue_slots(), 1);
        drop(admitted);
        assert_eq!(limiter.available_permits(), 1);
    }

    #[tokio::test]
    async fn dropping_queued_acquire_releases_queue_slot() {
        let limiter = ConcurrencyLimiter::new(1, 1);
        let active = limiter.acquire().await.unwrap();
        let mut waiting = Box::pin(limiter.acquire());

        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        assert_eq!(limiter.available_queue_slots(), 0);
        drop(waiting);
        assert_eq!(limiter.available_queue_slots(), 1);
        drop(active);
    }

    #[test]
    fn sse_body_response_disables_intermediary_buffering() {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let response = sse_body_response(rx);
        let headers = response.headers();

        assert_eq!(headers["content-type"], "text/event-stream");
        assert_eq!(headers["cache-control"], "no-cache, no-transform");
        assert_eq!(headers["connection"], "keep-alive");
        assert_eq!(headers["x-accel-buffering"], "no");
    }

    #[test]
    fn stream_api_error_event_uses_anthropic_error_shape() {
        let event = stream_api_error_event("upstream stream was malformed");

        assert_eq!(event.event, "error");
        assert_eq!(event.data["type"], "error");
        assert_eq!(event.data["error"]["type"], "api_error");
        assert_eq!(
            event.data["error"]["message"],
            "upstream stream was malformed"
        );
    }

    fn model_capability_fixture(model_id: &str) -> ModelInfo {
        ModelInfo {
            model_id: model_id.to_string(),
            vendor: Some("openai".to_string()),
            is_chat_default: None,
            capabilities: ModelCapabilities {
                endpoints: EndpointCapabilities {
                    anthropic_messages: CapabilityState::Unsupported,
                    openai_chat_completions: CapabilityState::Unsupported,
                    openai_responses: CapabilityState::Supported,
                },
                features: FeatureCapabilities {
                    thinking: CapabilityState::Supported,
                    reasoning_effort: CapabilityState::Supported,
                    ..Default::default()
                },
                limits: ModelLimits {
                    max_output_tokens: Some(128_000),
                    context_window: Some(400_000),
                    reasoning_effort_levels: vec!["low".to_string(), "high".to_string()],
                    ..Default::default()
                },
                quality: QualityGateCapabilities {
                    prompt_cache: PromptCacheCapability::basic(),
                    token_counting: TokenCountingCapability::rough(),
                    ..Default::default()
                },
                responses: Some(ResponsesCapabilities {
                    unsupported_parameters: vec!["max_output_tokens".to_string()],
                    ..ResponsesCapabilities::streaming_stateless(CapabilityState::Supported)
                }),
                supported_parameters: vec!["messages".to_string(), "thinking".to_string()],
                ..Default::default()
            },
        }
    }

    fn request_with_system(system: Option<SystemPrompt>) -> MessagesRequest {
        MessagesRequest {
            model: "test/model".to_string(),
            system,
            messages: vec![],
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
        }
    }

    #[test]
    fn alias_reasoning_effort_injects_fixed_request_value() {
        let mut request = request_with_system(None);

        apply_alias_reasoning_effort(&mut request, Some(ModelReasoningEffort::High));

        assert_eq!(
            request
                .extra
                .get("reasoning_effort")
                .and_then(Value::as_str),
            Some("high")
        );
    }

    #[test]
    fn alias_reasoning_effort_accepts_max_request_value() {
        let mut request = request_with_system(None);

        apply_alias_reasoning_effort(&mut request, Some(ModelReasoningEffort::Max));

        assert_eq!(
            request
                .extra
                .get("reasoning_effort")
                .and_then(Value::as_str),
            Some("max")
        );
    }

    #[test]
    fn alias_reasoning_effort_default_preserves_intent_behavior() {
        let mut request = request_with_system(None);

        apply_alias_reasoning_effort(&mut request, Some(ModelReasoningEffort::Auto));

        assert!(!request.extra.contains_key("reasoning_effort"));
    }

    #[test]
    fn alias_reasoning_effort_overrides_request_reasoning_fields() {
        let mut request = request_with_system(None);
        request.thinking = Some(ThinkingConfig {
            r#type: Some("adaptive".to_string()),
            budget_tokens: None,
            ..Default::default()
        });
        request
            .extra
            .insert("reasoning".to_string(), json!({"effort": "low"}));
        request
            .extra
            .insert("reasoning_effort".to_string(), json!("medium"));

        apply_alias_reasoning_effort(&mut request, Some(ModelReasoningEffort::High));

        assert_eq!(
            request
                .extra
                .get("reasoning_effort")
                .and_then(Value::as_str),
            Some("high")
        );
        assert!(!request.extra.contains_key("reasoning"));
        assert!(request.thinking.is_none());
    }

    #[test]
    fn native_responses_alias_effort_preserves_other_reasoning_controls() {
        let mut body = json!({
            "reasoning": {
                "effort": "low",
                "summary": "auto",
                "context": "all_turns"
            }
        });

        apply_responses_alias_reasoning_effort(
            body.as_object_mut().unwrap(),
            Some(ModelReasoningEffort::High),
        );

        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert_eq!(body["reasoning"]["context"], "all_turns");
    }

    #[test]
    fn native_responses_headers_keep_protocol_metadata_and_drop_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer downstream".parse().unwrap());
        headers.insert("x-api-key", "downstream".parse().unwrap());
        headers.insert("cookie", "secret=true".parse().unwrap());
        headers.insert("x-client-request-id", "client-owned".parse().unwrap());
        headers.insert("x-codex-turn-state", "state-1".parse().unwrap());
        headers.insert("x-codex-beta-features", "feature-1".parse().unwrap());

        let forwarded = native_responses_request_headers(&headers);

        assert_eq!(forwarded["x-codex-turn-state"], "state-1");
        assert_eq!(forwarded["x-codex-beta-features"], "feature-1");
        for name in [
            "authorization",
            "x-api-key",
            "cookie",
            "x-client-request-id",
        ] {
            assert!(forwarded.get(name).is_none(), "unexpected header: {name}");
        }
    }

    #[test]
    fn reasoning_marker_mode_is_internal_to_openai_compatible_providers() {
        let mut request = request_with_system(None);

        apply_reasoning_marker_mode(
            &mut request,
            &ProviderType::OpenAI,
            ReasoningMarkerMode::LegacyTags,
        );

        assert_eq!(
            request
                .extra
                .get(REASONING_MARKER_MODE_EXTRA_KEY)
                .and_then(Value::as_str),
            Some("legacy_tags")
        );

        let mut anthropic_request = request_with_system(None);
        apply_reasoning_marker_mode(
            &mut anthropic_request,
            &ProviderType::Anthropic,
            ReasoningMarkerMode::LegacyTags,
        );
        assert!(
            !anthropic_request
                .extra
                .contains_key(REASONING_MARKER_MODE_EXTRA_KEY)
        );
    }

    #[test]
    fn request_intent_reads_metadata_intent() {
        let mut request = request_with_system(None);
        request.metadata = Some(json!({"intent": "deep_think"}));

        assert_eq!(request_intent(&request), Some("deep_think"));
    }

    #[test]
    fn client_session_metadata_uses_safe_headers_when_missing() {
        let mut request = request_with_system(None);
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-claude-session-id",
            HeaderValue::from_static("session-123"),
        );

        attach_client_session_metadata(&mut request, &headers);

        assert_eq!(
            request
                .extra
                .get("client_session_id")
                .and_then(Value::as_str),
            Some("session-123")
        );
    }

    #[test]
    fn client_session_metadata_preserves_explicit_request_value() {
        let mut request = request_with_system(None);
        request
            .extra
            .insert("client_session_id".to_string(), json!("explicit-session"));
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-claude-session-id",
            HeaderValue::from_static("header-session"),
        );

        attach_client_session_metadata(&mut request, &headers);

        assert_eq!(
            request
                .extra
                .get("client_session_id")
                .and_then(Value::as_str),
            Some("explicit-session")
        );
    }

    #[test]
    fn client_session_metadata_attaches_session_alongside_thread_scope() {
        let mut request = request_with_system(None);
        request
            .extra
            .insert("thread_id".to_string(), json!("thread-123"));
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-claude-thread-id",
            HeaderValue::from_static("header-thread"),
        );
        headers.insert(
            "x-claude-session-id",
            HeaderValue::from_static("session-456"),
        );

        attach_client_session_metadata(&mut request, &headers);

        assert_eq!(
            request
                .extra
                .get("client_session_id")
                .and_then(Value::as_str),
            Some("session-456")
        );
        assert_eq!(
            request.extra.get("thread_id").and_then(Value::as_str),
            Some("thread-123")
        );
    }

    #[test]
    fn claude_context_beta_header_marks_virtual_one_million_request() {
        let mut request = request_with_system(None);
        let mut headers = HeaderMap::new();
        headers.insert(
            "anthropic-beta",
            HeaderValue::from_static("other-beta, context-1m-2025-08-07"),
        );

        attach_virtual_context_metadata(&mut request, &headers);

        assert_eq!(
            request.extra.get(VIRTUAL_CONTEXT_1M_EXTRA_KEY),
            Some(&Value::Bool(true))
        );
    }

    #[tokio::test]
    async fn virtual_context_marker_is_scoped_to_chatgpt_provider() {
        let mut request = request_with_system(None);
        request
            .extra
            .insert(VIRTUAL_CONTEXT_1M_EXTRA_KEY.to_string(), Value::Bool(true));

        configure_messages(&mut request, &HeaderMap::new(), &ProviderType::ChatGPT);
        assert_eq!(
            request.extra.get(VIRTUAL_CONTEXT_1M_EXTRA_KEY),
            Some(&Value::Bool(true))
        );
        configure_messages(&mut request, &HeaderMap::new(), &ProviderType::OpenAI);
        assert!(!request.extra.contains_key(VIRTUAL_CONTEXT_1M_EXTRA_KEY));
    }

    #[test]
    fn chatgpt_subagent_marker_resolves_agent_initiator() {
        let settings = settings_with_provider(ProviderType::ChatGPT);
        let request = request_with_system(Some(SystemPrompt::Text(
            "prefix __SUBAGENT_MARKER__ suffix".to_string(),
        )));

        assert_eq!(
            resolve_request_initiator(&settings, "test", &request),
            "agent"
        );
    }

    #[test]
    fn openai_subagent_marker_stays_user_initiator() {
        let settings = settings_with_provider(ProviderType::OpenAI);
        let request = request_with_system(Some(SystemPrompt::Text(
            "prefix __SUBAGENT_MARKER__ suffix".to_string(),
        )));

        assert_eq!(
            resolve_request_initiator(&settings, "test", &request),
            "user"
        );
    }

    #[test]
    fn extracts_anthropic_upstream_error_message() {
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad thinking block"}}"#;

        assert_eq!(extract_upstream_error_message(body), "bad thinking block");
    }

    #[test]
    fn upstream_400_maps_to_invalid_request_response() {
        let response = upstream_error_to_response(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"bad request"}}"#,
        );

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn responses_disconnect_releases_idle_stream_after_last_consumer() {
        {
            let state = AppState::new(settings_with_provider(ProviderType::OpenAI), None);
            let request = RequestMetricsContext {
                provider_id: "test".to_string(),
                model: "model".to_string(),
                initiator: "user",
            };

            let (event_tx, event_rx) = tokio::sync::mpsc::channel(2);
            let limiter = Arc::new(tokio::sync::Semaphore::new(1));
            let response = stream_response(
                &state,
                &request,
                tokio_stream::wrappers::ReceiverStream::new(event_rx).boxed(),
                DeliveryContext {
                    permits: StreamPermits {
                        _request: limiter.clone().acquire_owned().await.unwrap(),
                        _provider: None,
                    },
                    settlement: Settlement::new(
                        &state,
                        &request,
                        std::time::Instant::now(),
                        Arc::new(StdMutex::new(RequestObserverState::default())),
                        None,
                    ),
                    stream_config: test_stream_config(),
                    protocol: DownstreamProtocol::responses("model", Default::default()),
                },
            )
            .await;
            drop(response);
            tokio::time::timeout(Duration::from_secs(2), event_tx.closed())
                .await
                .expect("last consumer disconnect must drop the idle provider stream");
            let _permit = tokio::time::timeout(Duration::from_secs(2), limiter.acquire())
                .await
                .expect("request permit must be released")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn stream_times_out_unfinished_tool_use() {
        let state = AppState::new(settings_with_provider(ProviderType::OpenAI), None);
        let request = RequestMetricsContext {
            provider_id: "test".to_string(),
            model: "model".to_string(),
            initiator: "user",
        };
        let (event_tx, event_rx) =
            tokio::sync::mpsc::channel::<Result<ProviderEvent, ProviderError>>(2);
        let request_permit = Arc::new(tokio::sync::Semaphore::new(1))
            .acquire_owned()
            .await
            .unwrap();

        let response = stream_response(
            &state,
            &request,
            tokio_stream::wrappers::ReceiverStream::new(event_rx).boxed(),
            DeliveryContext {
                permits: StreamPermits {
                    _request: request_permit,
                    _provider: None,
                },
                settlement: Settlement::new(
                    &state,
                    &request,
                    std::time::Instant::now(),
                    Arc::new(StdMutex::new(RequestObserverState::default())),
                    None,
                ),
                stream_config: test_stream_config(),
                protocol: DownstreamProtocol::anthropic(),
            },
        )
        .await;

        event_tx.send(Ok(SseEvent{event:"message_start".into(),data:json!({"type":"message_start","message":{"type":"message","id":"msg","role":"assistant","content":[]}})}.into())).await.unwrap();
        event_tx
            .send(Ok(SseEvent {
                event: "content_block_start".to_string(),
                data: json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "call_1",
                        "name": "Read",
                        "input": {}
                    }
                }),
            }
            .into()))
            .await
            .unwrap();

        let body = tokio::time::timeout(
            Duration::from_secs(1),
            to_bytes(response.into_body(), usize::MAX),
        )
        .await
        .expect("tool_use watchdog should finish the response")
        .unwrap();
        let body = std::str::from_utf8(&body).unwrap();

        assert!(body.contains("content_block_start"));
        assert!(body.contains("event: error"));
        assert!(body.contains("tool_use stream did not reach message_stop"));
        assert_eq!(
            state
                .metrics
                .errors_total
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[tokio::test]
    async fn upstream_validation_errors_remain_422_for_all_downstream_protocols() {
        let message = "tools.0.defer_loading: Extra inputs are not permitted";
        let error = ProviderError::UpstreamError {
            status: 422,
            body: json!({"type": "error", "error": {
                "type": "invalid_request_error", "message": message
            }})
            .to_string(),
        };
        for response in [
            provider_error_to_response(&error),
            crate::downstream::provider_error_response(
                &DownstreamProtocol::chat_completions("model", false),
                &error,
            ),
            crate::downstream::provider_error_response(
                &DownstreamProtocol::responses("model", Default::default()),
                &error,
            ),
        ] {
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert_eq!(body["error"]["message"], message);
        }
    }

    #[tokio::test]
    async fn upstream_forbidden_errors_are_terminal_for_all_downstream_protocols() {
        for body in [
            "<html><body>Unable to load site</body></html>".to_string(),
            json!({"error": {"message": "Access denied"}}).to_string(),
        ] {
            let error = ProviderError::UpstreamError {
                status: 403,
                body: body.clone(),
            }
            .with_upstream_metadata(UpstreamErrorMetadata {
                status: 403,
                request_id: Some("req-forbidden".to_string()),
                ..Default::default()
            });
            for response in [
                provider_error_to_response(&error),
                crate::downstream::provider_error_response(
                    &DownstreamProtocol::chat_completions("model", false),
                    &error,
                ),
                crate::downstream::provider_error_response(
                    &DownstreamProtocol::responses("model", Default::default()),
                    &error,
                ),
            ] {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                assert_eq!(response.headers()["x-should-retry"], "false");
                assert_eq!(response.headers()["x-upstream-status"], "403");
                assert_eq!(response.headers()["x-upstream-request-id"], "req-forbidden");
                let response_body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let response_body: Value = serde_json::from_slice(&response_body).unwrap();
                assert_eq!(response_body["error"]["type"], "permission_error");
                assert_eq!(
                    response_body["error"]["message"],
                    if body.starts_with('<') {
                        body.as_str()
                    } else {
                        "Access denied"
                    }
                );
            }
        }
    }

    #[tokio::test]
    async fn flex_capacity_errors_are_terminal_for_all_downstream_protocols() {
        let error = ProviderError::FlexUnavailable("no Flex capacity".to_string());
        for response in [
            provider_error_to_response(&error),
            crate::downstream::provider_error_response(
                &DownstreamProtocol::chat_completions("model", false),
                &error,
            ),
            crate::downstream::provider_error_response(
                &DownstreamProtocol::responses("model", serde_json::Map::new()),
                &error,
            ),
        ] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()["x-should-retry"], "false");
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["message"], "no Flex capacity");
        }
    }

    #[tokio::test]
    async fn provider_overloaded_maps_to_retryable_529_response() {
        let response = provider_error_to_response(&ProviderError::Overloaded {
            message: "upstream overloaded".to_string(),
            retry_after: Some(3),
        });

        assert_eq!(response.status().as_u16(), 529);
        assert_eq!(
            response.headers().get("retry-after").unwrap(),
            HeaderValue::from_static("3")
        );
        assert_eq!(
            response.headers().get("x-should-retry").unwrap(),
            HeaderValue::from_static("true")
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["type"], "overloaded_error");
        assert_eq!(body["error"]["message"], "upstream overloaded");
    }

    #[tokio::test]
    async fn policy_capacity_preserves_retry_advice_for_all_downstream_protocols() {
        let error = ProviderError::PolicyCapacityUnavailable {
            message: "policy route unavailable".to_string(),
            retry_after: Some(45),
        };
        for response in [
            provider_error_to_response(&error),
            crate::downstream::provider_error_response(
                &DownstreamProtocol::chat_completions("model", false),
                &error,
            ),
            crate::downstream::provider_error_response(
                &DownstreamProtocol::responses("model", serde_json::Map::new()),
                &error,
            ),
        ] {
            assert_eq!(response.status().as_u16(), 529);
            assert_eq!(response.headers()["retry-after"], "45");
            assert_eq!(response.headers()["x-should-retry"], "true");
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["message"], "policy route unavailable");
        }
    }

    #[test]
    fn request_too_large_stream_error_uses_provider_error_reason() {
        let error = ProviderError::RequestTooLarge("too long".to_string());

        assert_eq!(
            provider_stream_error_terminal_reason(&error),
            "provider_error"
        );
        assert_eq!(provider_error_kind(&error), "request_too_large");
    }

    #[tokio::test]
    async fn request_too_large_provider_error_maps_to_413() {
        let response =
            provider_error_to_response(&ProviderError::RequestTooLarge("too long".to_string()));

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["message"], "too long");
    }

    #[tokio::test]
    async fn provider_error_response_exposes_safe_upstream_headers() {
        let response = provider_error_to_response(
            &ProviderError::RateLimited {
                retry_after: Some(5),
            }
            .with_upstream_metadata(UpstreamErrorMetadata {
                status: 429,
                code: None,
                error_type: None,
                retry_after: Some(5),
                request_id: Some("req_abc".to_string()),
                message: Some("slow down".to_string()),
                body_preview: None,
                headers: Vec::new(),
            }),
        );

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.headers().get("retry-after").unwrap(),
            HeaderValue::from_static("5")
        );
        assert_eq!(
            response.headers().get("x-upstream-status").unwrap(),
            HeaderValue::from_static("429")
        );
        assert_eq!(
            response.headers().get("x-upstream-request-id").unwrap(),
            HeaderValue::from_static("req_abc")
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["type"], "rate_limit_error");
        assert_eq!(body["error"]["message"], "rate limited by upstream");
    }

    #[tokio::test]
    async fn upstream_529_maps_to_overloaded_error_response() {
        let response = upstream_error_to_response(
            529,
            r#"{"error":{"type":"overloaded_error","message":"too busy"}}"#,
        );

        assert_eq!(response.status().as_u16(), 529);
        assert_eq!(
            response.headers().get("x-should-retry").unwrap(),
            HeaderValue::from_static("true")
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["type"], "overloaded_error");
        assert_eq!(body["error"]["message"], "too busy");
    }

    #[tokio::test]
    async fn retryable_upstream_errors_map_to_overloaded_response() {
        for status in [408, 409, 500, 502, 503, 504] {
            let response = upstream_error_to_response(
                status,
                r#"{"error":{"type":"upstream_error","message":"temporary upstream failure"}}"#,
            );

            assert_eq!(response.status().as_u16(), 529);
            assert_eq!(
                response.headers().get("x-should-retry").unwrap(),
                HeaderValue::from_static("true")
            );

            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["type"], "overloaded_error");
            assert_eq!(body["error"]["message"], "temporary upstream failure");
        }
    }

    #[test]
    fn request_payload_stats_counts_blocks_without_storing_content() {
        let mut request = request_with_system(Some(SystemPrompt::Blocks(vec![Content::Text {
            text: "system".to_string(),
        }])));
        request.messages = vec![Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                Content::Text {
                    text: "hello".to_string(),
                },
                Content::ToolResult {
                    tool_use_id: "toolu_1".to_string(),
                    content: Some(json!([{"type": "text", "text": "tool output"}])),
                    is_error: None,
                },
            ]),
        }];

        let stats = request_payload_stats(&request);

        assert_eq!(stats.messages, 1);
        assert_eq!(stats.content_blocks, 3);
        assert_eq!(stats.tool_results, 1);
        assert_eq!(
            stats.text_bytes,
            "system".len() as u64 + "hello".len() as u64 + "tool output".len() as u64
        );
    }

    #[test]
    fn provider_request_observer_merges_request_metadata() {
        let state = Arc::new(StdMutex::new(RequestObserverState::default()));
        let observer = provider_request_observer(state.clone());

        observer(ProviderRequestObserverEvent {
            event: ProviderRequestObserverEventKind::RequestMetadata,
            request_metadata: Some(ProviderRequestMetadata {
                submitted_attempt_body_bytes: Some(120),
                continuation_fallback_used: Some(true),
                fallback_reason: Some("previous_response_not_found".to_string()),
                context_upstream_overflow: Some(true),
                ..ProviderRequestMetadata::default()
            }),
            ..ProviderRequestObserverEvent::default()
        });
        observer(ProviderRequestObserverEvent {
            event: ProviderRequestObserverEventKind::RequestMetadata,
            request_metadata: Some(ProviderRequestMetadata {
                transport: Some("sse".to_string()),
                request_body_bytes: Some(1_000),
                upstream_send_body_bytes: Some(800),
                submitted_attempt_body_bytes: Some(300),
                prompt_cache_key_present: Some(true),
                prompt_cache_key_source: Some("client".to_string()),
                stable_client_conversation_id_present: Some(true),
                synthetic_stable_client_conversation_id: Some(false),
                virtual_context_1m: Some(true),
                context_estimated_tokens: Some(340_000),
                context_safe_input_limit: Some(339_000),
                context_model_window: Some(372_000),
                context_estimator_source: Some("full_rough".to_string()),
                context_compact_kind: Some("none".to_string()),
                context_compressible_history: Some(true),
                context_local_blocked: Some(true),
                ..ProviderRequestMetadata::default()
            }),
            ..ProviderRequestObserverEvent::default()
        });

        let state = state.lock().unwrap();
        assert_eq!(state.submitted_body_bytes, 420);
        assert_eq!(state.request_metadata.transport.as_deref(), Some("sse"));
        assert_eq!(
            state.request_metadata.continuation_fallback_used,
            Some(true)
        );
        assert_eq!(
            state.request_metadata.fallback_reason.as_deref(),
            Some("previous_response_not_found")
        );
        assert_eq!(state.request_metadata.request_body_bytes, Some(1_000));
        assert_eq!(state.request_metadata.upstream_send_body_bytes, Some(800));
        assert_eq!(state.request_metadata.prompt_cache_key_present, Some(true));
        assert_eq!(
            state.request_metadata.prompt_cache_key_source.as_deref(),
            Some("client")
        );
        assert_eq!(
            state.request_metadata.stable_client_conversation_id_present,
            Some(true)
        );
        assert_eq!(
            state
                .request_metadata
                .synthetic_stable_client_conversation_id,
            Some(false)
        );
        assert_eq!(state.request_metadata.virtual_context_1m, Some(true));
        assert_eq!(
            state.request_metadata.context_estimated_tokens,
            Some(340_000)
        );
        assert_eq!(state.request_metadata.context_local_blocked, Some(true));
        assert_eq!(state.request_metadata.context_upstream_overflow, Some(true));
    }

    #[test]
    fn provider_request_observer_merges_stream_usage_metadata() {
        let state = Arc::new(StdMutex::new(RequestObserverState::default()));
        let observer = provider_request_observer(state.clone());

        observer(ProviderRequestObserverEvent {
            event: ProviderRequestObserverEventKind::StreamMetadata,
            stream_metadata: Some(aisub2api_providers::provider::ProviderStreamMetadata {
                usage: Some(ProviderUsageMetadata {
                    input_tokens: 42,
                    output_tokens: 9,
                    reasoning_output_tokens: 4,
                    cache_creation_input_tokens: 3,
                    cache_read_input_tokens: 5,
                }),
                model: Some("gpt-4".to_string()),
                request_id: Some("chatcmpl-1".to_string()),
                stop_reason: Some("stop".to_string()),
            }),
            ..ProviderRequestObserverEvent::default()
        });

        let mut usage = TokenUsage {
            input_tokens: 1,
            output_tokens: 2,
            reasoning_output_tokens: 0,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        };
        merge_observer_usage(&state, &mut usage);

        assert_eq!(usage.input_tokens, 42);
        assert_eq!(usage.output_tokens, 9);
        assert_eq!(usage.reasoning_output_tokens, 4);
        assert_eq!(usage.cache_creation_input_tokens, 3);
        assert_eq!(usage.cache_read_input_tokens, 5);
    }

    #[test]
    fn usage_extraction_keeps_final_token_snapshot() {
        let mut usage = TokenUsage::default();
        extract_usage_from_event(
            &json!({
                "type": "message_start",
                "message": {
                    "usage": {
                        "input_tokens": 12,
                        "output_tokens": 0
                    }
                }
            }),
            &mut usage,
        );
        extract_usage_from_event(
            &json!({
                "type": "message_delta",
                "usage": {
                    "input_tokens": 12,
                    "output_tokens": 7,
                    "reasoning_output_tokens": 3
                }
            }),
            &mut usage,
        );
        extract_usage_from_event(
            &json!({
                "type": "message_delta",
                "usage": {
                    "input_tokens": 12,
                    "output_tokens": 7
                }
            }),
            &mut usage,
        );

        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 7);
        assert_eq!(usage.reasoning_output_tokens, 3);
    }

    #[test]
    fn usage_extraction_keeps_cache_token_snapshot() {
        let mut usage = TokenUsage::default();
        extract_usage_from_event(
            &json!({
                "type": "message_start",
                "message": {
                    "usage": {
                        "input_tokens": 30,
                        "cache_creation_input_tokens": 5,
                        "cache_read_input_tokens": 10
                    }
                }
            }),
            &mut usage,
        );
        extract_usage_from_event(
            &json!({
                "type": "message_delta",
                "usage": {
                    "input_tokens": 30,
                    "output_tokens": 4,
                    "cache_creation_input_tokens": 5,
                    "cache_read_input_tokens": 10
                }
            }),
            &mut usage,
        );

        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.cache_creation_input_tokens, 5);
        assert_eq!(usage.cache_read_input_tokens, 10);
    }

    #[test]
    fn request_features_detects_used_capabilities() {
        let mut request = request_with_system(Some(SystemPrompt::Text("system".to_string())));
        request.stream = true;
        request.temperature = Some(0.2);
        request.stop_sequences = Some(vec!["stop".to_string()]);
        request.thinking = Some(ThinkingConfig {
            r#type: Some("enabled".to_string()),
            budget_tokens: Some(1024),
            ..Default::default()
        });
        request.tools = Some(vec![Tool {
            name: "read".to_string(),
            description: None,
            input_schema: json!({"type": "object"}),
            extra: Default::default(),
        }]);
        request.tool_choice = Some(json!({"type": "auto"}));
        request
            .extra
            .insert("reasoning_effort".to_string(), json!("high"));
        request
            .extra
            .insert("prompt_cache_key".to_string(), json!("session-key"));
        request
            .extra
            .insert("service_tier".to_string(), json!("priority"));
        request.extra.insert(
            "response_format".to_string(),
            json!({"type": "json_object"}),
        );
        request
            .extra
            .insert("strict_tools".to_string(), json!(true));
        request
            .extra
            .insert("token_efficient_tools".to_string(), json!(true));
        request
            .extra
            .insert("context_management".to_string(), json!({"edits": []}));
        request.messages = vec![Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![Content::Unknown(json!({
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "..."}
            }))]),
        }];

        let features = RequestFeatures::from_request(&request);

        assert!(features.streaming);
        assert!(features.system_prompt);
        assert!(features.tools);
        assert!(features.tool_choice);
        assert!(features.thinking);
        assert!(features.reasoning_effort);
        assert!(features.vision);
        assert!(features.sampling);
        assert!(features.stop_sequences);
        assert!(features.prompt_cache_key);
        assert!(features.fast_mode);
        assert!(features.structured_outputs);
        assert!(features.strict_tools);
        assert!(features.token_efficient_tools);
        assert!(features.context_management);
    }

    #[test]
    fn claude_code_effort_does_not_require_structured_outputs() {
        let request: MessagesRequest = serde_json::from_str(include_str!(
            "../tests/fixtures/claude_code/messages_request.json"
        ))
        .unwrap();
        let capabilities = ModelCapabilities {
            features: FeatureCapabilities {
                reasoning_effort: CapabilityState::Supported,
                ..Default::default()
            },
            quality: QualityGateCapabilities {
                structured_outputs: CapabilityState::Unsupported,
                ..Default::default()
            },
            ..Default::default()
        };
        let features = RequestFeatures::from_request(&request);
        assert!(features.reasoning_effort);
        assert!(!features.structured_outputs);
        validate_request_capabilities("test", &request.model, &capabilities, &features).unwrap();

        let mut request = request;
        request.extra.get_mut("output_config").unwrap()["format"] =
            json!({"type": "json_schema", "schema": {"type": "object"}});
        let error = validate_request_capabilities(
            "test",
            &request.model,
            &capabilities,
            &RequestFeatures::from_request(&request),
        )
        .unwrap_err();
        assert!(error.error.message.contains("structured outputs"));
    }

    #[test]
    fn anthropic_protocol_headers_are_scoped() {
        let mut headers = HeaderMap::new();
        headers.append(
            "anthropic-beta",
            HeaderValue::from_static("effort-2025-11-24"),
        );
        headers.append(
            "anthropic-beta",
            HeaderValue::from_static("context-management-2025-06-27"),
        );
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer client-secret"),
        );
        headers.insert("cookie", HeaderValue::from_static("client-cookie"));
        let forwarded = anthropic_messages_request_headers(&headers, &ProviderType::Anthropic);
        assert_eq!(forwarded.get_all("anthropic-beta").iter().count(), 2);
        assert_eq!(forwarded["anthropic-version"], "2023-06-01");
        assert!(forwarded.get("authorization").is_none());
        assert!(forwarded.get("cookie").is_none());
        assert_eq!(
            anthropic_messages_request_headers(
                &headers,
                &ProviderType::CustomAnthropic("gateway".to_string())
            ),
            forwarded
        );
        for provider in [ProviderType::OpenAI, ProviderType::ChatGPT] {
            assert!(anthropic_messages_request_headers(&headers, &provider).is_empty());
        }
    }

    #[test]
    fn capability_validation_rejects_explicitly_unsupported_features() {
        let capabilities = ModelCapabilities {
            features: FeatureCapabilities {
                tools: CapabilityState::Unsupported,
                ..Default::default()
            },
            ..Default::default()
        };
        let features = RequestFeatures {
            tools: true,
            ..Default::default()
        };

        let error = validate_request_capabilities("openai", "gpt-x", &capabilities, &features)
            .expect_err("unsupported tools should fail");

        assert_eq!(error.error.error_type, "invalid_request_error");
        assert!(error.error.message.contains("does not support tools"));
    }

    #[test]
    fn capability_validation_rejects_explicitly_unsupported_quality_gates() {
        let capabilities = ModelCapabilities {
            quality: QualityGateCapabilities {
                strict_tools: CapabilityState::Unsupported,
                ..Default::default()
            },
            ..Default::default()
        };
        let features = RequestFeatures {
            strict_tools: true,
            ..Default::default()
        };

        let error = validate_request_capabilities("openai", "gpt-x", &capabilities, &features)
            .expect_err("unsupported strict tools should fail");

        assert_eq!(error.error.error_type, "invalid_request_error");
        assert!(
            error
                .error
                .message
                .contains("does not support strict tools")
        );
    }

    #[test]
    fn capability_validation_allows_unknown_features() {
        let capabilities = ModelCapabilities::default();
        let features = RequestFeatures {
            tools: true,
            thinking: true,
            vision: true,
            structured_outputs: true,
            strict_tools: true,
            ..Default::default()
        };

        validate_request_capabilities("custom", "model", &capabilities, &features).unwrap();
    }

    #[tokio::test]
    async fn admin_refresh_models_requires_admin_auth() {
        let mut settings = settings_with_provider(ProviderType::OpenAI);
        settings.admin.auth_token = Some("admin-secret".to_string());
        let state = AppState::new(settings, None);

        let response = admin_refresh_models(State(state), HeaderMap::new()).await;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn admin_metrics_includes_model_capabilities() {
        let settings = settings_with_provider(ProviderType::ChatGPT);
        let state = AppState::new(settings, None);
        state
            .provider_registry
            .write()
            .await
            .cache_models("test", vec![model_capability_fixture("gpt-5.5")]);
        state
            .record_provider_error("chatgpt", "token refresh failed")
            .await;

        let response = admin_metrics(State(state), HeaderMap::new()).await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(body["server_version"], env!("CARGO_PKG_VERSION"));

        assert_eq!(
            body["model_capabilities"]["test/gpt-5.5"]["capabilities"]["limits"]["max_output_tokens"],
            128_000
        );
        assert_eq!(
            body["model_capabilities"]["test/gpt-5.5"]["capabilities"]["limits"]["context_window"],
            400_000
        );
        assert_eq!(
            body["model_capabilities"]["test/gpt-5.5"]["capabilities"]["endpoints"]["openai_responses"],
            "supported"
        );
        assert_eq!(
            body["model_capabilities"]["test/gpt-5.5"]["capabilities"]["quality"]["prompt_cache"]["scope"],
            "basic"
        );
        assert_eq!(body["model_cache"][0]["provider"], "test");
        assert_eq!(body["model_cache"][0]["cached"], true);
        assert_eq!(body["model_cache"][0]["model_count"], 1);
        assert_eq!(body["model_cache"][0]["fresh"], true);
        assert!(body["model_cache"][0]["ttl_secs"].as_u64().unwrap() > 0);
        assert!(body["model_cache"][0]["age_secs"].as_u64().is_some());
        assert!(body["model_cache"][0]["expires_in_secs"].as_u64().is_some());
        assert_eq!(body["provider_health"]["chatgpt"]["status"], "unhealthy");
        assert_eq!(
            body["provider_health"]["chatgpt"]["last_error"],
            "token refresh failed"
        );
    }

    #[tokio::test]
    async fn list_models_exposes_provider_scoped_responses_contract() {
        let settings = settings_with_provider(ProviderType::ChatGPT);
        let state = AppState::new(settings, None);
        state
            .provider_registry
            .write()
            .await
            .cache_models("test", vec![model_capability_fixture("gpt-5.5")]);

        let Json(body) = list_models(State(state)).await;
        let model = &body["data"][0];

        assert_eq!(model["id"], "gpt-5.5");
        assert_eq!(model["provider"], "test");
        assert_eq!(model["qualified_id"], "test/gpt-5.5");
        assert_eq!(model["capabilities"]["responses"]["streaming"], "required");
        assert_eq!(
            model["capabilities"]["responses"]["stateful"],
            "unsupported"
        );
        assert_eq!(
            model["capabilities"]["responses"]["unsupported_parameters"][0],
            "max_output_tokens"
        );
    }
}
#[test]
fn tool_result_byte_metrics_follow_the_latest_user_input() {
    let old = json!({"text": "historical result"});
    let latest = json!("short result");
    let old_bytes = old.to_string().len() as u64;
    let latest_bytes = latest.to_string().len() as u64;
    let native = responses_payload_stats(&json!({"input": [
        {"type": "function_call_output", "output": old},
        {"type": "message", "role": "user", "content": "next task"},
        {"type": "custom_tool_call_output", "output": latest},
    ]}));
    let request: MessagesRequest = serde_json::from_value(json!({"model": "test", "messages": [
            {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"old", "content":old}]},
            {"role":"user", "content":"next task"},
            {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"latest", "content":latest}]},
        ]})).unwrap();
    for stats in [native, request_payload_stats(&request)] {
        assert_eq!(stats.tool_results, 2);
        assert_eq!(stats.tool_result_bytes, old_bytes + latest_bytes);
        assert_eq!(stats.history_tool_result_bytes, old_bytes);
        assert_eq!(stats.largest_tool_result_bytes, old_bytes);
    }
}

#[test]
fn native_stream_failure_keeps_structured_code_without_a_body_preview() {
    for data in [
        json!({"type":"error", "status":503, "error":{"headers":{"Retry-After":3,"X-Request-Id":"req-test"},"code":"policy_capacity_unavailable", "message":"retry"}, "extra":"x".repeat(3_000)}),
        json!({"type":"response.failed", "response":{"error":{"headers":{"Retry-After":3,"X-Request-Id":"req-test"},"code":"policy_capacity_unavailable", "message":"retry"}}, "extra":"x".repeat(3_000)}),
    ] {
        let event = ProviderEvent::Responses(SseEvent {
            event: data["type"].as_str().unwrap().into(),
            data,
        });
        let metadata = native_response_failure_metadata(&event).unwrap();
        assert!(metadata.body_preview.is_none());
        assert_eq!(
            upstream_error_code(Some(&metadata)).as_deref(),
            Some("policy_capacity_unavailable")
        );
        assert_eq!(metadata.retry_after, Some(3));
        assert_eq!(metadata.request_id.as_deref(), Some("req-test"));
    }
}

#[test]
fn native_responses_downstream_raw_payload_logging_respects_flag() {
    use tests::BufferWriter;

    struct StaticNativeProvider;

    #[async_trait::async_trait]
    impl aisub2api_providers::Provider for StaticNativeProvider {
        fn id(&self) -> &str {
            "chatgpt"
        }

        async fn endpoints(&self, _: &str) -> aisub2api_engine::Endpoints {
            aisub2api_engine::Endpoints::responses()
        }
        async fn send(
            &self,
            _plan: ExecutionPlan,
            _observer: Option<ProviderRequestObserver>,
        ) -> Result<aisub2api_engine::provider::UpstreamResponse, ProviderError> {
            let completed = SseEvent {
                event: "response.completed".to_string(),
                data: json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed"}}),
            };
            let stream = futures::stream::iter(vec![Ok(ProviderEvent::Responses(completed))]);
            Ok(aisub2api_engine::provider::UpstreamResponse {
                headers: HeaderMap::new(),
                stream: Box::pin(stream),
            })
        }

        async fn list_models(
            &self,
        ) -> Result<Vec<aisub2api_core::ModelInfo>, aisub2api_providers::ProviderError> {
            Ok(Vec::new())
        }
    }

    let run_case = |raw_api_payloads: bool| -> String {
        let buffer = BufferWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_target(true)
            .with_writer(buffer.clone())
            .finish();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        tracing::subscriber::with_default(subscriber, || {
            rt.block_on(async {
                let mut providers = std::collections::HashMap::new();
                providers.insert(
                    "chatgpt".to_string(),
                    aisub2api_config::settings::ProviderConfig {
                        api_key: String::new(),
                        base_url: String::new(),
                        proxy: String::new(),
                        provider_type: Some(aisub2api_config::settings::ProviderType::ChatGPT),
                        chatgpt: None,
                        runtime: Default::default(),
                        reasoning_markers: Default::default(),
                    },
                );
                let mut settings = aisub2api_config::Settings {
                    providers,
                    model: aisub2api_config::settings::ModelConfig {
                        default: aisub2api_config::settings::ModelAliasConfig::new(
                            "chatgpt/gpt-6.2-astra",
                        ),
                        reasoning: None,
                        opus: None,
                        sonnet: None,
                        haiku: None,
                    },
                    server: aisub2api_config::settings::ServerConfig {
                        host: "127.0.0.1".to_string(),
                        port: 0,
                        auth_token: "secret-token-xyz".to_string(),
                        ..aisub2api_config::settings::ServerConfig::default()
                    },
                    admin: aisub2api_config::settings::AdminConfig { auth_token: None },
                    limits: aisub2api_config::settings::LimitsConfig::default(),
                    http: aisub2api_config::settings::HttpConfig::default(),
                    log: aisub2api_config::settings::LogConfig {
                        raw_api_payloads,
                        ..aisub2api_config::settings::LogConfig::default()
                    },
                    observability: aisub2api_config::settings::ObservabilityConfig::default(),
                };
                settings.observability.enabled = false;
                let state = AppState::new(settings, None);
                state
                    .provider_registry
                    .write()
                    .await
                    .insert_if_absent("chatgpt", Arc::new(StaticNativeProvider));

                let mut headers = HeaderMap::new();
                headers.insert("authorization", "Bearer secret-token-xyz".parse().unwrap());
                let body = json!({
                    "model": "chatgpt/gpt-6.2-astra",
                    "stream": true,
                    "store": false,
                    "input": [{"role": "user", "content": "route-probe-marker"}],
                    "tools": [{
                        "type": "function",
                        "name": "bash",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "command": {"type": "string"},
                                "description": {"type": "string"},
                                "justification": {"type": "string"}
                            },
                            "required": ["description", "command"]
                        }
                    }]
                });

                let generation = state.generation.load(std::sync::atomic::Ordering::Acquire);
                let response = execute(
                    state,
                    headers,
                    generation,
                    Inbound::Responses(body),
                    DownstreamProtocol::responses("chatgpt/gpt-6.2-astra", Default::default()),
                )
                .await;
                assert_eq!(response.status(), StatusCode::OK);
                let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
            });
        });

        let bytes = buffer.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    };

    let enabled = run_case(true);
    assert!(enabled.contains("aisub2api::raw_payload"));
    assert!(enabled.contains("direction=\"downstream_request\""));
    assert!(enabled.contains("route-probe-marker"));
    assert!(enabled.contains("\"required\":[\"description\",\"command\"]"));
    assert!(!enabled.contains("secret-token-xyz"));

    let disabled = run_case(false);
    assert!(!disabled.contains("aisub2api::raw_payload"));
    assert!(!disabled.contains("route-probe-marker"));
}
