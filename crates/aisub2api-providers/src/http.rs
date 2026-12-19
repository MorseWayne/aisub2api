//! Shared HTTP client helpers: extra CA cert loading and error-chain
//! formatting.
//!
//! This crate is built with reqwest's `rustls-tls` feature, which means TLS
//! validation uses webpki-roots' embedded Mozilla CA bundle and **never**
//! consults the system trust store. That works fine on the open Internet but
//! breaks in corporate environments that perform TLS interception (Fortinet,
//! Zscaler, Bluecoat, ...): `curl` succeeds because the corporate root is in
//! `/etc/ssl/certs`, but our binary fails with the unhelpful `error sending
//! request for url (...)`.
//!
//! The fix is to let the user point us at one or more PEM files via the
//! `http.extra_ca_certs` setting; we install each cert as an additional root
//! on every reqwest client we build.

use std::future::Future;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::provider::{ProviderError, UpstreamErrorHeader, UpstreamErrorMetadata};
use aisub2api_config::settings::ProviderRuntimeConfig;
use chrono::DateTime;
use futures::StreamExt;
use reqwest::{
    RequestBuilder, StatusCode,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::timeout;
use tracing::warn;

const MAX_UPSTREAM_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_UPSTREAM_ERROR_PREVIEW_BYTES: usize = 2048;
const MAX_SAFE_UPSTREAM_HEADER_VALUE_BYTES: usize = 512;
const UPSTREAM_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const UPSTREAM_ERROR_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const UPSTREAM_SUCCESS_BODY_TIMEOUT: Duration = Duration::from_secs(120);
const NON_RETRYABLE_RATE_LIMIT_VALUES: &[&str] = &[
    "insufficient_quota",
    "billing",
    "hard_limit",
    "payment_required",
    "quota_exceeded",
    "credit_balance_exhausted",
    "usage_not_included",
];
const SPEND_LIMIT_CODES: &[&str] = &[
    "api_key_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_spend_limit_exceeded",
];
const UPSTREAM_ERROR_CODE_HEADERS: &[&str] = &["x-openai-error-code", "openai-error-code"];
const RATE_LIMIT_REASON_HEADERS: &[&str] = &[
    "x-openai-error-code",
    "openai-error-code",
    "x-ratelimit-reason",
    "x-rate-limit-reason",
];
const NON_RETRYABLE_RATE_LIMIT_BODY_POINTERS: &[&str] = &[
    "/error/code",
    "/error/type",
    "/error/reason",
    "/detail/code",
    "/response/error/code",
    "/code",
    "/type",
    "/reason",
];

#[derive(Debug, Clone, Copy)]
pub struct ResponsePayloadLimits {
    pub max_response_body_bytes: u64,
    pub max_sse_frame_bytes: u64,
}

impl ResponsePayloadLimits {
    pub fn from_settings(settings: &aisub2api_config::Settings) -> Self {
        Self {
            max_response_body_bytes: settings.http.max_response_body_bytes,
            max_sse_frame_bytes: settings.http.max_sse_frame_bytes,
        }
    }
}

#[cfg(test)]
use aisub2api_engine::retry::connection_retry_delay;
pub use aisub2api_engine::retry::{UpstreamRequestPolicy, UpstreamRetryBudget};
#[derive(Debug)]
struct SendAttemptError {
    error: ProviderError,
    connection_failed: bool,
}

pub fn apply_runtime_request_config(
    mut request: RequestBuilder,
    config: &ProviderRuntimeConfig,
) -> Result<RequestBuilder, ProviderError> {
    for (name, value) in &config.request.extra_headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            ProviderError::InvalidRequest(format!(
                "invalid provider runtime header {name}: {error}"
            ))
        })?;
        let header_value = HeaderValue::from_str(value).map_err(|error| {
            ProviderError::InvalidRequest(format!(
                "invalid provider runtime header {name}: {error}"
            ))
        })?;
        request = request.header(header_name, header_value);
    }

    if !config.request.query_params.is_empty() {
        request = request.query(&config.request.query_params);
    }

    Ok(request)
}

/// Walk the `source` chain of an error and produce a `: `-separated string so
/// callers see the real root cause (TLS handshake error, DNS failure, …)
/// instead of just the topmost `reqwest::Error` message. Avoids duplicating
/// the same message twice when the parent error already embeds the source.
pub fn fmt_err_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut out = err.to_string();
    let mut current = err.source();
    while let Some(src) = current {
        let msg = src.to_string();
        if !out.contains(&msg) {
            out.push_str(": ");
            out.push_str(&msg);
        }
        current = src.source();
    }
    out
}

/// Convenience wrapper around [`fmt_err_chain`] for `reqwest::Error`, which is
/// what most call sites already have on hand.
pub fn fmt_reqwest_err(err: &reqwest::Error) -> String {
    fmt_err_chain(err)
}

pub async fn next_upstream_stream_item<F, T>(next: F) -> Result<Option<T>, ProviderError>
where
    F: Future<Output = Option<T>>,
{
    next_upstream_stream_item_with_timeout(next, UPSTREAM_STREAM_IDLE_TIMEOUT).await
}

async fn next_upstream_stream_item_with_timeout<F, T>(
    next: F,
    idle_timeout: Duration,
) -> Result<Option<T>, ProviderError>
where
    F: Future<Output = Option<T>>,
{
    timeout(idle_timeout, next)
        .await
        .map_err(|_| ProviderError::Timeout)
}

/// One call to send must correspond to exactly one authorized submission.
/// Redirect chains and transparent HTTP/2 retries bypass the attempt ledger.
pub fn upstream_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
}

