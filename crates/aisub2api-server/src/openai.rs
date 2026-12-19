//! OpenAI envelopes are inspected here. Translation is decided only after binding.
use crate::{
    app::AppState,
    downstream::{DownstreamProtocol, InferenceApi, openai_error_response},
    routes::{execute, read_inference_json},
};
use aisub2api_protocol::{Inbound, chat};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Map, Value};

fn invalid(e: chat::RequestError) -> Response {
    openai_error_response(
        StatusCode::BAD_REQUEST,
        &e.message,
        "invalid_request_error",
        None,
        e.param.as_deref(),
    )
}

pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let (body, generation): (Value, u64) =
        match read_inference_json(&state, request, InferenceApi::OpenAi).await {
            Ok(v) => v,
            Err(r) => return *r,
        };
    let (model, usage) = match chat::inspect(&body) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    let protocol = DownstreamProtocol::chat_completions(model, usage);
    execute(state, headers, generation, Inbound::Chat(body), protocol).await
}
pub async fn responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let (body, generation) = match read_inference_json(&state, request, InferenceApi::OpenAi).await
    {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let (body, model) = match chat::validate_native_responses_request(body) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    execute(
        state,
        headers,
        generation,
        Inbound::Responses(body),
        DownstreamProtocol::responses(model, Map::new()),
    )
    .await
}
pub async fn responses_websocket_upgrade_required() -> Response {
    openai_error_response(
        StatusCode::UPGRADE_REQUIRED,
        "Responses WebSocket transport is not supported; retry with HTTPS streaming",
        "invalid_request_error",
        Some("responses_websocket_not_supported"),
        None,
    )
}
