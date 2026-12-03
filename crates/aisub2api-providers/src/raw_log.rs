use aisub2api_config::Settings;
use serde_json::Value;
use tracing::info;

/// Opt-in raw request payload and raw SSE event logging controls backed by
/// `[log] raw_api_payloads` and `[log] raw_sse_events`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawLogOptions {
    pub raw_api_payloads: bool,
    pub raw_sse_events: bool,
}

impl RawLogOptions {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            raw_api_payloads: settings.log.raw_api_payloads,
            raw_sse_events: settings.log.raw_sse_events,
        }
    }
}

/// Log a raw JSON request payload when `raw_api_payloads` is enabled.
///
/// Only the JSON body is serialized; callers must never pass auth headers or
/// bearer tokens here.
pub fn log_raw_api_payload(
    direction: &str,
    provider: &str,
    endpoint: &str,
    request_id: Option<&str>,
    payload: &Value,
) {
    if !tracing::enabled!(target: "aisub2api::raw_payload", tracing::Level::INFO) {
        return;
    }
    let serialized = match serde_json::to_string(payload) {
        Ok(serialized) => serialized,
        Err(error) => {
            info!(
                target: "aisub2api::raw_payload",
                direction,
                provider,
                endpoint,
                request_id = request_id.unwrap_or(""),
                error = %error,
                "Failed to serialize raw API payload"
            );
            return;
        }
    };
    log_raw_api_payload_str(direction, provider, endpoint, request_id, &serialized);
}

/// Log an already-serialized compact JSON request payload when
/// `raw_api_payloads` is enabled.
pub fn log_raw_api_payload_str(
    direction: &str,
    provider: &str,
    endpoint: &str,
    request_id: Option<&str>,
    payload: &str,
) {
    info!(
        target: "aisub2api::raw_payload",
        direction,
        provider,
        endpoint,
        request_id = request_id.unwrap_or(""),
        payload_bytes = payload.len(),
        payload = %payload,
        "Raw API payload"
    );
}

/// Log a raw upstream SSE/WebSocket JSON event when `raw_sse_events` is enabled.
pub fn log_raw_sse_event(
    provider: &str,
    endpoint: &str,
    request_id: Option<&str>,
    payload: &Value,
) {
    if !tracing::enabled!(target: "aisub2api::raw_sse", tracing::Level::INFO) {
        return;
    }
    let event_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
    let serialized = match serde_json::to_string(payload) {
        Ok(serialized) => serialized,
        Err(error) => {
            info!(
                target: "aisub2api::raw_sse",
                provider,
                endpoint,
                request_id = request_id.unwrap_or(""),
                event_type,
                error = %error,
                "Failed to serialize raw SSE event"
            );
            return;
        }
    };
    info!(
        target: "aisub2api::raw_sse",
        provider,
        endpoint,
        request_id = request_id.unwrap_or(""),
        event_type,
        payload = %serialized,
        "Raw SSE event"
    );
}

/// Log a raw upstream named SSE event (e.g. Anthropic `event:` + JSON `data:`)
/// when `raw_sse_events` is enabled.
pub fn log_raw_sse_named_event(
    provider: &str,
    endpoint: &str,
    request_id: Option<&str>,
    event_type: &str,
    payload: &Value,
) {
    if !tracing::enabled!(target: "aisub2api::raw_sse", tracing::Level::INFO) {
        return;
    }
    let serialized = match serde_json::to_string(payload) {
        Ok(serialized) => serialized,
        Err(error) => {
            info!(
                target: "aisub2api::raw_sse",
                provider,
                endpoint,
                request_id = request_id.unwrap_or(""),
                event_type,
                error = %error,
                "Failed to serialize raw SSE event"
            );
            return;
        }
    };
    info!(
        target: "aisub2api::raw_sse",
        provider,
        endpoint,
        request_id = request_id.unwrap_or(""),
        event_type,
        payload = %serialized,
        "Raw SSE event"
    );
}

/// Log a raw upstream SSE text chunk (e.g. OpenAI Chat Completions `data:`
/// frame) when `raw_sse_events` is enabled.
pub fn log_raw_sse_frame(provider: &str, endpoint: &str, request_id: Option<&str>, frame: &str) {
    if !tracing::enabled!(target: "aisub2api::raw_sse", tracing::Level::INFO) {
        return;
    }
    let single_line = frame.replace('\r', "\\r").replace('\n', "\\n");
    info!(
        target: "aisub2api::raw_sse",
        provider,
        endpoint,
        request_id = request_id.unwrap_or(""),
        payload = %single_line,
        "Raw SSE event"
    );
}