pub async fn send_upstream_request(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, ProviderError> {
    send_upstream_request_with_policy(request, UpstreamRequestPolicy::default()).await
}

pub(crate) async fn send_generation(
    request: reqwest::RequestBuilder,
    mut budget: UpstreamRetryBudget,
) -> Result<reqwest::Response, ProviderError> {
    send_upstream_request_with_budget(request, &mut budget, None, || {}).await
}

pub async fn send_upstream_request_with_policy(
    request: reqwest::RequestBuilder,
    policy: UpstreamRequestPolicy,
) -> Result<reqwest::Response, ProviderError> {
    send_upstream_request_with_budget(request, &mut UpstreamRetryBudget::new(policy), None, || {})
        .await
}

pub(crate) async fn send_upstream_request_with_budget(
    request: reqwest::RequestBuilder,
    budget: &mut UpstreamRetryBudget,
    request_id: Option<u64>,
    on_buffered_attempt: impl Fn(),
) -> Result<reqwest::Response, ProviderError> {
    use aisub2api_engine::retry::Attempt;
    let policy = budget.policy();
    let shared = budget.clone();
    let mut request = Some(request);
    budget
        .drive(
            |attempt_id| {
                tracing::debug!(?request_id, attempt_id, "starting upstream HTTP attempt");
                let next = request
                    .as_ref()
                    .and_then(reqwest::RequestBuilder::try_clone);
                let replayable = next.is_some();
                let req = next.unwrap_or_else(|| request.take().expect("single use request"));
                if replayable {
                    on_buffered_attempt();
                }
                let shared = shared.clone();
                async move {
                    let detailed = send_once_detailed(req, policy.attempt_timeout).await;
                    if !replayable
                        || detailed
                            .as_ref()
                            .is_ok_and(|r| replay_forbidden(r.headers()))
                    {
                        shared.deny_replay();
                    }
                    if detailed.as_ref().is_ok_and(|r| r.status().is_redirection()) {
                        return (
                            Err(ProviderError::Network(
                                "upstream redirect rejected, configure the final endpoint".into(),
                            )),
                            Attempt::Ambiguous,
                        );
                    }
                    let decision = match &detailed {
                        Err(e) if e.connection_failed => Attempt::NotConnected,
                        Err(_) => Attempt::Ambiguous,
                        Ok(reply) if should_retry_response(reply, policy) => {
                            Attempt::Rejected(retry_after_delay(reply))
                        }
                        Ok(_) => Attempt::Accepted,
                    };
                    (detailed.map_err(|e| e.error), decision)
                }
            },
            |mut result, elapsed, attempt, max| async move {
                if let Ok(response) = &mut result
                    && response.status() == StatusCode::TOO_MANY_REQUESTS
                {
                    let body = timeout(
                        UPSTREAM_ERROR_BODY_IDLE_TIMEOUT,
                        read_limited_response_text(response, MAX_UPSTREAM_ERROR_BODY_BYTES),
                    )
                    .await
                    .map_err(|_| ProviderError::Timeout)?;
                    if is_non_retryable_rate_limit_error_body(&body) {
                        return Err(map_upstream_error_body(429, response.headers(), body));
                    }
                }
                warn_retrying_upstream_request(request_id, elapsed, attempt, max, &result);
                Ok(())
            },
        )
        .await
}

async fn send_once_detailed(
    request: reqwest::RequestBuilder,
    attempt_timeout: Option<Duration>,
) -> Result<reqwest::Response, SendAttemptError> {
    let send = async {
        request.send().await.map_err(|e| {
            let connection_failed = e.is_connect();
            if e.is_timeout() {
                SendAttemptError {
                    error: ProviderError::Timeout,
                    connection_failed: false,
                }
            } else {
                SendAttemptError {
                    error: ProviderError::Network(fmt_reqwest_err(&e)),
                    connection_failed,
                }
            }
        })
    };
    if let Some(attempt_timeout) = attempt_timeout {
        timeout(attempt_timeout, send)
            .await
            .map_err(|_| SendAttemptError {
                error: ProviderError::Timeout,
                connection_failed: false,
            })?
    } else {
        send.await
    }
}

#[cfg(test)]
async fn with_request_timeout<F, T>(
    request: F,
    attempt_timeout: Option<Duration>,
) -> Result<T, ProviderError>
where
    F: Future<Output = Result<T, ProviderError>>,
{
    if let Some(attempt_timeout) = attempt_timeout {
        timeout(attempt_timeout, request)
            .await
            .map_err(|_| ProviderError::Timeout)?
    } else {
        request.await
    }
}

pub async fn read_upstream_response_text(
    response: reqwest::Response,
    max_response_body_bytes: u64,
) -> Result<String, ProviderError> {
    read_upstream_response_text_with_timeout(
        response,
        max_response_body_bytes,
        UPSTREAM_SUCCESS_BODY_TIMEOUT,
    )
    .await
}

async fn read_upstream_response_text_with_timeout(
    response: reqwest::Response,
    max_response_body_bytes: u64,
    read_timeout: Duration,
) -> Result<String, ProviderError> {
    if response
        .content_length()
        .is_some_and(|length| length > max_response_body_bytes)
    {
        return Err(response_too_large_error(max_response_body_bytes));
    }

    let read = async move {
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                if error.is_timeout() {
                    ProviderError::Timeout
                } else {
                    ProviderError::Network(fmt_reqwest_err(&error))
                }
            })?;
            let body_len = u64::try_from(body.len()).unwrap_or(u64::MAX);
            let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            if body_len
                .checked_add(chunk_len)
                .is_none_or(|length| length > max_response_body_bytes)
            {
                return Err(response_too_large_error(max_response_body_bytes));
            }
            body.extend_from_slice(&chunk);
        }
        String::from_utf8(body).map_err(|error| {
            ProviderError::Network(format!("upstream response is not UTF-8: {error}"))
        })
    };

    timeout(read_timeout, read)
        .await
        .map_err(|_| ProviderError::Timeout)?
}

fn response_too_large_error(limit: u64) -> ProviderError {
    ProviderError::ResponseTooLarge(format!(
        "response body exceeds configured limit of {limit} bytes"
    ))
}

pub async fn read_upstream_response_json<T>(
    response: reqwest::Response,
    max_response_body_bytes: u64,
    parse_error_context: &str,
) -> Result<T, ProviderError>
where
    T: DeserializeOwned,
{
    let body = read_upstream_response_text(response, max_response_body_bytes).await?;
    serde_json::from_str(&body)
        .map_err(|e| ProviderError::Network(format!("{parse_error_context}: {e}")))
}

fn warn_retrying_upstream_request(
    request_id: Option<u64>,
    attempt_elapsed_ms: u64,
    attempt: usize,
    max_attempts: usize,
    response: &Result<reqwest::Response, ProviderError>,
) {
    match response {
        Ok(response) => warn!(
            request_id,
            attempt_elapsed_ms,
            attempt,
            max_attempts,
            status = response.status().as_u16(),
            "Retrying upstream request after retryable HTTP status"
        ),
        Err(error) => warn!(
            request_id, attempt_elapsed_ms,
            attempt,
            max_attempts,
            error = %error,
            "Retrying upstream request after transient error"
        ),
    }
}

#[cfg(test)]
fn should_retry_result(
    response: &Result<reqwest::Response, ProviderError>,
    policy: UpstreamRequestPolicy,
) -> bool {
    match response {
        Ok(response) => should_retry_response(response, policy),
        Err(_) => false,
    }
}

pub(crate) fn replay_forbidden(headers: &HeaderMap) -> bool {
    headers.get_all("x-should-retry").iter().any(|h| {
        h.to_str()
            .is_ok_and(|v| v.trim().eq_ignore_ascii_case("false"))
    })
}

fn should_retry_response(response: &reqwest::Response, policy: UpstreamRequestPolicy) -> bool {
    if replay_forbidden(response.headers()) {
        return false;
    }
    if response.status() == StatusCode::TOO_MANY_REQUESTS
        && is_non_retryable_rate_limit_headers(response.headers())
    {
        return false;
    }
    let explicit = response
        .headers()
        .get_all("x-should-retry")
        .iter()
        .any(|v| {
            v.to_str()
                .is_ok_and(|s| s.trim().eq_ignore_ascii_case("true"))
        });
    policy.retry_http(response.status(), explicit)
}

pub(crate) fn is_non_retryable_rate_limit_headers(headers: &HeaderMap) -> bool {
    RATE_LIMIT_REASON_HEADERS
        .iter()
        .filter_map(|name| header_value(headers, name))
        .any(|value| value_contains_non_retryable_rate_limit(&value))
}

pub(crate) fn is_non_retryable_rate_limit_error_body(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .is_some_and(|value| {
            is_gateway_spend_limit(&value)
                || NON_RETRYABLE_RATE_LIMIT_BODY_POINTERS
                    .iter()
                    .filter_map(|pointer| value.pointer(pointer).and_then(Value::as_str))
                    .any(value_contains_non_retryable_rate_limit)
        })
}

fn is_gateway_spend_limit(value: &Value) -> bool {
    value["error"]["type"] == "usage_limit_reached"
        && value["error"]["code"] == "spend_limit_reached"
}

pub(crate) fn upstream_error_code(body: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    error_code_from_json(&value)
}

fn error_code_from_json(value: &Value) -> Option<String> {
    [
        "/error/code",
        "/detail/code",
        "/response/error/code",
        "/code",
    ]
    .into_iter()
    .filter_map(|path| value.pointer(path).and_then(Value::as_str))
    .find(|code| valid_upstream_error_code(code))
    .map(str::to_string)
}

pub fn is_spend_limit_code(code: &str) -> bool {
    SPEND_LIMIT_CODES.contains(&code)
}

fn valid_upstream_error_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= MAX_SAFE_UPSTREAM_HEADER_VALUE_BYTES
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

pub(crate) fn is_audio_validation_error_code(code: &str) -> bool {
    matches!(
        code,
        "audio_too_large"
            | "audio_too_short"
            | "invalid_audio"
            | "invalid_audio_data"
            | "invalid_audio_format"
            | "missing_audio_sample_rate"
    )
}

fn value_contains_non_retryable_rate_limit(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    NON_RETRYABLE_RATE_LIMIT_VALUES
        .iter()
        .chain(SPEND_LIMIT_CODES)
        .any(|needle| value.contains(needle))
}

fn is_retryable_overload_status(status: u16) -> bool {
    StatusCode::from_u16(status).is_ok_and(|status| {
        status == StatusCode::REQUEST_TIMEOUT
            || status == StatusCode::CONFLICT
            || status.is_server_error()
    })
}

fn retry_after_delay_secs(value: &str) -> Option<Duration> {
    retry_after_delay_from_now(value, SystemTime::now())
}

fn retry_after_delay_from_now(value: &str, now: SystemTime) -> Option<Duration> {
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }

    let retry_at: SystemTime = DateTime::parse_from_rfc2822(value).ok()?.to_utc().into();
    let delay = retry_at.duration_since(now).unwrap_or(Duration::ZERO);
    Some(delay)
}

fn retry_after_delay(response: &reqwest::Response) -> Option<Duration> {
    retry_after_delay_from_headers(response.headers())
}

fn retry_after_delay_from_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(retry_after_ms_delay)
        .or_else(|| {
            headers
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(retry_after_delay_secs)
        })
}

fn retry_after_ms_delay(value: &str) -> Option<Duration> {
    let ms = value.parse::<u64>().ok()?;
    Some(Duration::from_millis(ms))
}

fn retry_after_seconds_from_headers(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    retry_after_delay_from_headers(headers).map(retry_after_duration_to_seconds)
}

fn retry_after_duration_to_seconds(delay: Duration) -> u64 {
    if delay.is_zero() {
        return 0;
    }
    delay.as_secs() + u64::from(delay.subsec_nanos() > 0)
}

pub async fn map_upstream_response(mut response: reqwest::Response) -> ProviderError {
    let status = response.status().as_u16();
    let body = read_limited_response_text(&mut response, MAX_UPSTREAM_ERROR_BODY_BYTES).await;
    map_upstream_error_body(status, response.headers(), body)
}

fn map_upstream_error_body(status: u16, headers: &HeaderMap, body: String) -> ProviderError {
    let message = extract_upstream_error_message(&body);
    let metadata = upstream_error_metadata_from_parts(status, headers, &body, message.clone());
    let error_code = metadata.code.as_deref();
    let retry_after = metadata.retry_after;

    let error = match status {
        400 if error_code.is_some_and(is_audio_validation_error_code) => {
            ProviderError::InvalidRequest(message)
        }
        400 | 403 | 404 if error_code == Some("model_not_found") => {
            ProviderError::ModelNotFound(message)
        }
        503 if error_code == Some("policy_capacity_unavailable") => {
            ProviderError::PolicyCapacityUnavailable {
                message,
                retry_after,
            }
        }
        400 => ProviderError::InvalidRequest(message),
        401 => ProviderError::Authentication(message),
        404 => ProviderError::ModelNotFound(message),
        413 => ProviderError::RequestTooLarge(message),
        429 if error_code == Some("flex_unavailable") => ProviderError::FlexUnavailable(message),
        503 if error_code == Some("slow_down") => ProviderError::RateLimited { retry_after },
        429 if is_non_retryable_rate_limit_headers(headers)
            || is_non_retryable_rate_limit_error_body(&body) =>
        {
            ProviderError::InvalidRequest(message)
        }
        429 => ProviderError::RateLimited { retry_after },
        status if is_retryable_overload_status(status) => ProviderError::Overloaded {
            message,
            retry_after,
        },
        _ => ProviderError::UpstreamError { status, body },
    };
    error.with_upstream_metadata(metadata)
}

pub(crate) fn json_headers_to_header_map(headers: serde_json::Map<String, Value>) -> HeaderMap {
    let mut mapped = HeaderMap::new();
    for (name, value) in headers {
        let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Some(header_value) = json_header_value(value) else {
            continue;
        };
        mapped.insert(header_name, header_value);
    }
    mapped
}

fn json_header_value(value: Value) -> Option<HeaderValue> {
    let value = match value {
        Value::String(value) => value,
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        _ => return None,
    };
    HeaderValue::from_str(&value).ok()
}

pub fn upstream_error_metadata_from_parts(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: &str,
    message: String,
) -> UpstreamErrorMetadata {
    let parsed = serde_json::from_str::<Value>(body).unwrap_or_default();
    let message = if status == 429 && is_gateway_spend_limit(&parsed) {
        parsed["error"]["message"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or("Spend limit reached. Contact your administrator to request more access.")
            .to_owned()
    } else {
        message
    };
    UpstreamErrorMetadata {
        status,
        error_type: parsed["error"]["type"]
            .as_str()
            .filter(|kind| valid_upstream_error_code(kind))
            .map(str::to_owned),
        code: error_code_from_json(&parsed).or_else(|| {
            header_value_from_any(headers, UPSTREAM_ERROR_CODE_HEADERS)
                .filter(|code| valid_upstream_error_code(code))
        }),
        retry_after: retry_after_seconds_from_headers(headers),
        request_id: upstream_request_id_from_headers(headers),
        message: Some(message),
        body_preview: upstream_error_body_preview(body),
        headers: safe_upstream_error_headers(headers),
    }
}

pub(crate) fn upstream_request_id_from_headers(headers: &HeaderMap) -> Option<String> {
    header_value_from_any(
        headers,
        &[
            "x-request-id",
            "x-oai-request-id",
            "x-openai-request-id",
            "x-ms-request-id",
            "request-id",
            "openai-request-id",
            "cf-ray",
        ],
    )
}

fn safe_upstream_error_headers(headers: &reqwest::header::HeaderMap) -> Vec<UpstreamErrorHeader> {
    // The active Codex limit can name a separate quota window, e.g. codex_team.
    let active_limit = header_value(headers, "x-codex-active-limit")
        .map(|name| name.to_ascii_lowercase().replace('_', "-"))
        .filter(|name| name.starts_with("codex-"));
    let limit_headers = headers.keys().map(HeaderName::as_str).filter(|name| {
        let Some(rest) = name.strip_prefix("x-") else {
            return false;
        };
        std::iter::once("codex")
            .chain(active_limit.as_deref())
            .any(|limit| {
                matches!(
                    rest.strip_prefix(limit),
                    Some(
                        "-limit-name"
                            | "-primary-used-percent"
                            | "-primary-window-minutes"
                            | "-primary-reset-at"
                            | "-secondary-used-percent"
                            | "-secondary-window-minutes"
                            | "-secondary-reset-at"
                    )
                )
            })
    });
    [
        "request-id",
        "x-request-id",
        "x-oai-request-id",
        "x-openai-request-id",
        "openai-request-id",
        "x-ms-request-id",
        "cf-ray",
        "retry-after-ms",
        "retry-after",
        "x-should-retry",
        "x-openai-error-code",
        "openai-error-code",
        "x-ratelimit-reason",
        "x-rate-limit-reason",
        "x-ratelimit-limit-requests",
        "x-ratelimit-remaining-requests",
        "x-ratelimit-reset-requests",
        "x-ratelimit-limit-tokens",
        "x-ratelimit-remaining-tokens",
        "x-ratelimit-reset-tokens",
        "x-codex-active-limit",
        "x-codex-rate-limit-reached-type",
        "x-codex-credits-has-credits",
        "x-codex-credits-unlimited",
        "x-codex-credits-balance",
    ]
    .into_iter()
    .chain(limit_headers)
    .filter_map(|name| {
        header_value(headers, name).map(|value| UpstreamErrorHeader {
            name: name.to_string(),
            value,
        })
    })
    .collect()
}

fn header_value_from_any(headers: &reqwest::header::HeaderMap, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| header_value(headers, name))
}

fn header_value(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(truncate_safe_header_value)
}

fn truncate_safe_header_value(value: &str) -> String {
    if value.len() <= MAX_SAFE_UPSTREAM_HEADER_VALUE_BYTES {
        return value.to_string();
    }

    let mut truncated = value
        .chars()
        .take(MAX_SAFE_UPSTREAM_HEADER_VALUE_BYTES)
        .collect::<String>();
    truncated.push_str("...");
    truncated
}

fn upstream_error_body_preview(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= MAX_UPSTREAM_ERROR_PREVIEW_BYTES {
        return Some(trimmed.to_string());
    }

    let mut preview = trimmed
        .chars()
        .take(MAX_UPSTREAM_ERROR_PREVIEW_BYTES)
        .collect::<String>();
    preview.push_str("...");
    Some(preview)
}

async fn read_limited_response_text(response: &mut reqwest::Response, limit: usize) -> String {
    read_limited_response_text_with_timeout(response, limit, UPSTREAM_ERROR_BODY_IDLE_TIMEOUT).await
}

async fn read_limited_response_text_with_timeout(
    response: &mut reqwest::Response,
    limit: usize,
    idle_timeout: Duration,
) -> String {
    let mut body = Vec::new();
    let mut truncated = false;
    let mut timed_out = false;

    loop {
        let next_chunk = match timeout(idle_timeout, response.chunk()).await {
            Ok(next_chunk) => next_chunk,
            Err(_) => {
                timed_out = true;
                break;
            }
        };
        let chunk = match next_chunk {
            Ok(Some(chunk)) => chunk,
            Ok(None) | Err(_) => break,
        };
        let remaining = limit.saturating_sub(body.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        let take = remaining.min(chunk.len());
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            truncated = true;
            break;
        }
    }

    let mut text = String::from_utf8_lossy(&body).into_owned();
    if truncated {
        text.push_str("\n[upstream error body truncated]");
    }
    if timed_out {
        text.push_str("\n[upstream error body read timed out]");
    }
    text
}

pub fn extract_upstream_error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.pointer("/detail/message"))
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

/// Read every certificate from a PEM file (single cert or bundle) and append
/// them as additional root CAs on the given builder. Returns the updated
/// builder, or a `ProviderError::Network` describing exactly which file
/// failed and why.
pub fn apply_extra_ca_certs(
    mut builder: reqwest::ClientBuilder,
    paths: &[String],
) -> Result<reqwest::ClientBuilder, ProviderError> {
    for path in paths {
        let pem = std::fs::read(Path::new(path)).map_err(|e| {
            ProviderError::Network(format!("failed to read extra CA cert {path}: {e}"))
        })?;
        let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
            ProviderError::Network(format!(
                "failed to parse extra CA cert {path}: {}",
                fmt_reqwest_err(&e)
            ))
        })?;
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aisub2api_config::settings::{ProviderRequestConfig, ProviderRetryConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn response_with_stalled_body(body_prefix: &str) -> reqwest::Response {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body_prefix = body_prefix.to_string();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            let headers = format!(
                "HTTP/1.1 500 Internal Server Error\r\ncontent-length: {}\r\nconnection: keep-alive\r\n\r\n",
                body_prefix.len() + 64
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(body_prefix.as_bytes()).await.unwrap();
            let _socket = socket;
            std::future::pending::<()>().await;
        });

        reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
    }

    async fn response_with_status_headers_and_body(
        status_line: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> reqwest::Response {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let headers = headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect::<Vec<_>>();
        let body = body.to_string();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            let mut response = format!(
                "HTTP/1.1 {status_line}\r\ncontent-length: {}\r\nconnection: close\r\n",
                body.len()
            );
            for (name, value) in headers {
                response.push_str(&format!("{name}: {value}\r\n"));
            }
            response.push_str("\r\n");
            response.push_str(&body);
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
    }

    async fn response_with_chunked_body(chunks: &[&str]) -> reqwest::Response {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let chunks = chunks
            .iter()
            .map(|chunk| chunk.to_string())
            .collect::<Vec<_>>();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            for chunk in chunks {
                socket
                    .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await
                    .unwrap();
                socket.write_all(chunk.as_bytes()).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
        });

        reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
    }

    #[test]
    fn ambiguous_http_responses_require_explicit_replay_advice() {
        let policy = UpstreamRequestPolicy::default();
        for status in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::GATEWAY_TIMEOUT,
            StatusCode::BAD_GATEWAY,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::CONFLICT,
        ] {
            assert!(!policy.retry_http(status, false));
            assert!(policy.retry_http(status, true));
        }
        assert!(policy.retry_http(StatusCode::TOO_MANY_REQUESTS, false));
        assert!(policy.retry_http(StatusCode::SERVICE_UNAVAILABLE, false));
    }

    #[test]
    fn retryable_overload_statuses_match_transient_upstream_failures() {
        for status in [408, 409, 500, 502, 503, 504, 529] {
            assert!(is_retryable_overload_status(status));
        }

        for status in [400, 401, 404, 413, 429] {
            assert!(!is_retryable_overload_status(status));
        }
    }

    #[test]
    fn retryable_statuses_exclude_client_failures() {
        assert!(!UpstreamRequestPolicy::default().retry_http(StatusCode::BAD_REQUEST, true));
        assert!(!UpstreamRequestPolicy::default().retry_http(StatusCode::UNAUTHORIZED, true));
        assert!(!UpstreamRequestPolicy::default().retry_http(StatusCode::NOT_FOUND, true));
        assert!(!UpstreamRequestPolicy::default().retry_http(StatusCode::PAYLOAD_TOO_LARGE, true));
    }

    #[test]
    fn retry_after_delay_preserves_server_advice() {
        assert_eq!(retry_after_delay_secs("1"), Some(Duration::from_secs(1)));
        assert_eq!(retry_after_delay_secs("60"), Some(Duration::from_secs(60)));
        assert_eq!(retry_after_delay_secs("not-a-number"), None);
        assert_eq!(
            retry_after_ms_delay("1500"),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(retry_after_ms_delay("90000"), Some(Duration::from_secs(90)));
    }

    #[test]
    fn retry_after_delay_accepts_http_date() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        assert_eq!(
            retry_after_delay_from_now("Tue, 14 Nov 2023 22:13:23 GMT", now),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            retry_after_delay_from_now("Tue, 14 Nov 2023 22:13:10 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(
            retry_after_delay_from_now("Tue, 14 Nov 2023 22:14:30 GMT", now),
            Some(Duration::from_secs(70))
        );
    }

    #[test]
    fn timeout_and_unknown_network_errors_are_not_replayable() {
        let policy = UpstreamRequestPolicy::default();
        assert!(!should_retry_result(&Err(ProviderError::Timeout), policy));
        assert!(!should_retry_result(
            &Err(ProviderError::Network("connection closed".to_string())),
            policy
        ));
        assert!(!should_retry_result(
            &Err(ProviderError::InvalidRequest("bad request".to_string())),
            policy
        ));
    }

    #[tokio::test]
    async fn long_server_retry_delay_is_returned_without_an_early_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 1024];
            let mut request = Vec::new();
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let length = socket.read(&mut buffer).await.unwrap();
                assert_ne!(length, 0);
                request.extend_from_slice(&buffer[..length]);
            }
            socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 90\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await.unwrap();
            drop(socket);
            assert!(
                timeout(Duration::from_millis(200), listener.accept())
                    .await
                    .is_err()
            );
        });
        let request = reqwest::Client::new().get(format!("http://{address}/"));
        let response = timeout(Duration::from_secs(2), send_upstream_request(request))
            .await
            .expect("long retry advice must return promptly")
            .unwrap();
        let error = map_upstream_response(response).await;
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::RateLimited {
                retry_after: Some(90)
            }
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn retry_after_ms_header_takes_precedence() {
        let response = response_with_status_headers_and_body(
            "429 Too Many Requests",
            &[("retry-after", "4"), ("retry-after-ms", "1500")],
            r#"{"error":{"message":"slow down"}}"#,
        )
        .await;

        assert_eq!(
            retry_after_delay(&response),
            Some(Duration::from_millis(1500))
        );

        let error = map_upstream_response(response).await;
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::RateLimited {
                retry_after: Some(2)
            }
        ));
        assert_eq!(error.upstream_metadata().unwrap().retry_after, Some(2));
    }

    #[tokio::test]
    async fn quota_rate_limit_headers_are_not_retried() {
        let response = response_with_status_headers_and_body(
            "429 Too Many Requests",
            &[("x-openai-error-code", "insufficient_quota")],
            r#"{"error":{"message":"quota exhausted"}}"#,
        )
        .await;

        assert!(!should_retry_result(
            &Ok(response),
            UpstreamRequestPolicy::default()
        ));
    }

    #[tokio::test]
    async fn codex_capacity_429_preserves_request_id_and_retry_deadline() {
        let body = r#"{"error":{"type":"rate_limit_error","code":"turn_rate_limit_exceeded","message":"Codex is at capacity, please try again later"}}"#;
        let response = response_with_status_headers_and_body(
            "429 Too Many Requests",
            &[
                ("x-oai-request-id", "req-codex-capacity"),
                ("cf-ray", "edge-correlation"),
                ("Retry-After", "152"),
            ],
            body,
        )
        .await;
        let error = map_upstream_response(response).await;
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::RateLimited {
                retry_after: Some(152)
            }
        ));
        let metadata = error.upstream_metadata().unwrap();
        assert_eq!(metadata.status, 429);
        assert_eq!(metadata.request_id.as_deref(), Some("req-codex-capacity"));
        assert_eq!(metadata.retry_after, Some(152));
        assert_eq!(metadata.body_preview.as_deref(), Some(body));
        assert!(metadata.headers.iter().any(
            |header| header.name == "x-oai-request-id" && header.value == "req-codex-capacity"
        ));
    }

    #[tokio::test]
    async fn quota_rate_limit_bodies_map_to_invalid_request() {
        let bodies = [
            r#"{"error":{"code":"insufficient_quota","message":"quota exhausted"}}"#,
            r#"{"error":{"type":"billing_error","message":"billing issue"}}"#,
            r#"{"error":{"reason":"hard_limit_reached","message":"hard limit"}}"#,
            r#"{"code":"payment_required","message":"payment required"}"#,
            r#"{"type":"quota_exceeded","message":"quota exceeded"}"#,
            r#"{"reason":"insufficient_quota","message":"quota reason"}"#,
        ];

        for body in bodies {
            let response = response_with_status_headers_and_body(
                "429 Too Many Requests",
                &[
                    ("retry-after", "3"),
                    ("x-request-id", "req_quota"),
                    ("x-ratelimit-remaining-requests", "0"),
                ],
                body,
            )
            .await;

            let error = map_upstream_response(response).await;
            match error.without_upstream_metadata() {
                ProviderError::InvalidRequest(message) => {
                    assert!(!message.is_empty());
                }
                other => panic!("unexpected error: {other}"),
            }

            let metadata = error.upstream_metadata().unwrap();
            assert_eq!(metadata.status, 429);
            assert_eq!(metadata.retry_after, Some(3));
            assert_eq!(metadata.request_id.as_deref(), Some("req_quota"));
            assert_eq!(metadata.body_preview.as_deref(), Some(body));
            assert!(metadata.headers.iter().any(|header| {
                header.name == "x-ratelimit-remaining-requests" && header.value == "0"
            }));
        }
    }

    #[tokio::test]
    async fn flex_and_throttling_codes_override_generic_http_status_classification() {
        let response = response_with_status_headers_and_body(
            "429 Too Many Requests",
            &[],
            r#"{"error":{"code":"flex_unavailable","message":"no capacity"}}"#,
        )
        .await;
        let error = map_upstream_response(response).await;
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::FlexUnavailable(_)
        ));
        let response = response_with_status_headers_and_body(
            "503 Service Unavailable",
            &[("retry-after", "90")],
            r#"{"error":{"code":"slow_down","message":"try later"}}"#,
        )
        .await;
        let error = map_upstream_response(response).await;
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::RateLimited {
                retry_after: Some(90)
            }
        ));

        let response = response_with_status_headers_and_body(
            "503 Service Unavailable",
            &[("retry-after", "45")],
            r#"{"error":{"code":"policy_capacity_unavailable","message":"policy route unavailable"}}"#,
        )
        .await;
        let error = map_upstream_response(response).await;
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::PolicyCapacityUnavailable {
                retry_after: Some(45),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn model_not_found_code_overrides_400_and_403_statuses() {
        for status in ["400 Bad Request", "403 Forbidden", "404 Not Found"] {
            let response = response_with_status_headers_and_body(
                status,
                &[],
                r#"{"error":{"code":"model_not_found","message":"unknown model"}}"#,
            )
            .await;
            let error = map_upstream_response(response).await;
            assert!(matches!(
                error.without_upstream_metadata(),
                ProviderError::ModelNotFound(message) if message == "unknown model"
            ));
        }
    }

    #[tokio::test]
    async fn ordinary_rate_limits_remain_retryable() {
        let response = response_with_status_headers_and_body(
            "429 Too Many Requests",
            &[("retry-after-ms", "250")],
            r#"{"error":{"message":"slow down"}}"#,
        )
        .await;

        assert!(should_retry_result(
            &Ok(response),
            UpstreamRequestPolicy::default()
        ));
    }

    #[tokio::test]
    async fn spend_limit_bodies_stop_retries_before_the_next_request() {
        for (code, error_type, terminal) in SPEND_LIMIT_CODES
            .iter()
            .map(|&code| (code, "rate_limit_error", true))
            .chain([
                ("spend_limit_reached", "usage_limit_reached", true),
                ("spend_limit_reached", "rate_limit_error", false),
                ("rate_limit_exceeded", "usage_limit_reached", false),
            ])
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 1024];
                assert!(socket.read(&mut request).await.unwrap() > 0);
                let body = serde_json::json!({"error": {"code": code, "type": error_type, "message": " "}});
                let response = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nX-Request-Id: req-test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.to_string().len(),
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                if let Ok(Ok((mut retry, _))) =
                    timeout(Duration::from_millis(250), listener.accept()).await
                {
                    assert!(retry.read(&mut request).await.unwrap() > 0);
                    retry
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await
                        .unwrap();
                    true
                } else {
                    false
                }
            });
            let request = reqwest::Client::new().get(format!("http://{address}/"));
            let result = send_upstream_request(request).await;
            if terminal {
                let error = result.unwrap_err();
                assert!(matches!(
                    error.without_upstream_metadata(),
                    ProviderError::InvalidRequest(_)
                ));
                let metadata = error.upstream_metadata().unwrap();
                assert_eq!(
                    (metadata.status, metadata.code.as_deref()),
                    (429, Some(code))
                );
                assert_eq!(metadata.request_id.as_deref(), Some("req-test"));
                if code == "spend_limit_reached" {
                    assert!(
                        metadata
                            .message
                            .as_deref()
                            .unwrap()
                            .contains("administrator")
                    );
                }
                assert!(!server.await.unwrap());
            } else {
                assert_eq!(result.unwrap().status(), StatusCode::OK);
                assert!(server.await.unwrap());
            }
        }
    }

    #[tokio::test]
    async fn upstream_stream_item_times_out_when_idle() {
        let result = next_upstream_stream_item_with_timeout(
            std::future::pending::<Option<Result<(), reqwest::Error>>>(),
            Duration::ZERO,
        )
        .await;

        assert!(matches!(result, Err(ProviderError::Timeout)));
    }

    #[tokio::test]
    async fn upstream_error_metadata_keeps_safe_headers_only() {
        let response = response_with_status_headers_and_body(
            "429 Too Many Requests",
            &[
                ("retry-after", "4"),
                ("x-openai-request-id", "req_123"),
                ("authorization", "Bearer secret"),
            ],
            r#"{"error":{"message":"slow down"}}"#,
        )
        .await;

        let error = map_upstream_response(response).await;
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::RateLimited {
                retry_after: Some(4)
            }
        ));
        let metadata = error.upstream_metadata().unwrap();
        assert_eq!(metadata.status, 429);
        assert_eq!(metadata.retry_after, Some(4));
        assert_eq!(metadata.request_id.as_deref(), Some("req_123"));
        assert_eq!(metadata.message.as_deref(), Some("slow down"));
        assert!(
            metadata
                .headers
                .iter()
                .any(|header| header.name == "x-openai-request-id" && header.value == "req_123")
        );
        assert!(
            !metadata
                .headers
                .iter()
                .any(|header| header.name.eq_ignore_ascii_case("authorization"))
        );
    }

    #[tokio::test]
    async fn upstream_error_metadata_truncates_body_preview() {
        let body = "x".repeat(MAX_UPSTREAM_ERROR_PREVIEW_BYTES + 128);
        let response =
            response_with_status_headers_and_body("500 Internal Server Error", &[], &body).await;

        let error = map_upstream_response(response).await;
        let metadata = error.upstream_metadata().unwrap();

        assert_eq!(metadata.status, 500);
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::Overloaded { .. }
        ));
        let preview = metadata.body_preview.as_deref().unwrap();
        assert!(preview.len() < body.len());
        assert!(preview.ends_with("..."));
    }

    #[tokio::test]
    async fn upstream_error_body_read_times_out_when_idle() {
        let mut response = response_with_stalled_body("partial upstream failure").await;

        let body = read_limited_response_text_with_timeout(
            &mut response,
            MAX_UPSTREAM_ERROR_BODY_BYTES,
            Duration::from_millis(20),
        )
        .await;

        assert!(body.contains("partial upstream failure"));
        assert!(body.contains("[upstream error body read timed out]"));
    }

    #[tokio::test]
    async fn upstream_success_body_rejects_content_length_over_limit() {
        let response = response_with_status_headers_and_body("200 OK", &[], "12345").await;

        let result = read_upstream_response_text(response, 4).await;

        assert!(matches!(result, Err(ProviderError::ResponseTooLarge(_))));
    }

    #[tokio::test]
    async fn upstream_success_body_rejects_chunked_body_over_limit() {
        let response = response_with_chunked_body(&["12", "345"]).await;

        let result = read_upstream_response_text(response, 4).await;

        assert!(matches!(result, Err(ProviderError::ResponseTooLarge(_))));
    }

    #[tokio::test]
    async fn upstream_success_body_accepts_exact_limit() {
        let response = response_with_chunked_body(&["12", "34"]).await;

        let result = read_upstream_response_text(response, 4).await.unwrap();

        assert_eq!(result, "1234");
    }

    #[tokio::test]
    async fn upstream_json_body_rejects_oversize_before_parsing() {
        let response = response_with_chunked_body(&[r#"{"ok":true}"#]).await;

        let result = read_upstream_response_json::<Value>(response, 4, "invalid test JSON").await;

        assert!(matches!(result, Err(ProviderError::ResponseTooLarge(_))));
    }

    #[tokio::test]
    async fn upstream_success_body_read_times_out_when_idle() {
        let response = response_with_stalled_body("partial upstream success").await;

        let result = read_upstream_response_text_with_timeout(
            response,
            1024 * 1024,
            Duration::from_millis(20),
        )
        .await;

        assert!(matches!(result, Err(ProviderError::Timeout)));
    }

    #[tokio::test]
    async fn request_attempt_times_out_when_policy_budget_expires() {
        let result = with_request_timeout(
            std::future::pending::<Result<(), ProviderError>>(),
            Some(Duration::ZERO),
        )
        .await;

        assert!(matches!(result, Err(ProviderError::Timeout)));
    }

    #[test]
    fn request_policy_uses_one_attempt_when_configured_zero() {
        let policy = UpstreamRequestPolicy {
            max_attempts: 0,
            ..UpstreamRequestPolicy::default()
        };

        assert_eq!(policy.max_attempts(), 1);
    }

    #[test]
    fn runtime_config_overrides_request_policy() {
        let runtime = ProviderRuntimeConfig {
            retry: ProviderRetryConfig {
                max_attempts: Some(4),
                base_delay_ms: Some(50),
                connection_max_attempts: Some(6),
                connection_base_delay_ms: Some(500),
                connection_max_delay_ms: Some(8_000),
                network_errors: Some(false),
                timeout_errors: Some(false),
                rate_limits: Some(false),
                transient_statuses: Some(false),
            },
            request: ProviderRequestConfig {
                attempt_timeout_seconds: Some(30),
                ..Default::default()
            },
            ..Default::default()
        };

        let policy = UpstreamRequestPolicy::from_runtime_config(&runtime);

        assert_eq!(policy.max_attempts, 4);
        assert_eq!(policy.base_retry_delay, Duration::from_millis(50));
        assert_eq!(policy.connection_max_attempts, 6);
        assert_eq!(
            policy.connection_base_retry_delay,
            Duration::from_millis(500)
        );
        assert_eq!(
            policy.connection_max_retry_delay,
            Duration::from_millis(8_000)
        );
        assert_eq!(policy.attempt_timeout, Some(Duration::from_secs(30)));
        assert!(!policy.retry_network_errors);
        assert!(!policy.retry_timeout_errors);
        assert!(!policy.retry_rate_limits);
        assert!(!policy.retry_transient_statuses);
    }

    #[test]
    fn connection_retry_delay_is_exponential_and_capped() {
        let policy = UpstreamRequestPolicy {
            connection_base_retry_delay: Duration::from_secs(5),
            connection_max_retry_delay: Duration::from_secs(12),
            ..UpstreamRequestPolicy::default()
        };

        assert_eq!(connection_retry_delay(1, policy), Duration::from_secs(5));
        assert_eq!(connection_retry_delay(2, policy), Duration::from_secs(10));
        assert_eq!(connection_retry_delay(3, policy), Duration::from_secs(12));
    }

    #[tokio::test]
    async fn send_attempt_distinguishes_connection_failures() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let error = send_once_detailed(
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://{addr}/")),
            Some(Duration::from_secs(1)),
        )
        .await
        .unwrap_err();

        assert!(error.connection_failed);
        assert!(matches!(error.error, ProviderError::Network(_)));
    }

    #[test]
    fn runtime_config_retry_toggles_control_retryable_results() {
        let policy = UpstreamRequestPolicy {
            retry_network_errors: false,
            retry_timeout_errors: false,
            retry_rate_limits: false,
            retry_transient_statuses: false,
            ..UpstreamRequestPolicy::default()
        };

        assert!(!should_retry_result(&Err(ProviderError::Timeout), policy));
        assert!(!should_retry_result(
            &Err(ProviderError::Network("connection closed".to_string())),
            policy
        ));
        assert!(!policy.retry_http(StatusCode::TOO_MANY_REQUESTS, true));
        assert!(!policy.retry_http(StatusCode::INTERNAL_SERVER_ERROR, true));
    }
}
