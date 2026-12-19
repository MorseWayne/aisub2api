use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::http::upstream_error_metadata_from_parts;
use crate::provider::ProviderEvent;
use crate::responses::{responses_error_headers, responses_error_status, terminal_responses_error};
use aisub2api_config::settings::ReasoningMarkerMode;
use base64::Engine;
use futures::{FutureExt, Sink, SinkExt, Stream, StreamExt, stream::BoxStream};
use reqwest::{
    StatusCode, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{
    Bytes, Error as WsError, Message,
    client::IntoClientRequest,
    protocol::frame::{
        Frame,
        coding::{CloseCode, Data, OpCode},
    },
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    connect_async_tls_with_config,
};
use tracing::info;

use super::{
    ChatGptProvider, ChatGptToken, ResponsesLiteDecision,
    map_chatgpt_error_status_body_with_headers, provider_error_is_chatgpt_server_error,
    rotate_chatgpt_runtime_ids_after_server_error,
};
use crate::provider::ProviderError;

const OPENAI_BETA_HEADER: &str = "openai-beta";
const RESPONSES_WEBSOCKETS_BETA: &str = "responses_websockets=2026-02-06";
const CHATGPT_WEBSOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CHATGPT_WEBSOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const CHATGPT_WEBSOCKET_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const CHATGPT_WEBSOCKET_STARTUP_MAX_EVENTS: usize = 64;
const CHATGPT_WEBSOCKET_STARTUP_MAX_BYTES: usize = 256 * 1024;
const CHATGPT_WEBSOCKET_SEND_FRAME_BYTES: usize = 1024 * 1024;
const CHATGPT_WEBSOCKET_MAX_MESSAGE_HEADER: &str = "x-codex-websocket-max-message-bytes";
const CHATGPT_WEBSOCKET_SESSION_IDLE_TTL: Duration = Duration::from_secs(60);
const CHATGPT_CONTINUATION_SCHEMA_VERSION: &str = "chatgpt-continuation-v1";
const WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY: &str =
    "ws_request_header_x_openai_internal_codex_responses_lite";
const WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE: &str = "websocket_connection_limit_reached";
const PREVIOUS_RESPONSE_NOT_FOUND_CODE: &str = "previous_response_not_found";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChatGptWebSocketPhase {
    Connect,
    ProxyConnect,
    Send,
    FirstEvent,
    AfterFirstEvent,
    Protocol,
}

impl ChatGptWebSocketPhase {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::ProxyConnect => "proxy_connect",
            Self::Send => "send",
            Self::FirstEvent => "first_event",
            Self::AfterFirstEvent => "after_first_event",
            Self::Protocol => "protocol",
        }
    }
}

#[derive(Debug)]
pub(super) struct ChatGptWebSocketStartError {
    pub error: ProviderError,
    pub fallback_allowed: bool,
    pub phase: ChatGptWebSocketPhase,
}

impl ChatGptWebSocketStartError {
    pub(super) fn message_too_large(&self) -> bool {
        matches!(
            self.error.without_upstream_metadata(),
            ProviderError::RequestTooLarge(_)
        )
    }

    fn new(error: ProviderError, fallback_allowed: bool) -> Self {
        Self::with_phase(error, fallback_allowed, ChatGptWebSocketPhase::Protocol)
    }

    fn with_phase(
        error: ProviderError,
        fallback_allowed: bool,
        phase: ChatGptWebSocketPhase,
    ) -> Self {
        Self {
            error,
            fallback_allowed,
            phase,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatGptWebSocketProxySource {
    Provider,
    Env,
    None,
}

impl ChatGptWebSocketProxySource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Env => "env",
            Self::None => "none",
        }
    }
}

#[derive(Debug)]
struct ResolvedChatGptWebSocketProxy {
    url: Option<String>,
    source: ChatGptWebSocketProxySource,
}

type ChatGptWsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct ChatGptWsConnection {
    stream: ChatGptWsStream,
    max_message_bytes: Option<usize>,
}

struct AbortOnDropStream {
    inner: BoxStream<'static, Result<ProviderEvent, ProviderError>>,
    abort_tx: Option<watch::Sender<bool>>,
}

impl AbortOnDropStream {
    fn new(
        inner: BoxStream<'static, Result<ProviderEvent, ProviderError>>,
        abort_tx: watch::Sender<bool>,
    ) -> Self {
        Self {
            inner,
            abort_tx: Some(abort_tx),
        }
    }
}

impl Stream for AbortOnDropStream {
    type Item = Result<ProviderEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl Drop for AbortOnDropStream {
    fn drop(&mut self) {
        if let Some(abort_tx) = self.abort_tx.take() {
            let _ = abort_tx.send(true);
        }
    }
}

/// Only live requests occupy this table. Concurrent branches poison the
/// whole overlap, so even the last branch to return cannot publish a parent.
#[derive(Default, Debug, Clone)]
struct ActiveTurns(Arc<std::sync::Mutex<HashMap<String, TurnState>>>);
#[derive(Default, Debug)]
struct TurnState {
    count: usize,
    branched: bool,
}

#[derive(Debug)]
struct TurnLease {
    table: ActiveTurns,
    id: String,
}
impl ActiveTurns {
    fn acquire(&self, id: &str) -> TurnLease {
        let mut turns = self.0.lock().expect("active turns");
        let state = turns.entry(id.to_owned()).or_default();
        state.count += 1;
        state.branched |= state.count > 1;
        TurnLease {
            table: self.clone(),
            id: id.to_owned(),
        }
    }
    fn contains(&self, id: &str) -> bool {
        self.0.lock().expect("active turns").contains_key(id)
    }
}
impl TurnLease {
    fn exclusive(&self) -> bool {
        self.table
            .0
            .lock()
            .expect("active turns")
            .get(&self.id)
            .is_some_and(|s| !s.branched)
    }
}
impl Drop for TurnLease {
    fn drop(&mut self) {
        let mut turns = self.table.0.lock().expect("active turns");
        let state = turns.get_mut(&self.id).expect("registered request");
        state.count -= 1;
        if state.count == 0 {
            turns.remove(&self.id);
        }
    }
}

pub(super) struct ChatGptWebSocketSession {
    cached: Vec<CachedWebSocketConnection>,
    max_idle_connections: usize,
    continuations: HashMap<ContinuationKey, CachedContinuation>,
    turns: ActiveTurns,
    next_connection_id: u64,
}

impl ChatGptWebSocketSession {
    pub fn new(max_idle_connections: usize) -> Self {
        Self {
            cached: Vec::new(),
            max_idle_connections: max_idle_connections.max(1),
            continuations: HashMap::new(),
            turns: Default::default(),
            next_connection_id: 1,
        }
    }

    fn take_fresh(
        &mut self,
        key: &WebSocketConnectionKey,
        preferred_connection_id: Option<u64>,
    ) -> Option<(ChatGptWsConnection, u64)> {
        self.prune_expired_connections();
        let index = preferred_connection_id
            .and_then(|connection_id| {
                self.cached
                    .iter()
                    .position(|cached| cached.connection_id == connection_id && cached.key == *key)
            })
            .or_else(|| self.cached.iter().position(|cached| cached.key == *key))?;
        let cached = self.cached.swap_remove(index);
        Some((cached.connection, cached.connection_id))
    }

    fn store_connection(
        &mut self,
        connection: ChatGptWsConnection,
        key: WebSocketConnectionKey,
        connection_id: Option<u64>,
    ) -> u64 {
        self.prune_expired_connections();
        if self.cached.len() >= self.max_idle_connections
            && let Some((index, _)) = self
                .cached
                .iter()
                .enumerate()
                .min_by_key(|(_, cached)| cached.last_used)
        {
            let evicted = self.cached.swap_remove(index);
            self.invalidate_continuations_for_connection(evicted.connection_id);
        }
        let connection_id = connection_id.unwrap_or_else(|| self.allocate_connection_id());
        self.cached.push(CachedWebSocketConnection {
            connection,
            key,
            connection_id,
            last_used: Instant::now(),
        });
        connection_id
    }

    fn allocate_connection_id(&mut self) -> u64 {
        let connection_id = self.next_connection_id;
        self.next_connection_id = self.next_connection_id.saturating_add(1).max(1);
        connection_id
    }

    fn preferred_connection_id(
        &mut self,
        provider: &ChatGptProvider,
        token: &ChatGptToken,
        body: &Value,
        stable_client_conversation_id: Option<&str>,
    ) -> Option<u64> {
        self.prune_expired_continuations();
        let key = continuation_key(provider, token, body, stable_client_conversation_id)?;
        if self.turns.contains(&key.stable_client_conversation_id) {
            return None;
        }
        self.continuations
            .get(&key)
            .map(|entry| entry.connection_id)
    }

    fn prepare_continuation(
        &mut self,
        provider: &ChatGptProvider,
        token: &ChatGptToken,
        body: &Value,
        stable_client_conversation_id: Option<&str>,
        active_connection_id: Option<u64>,
        request_id: u64,
    ) -> ContinuationAttempt {
        self.prune_expired_continuations();
        let Some(key) = continuation_key(provider, token, body, stable_client_conversation_id)
        else {
            return ContinuationAttempt::disabled(
                body.clone(),
                ContinuationDisabledReason::MissingKey,
            );
        };
        let id = &key.stable_client_conversation_id;
        let lease = self.turns.acquire(id);
        // A checked-out connection consumes its old baseline. Any early
        // return, including cancellation before the first frame, drops it.
        self.continuations
            .retain(|k, _| k.stable_client_conversation_id != *id || k == &key);
        let cached = self.continuations.remove(&key);
        let mut turn = ContinuationAttempt {
            key: Some(key),
            lease: Some(lease),
            receipt: None,
            send_body: body.clone(),
            disabled_reason: ContinuationDisabledReason::MissingSession,
            ..Default::default()
        };
        if !turn.exclusive() {
            turn.disabled_reason = ContinuationDisabledReason::Busy;
            return turn;
        }
        let Some(full_input) = response_input_items(body) else {
            turn.disabled_reason = ContinuationDisabledReason::InvalidInput;
            return turn;
        };
        turn.full_input = full_input;
        turn.canonical_body = canonical_request_body(body);
        turn.update_on_success = true;
        let Some(active_connection_id) = active_connection_id else {
            turn.disabled_reason = ContinuationDisabledReason::ConnectionNotReused;
            return turn;
        };
        turn.disabled_reason = match cached {
            None => ContinuationDisabledReason::MissingSession,
            Some(cached) if cached.canonical_body != turn.canonical_body => {
                info!(request_id,transport="websocket",websocket_connection_id=active_connection_id,
                      changed_fields=?continuation_body_mismatch_fields(&cached.canonical_body,&turn.canonical_body),
                      "ChatGPT websocket continuation body changed");
                ContinuationDisabledReason::BodyMismatch
            }
            Some(cached) if cached.connection_id != active_connection_id => {
                ContinuationDisabledReason::ConnectionNotReused
            }
            Some(cached) if cached.response_id.is_empty() => {
                ContinuationDisabledReason::MissingResponseId
            }
            Some(cached) => {
                if let Some(delta) = continuation_delta(&cached, &turn.full_input) {
                    turn.send_body["previous_response_id"] = Value::String(cached.response_id);
                    turn.send_body["input"] = Value::Array(delta);
                    turn.used = true;
                    ContinuationDisabledReason::None
                } else {
                    ContinuationDisabledReason::PrefixMismatch
                }
            }
        };
        turn
    }

    fn complete_continuation(
        &mut self,
        attempt: &ContinuationAttempt,
        terminal_event: &Value,
        connection_id: u64,
    ) -> CacheOutcome {
        let Some(key) = attempt.key.as_ref() else {
            return CacheOutcome::Disabled;
        };
        if !attempt.update_on_success || !attempt.exclusive() {
            return CacheOutcome::NotExclusive;
        }
        if !is_successful_completed_event(terminal_event) {
            self.clear_continuation_for_key(key);
            return CacheOutcome::Unsuccessful;
        }

        let Some(response_id) = terminal_response_id(terminal_event) else {
            self.clear_continuation_for_key(key);
            return CacheOutcome::MissingResponseId;
        };
        let Some(assistant_output_items) = terminal_assistant_output_items(terminal_event) else {
            self.clear_continuation_for_key(key);
            return CacheOutcome::UnrepresentableOutput;
        };

        if crate::provider::serialized_json_size(&attempt.canonical_body)
            .unwrap_or(u64::MAX)
            .saturating_add(
                attempt
                    .full_input
                    .iter()
                    .chain(&assistant_output_items)
                    .fold(0u64, |n, v| {
                        n.saturating_add(
                            crate::provider::serialized_json_size(v).unwrap_or(u64::MAX),
                        )
                    }),
            )
            > 4 * 1024 * 1024
        {
            self.clear_continuation_for_key(key);
            return CacheOutcome::TooLarge;
        }
        self.invalidate_continuations_for_connection(connection_id);
        self.continuations.insert(
            key.clone(),
            CachedContinuation {
                canonical_body: attempt.canonical_body.clone(),
                full_input: attempt.full_input.clone(),
                assistant_output_items,
                response_id: response_id.to_string(),
                connection_id,
                updated_at: Instant::now(),
            },
        );
        CacheOutcome::Stored
    }

    fn fail_continuation_for_connection(
        &mut self,
        attempt: &ContinuationAttempt,
        checked_out_connection_id: Option<u64>,
    ) {
        if let Some(connection_id) = checked_out_connection_id {
            self.invalidate_continuations_for_connection(connection_id);
        }
        if let Some(key) = &attempt.key {
            self.clear_continuation_for_key(key);
        }
    }

    fn clear_continuation_for_key(&mut self, key: &ContinuationKey) {
        self.continuations.remove(key);
    }

    fn invalidate_continuations_for_connection(&mut self, connection_id: u64) {
        self.continuations
            .retain(|_, cached| cached.connection_id != connection_id);
    }

    fn prune_expired_continuations(&mut self) {
        self.continuations
            .retain(|_, cached| cached.updated_at.elapsed() <= CHATGPT_WEBSOCKET_SESSION_IDLE_TTL);
    }

    fn prune_expired_connections(&mut self) {
        let expired_connection_ids = self
            .cached
            .iter()
            .filter(|cached| cached.last_used.elapsed() > CHATGPT_WEBSOCKET_SESSION_IDLE_TTL)
            .map(|cached| cached.connection_id)
            .collect::<Vec<_>>();
        self.cached
            .retain(|cached| cached.last_used.elapsed() <= CHATGPT_WEBSOCKET_SESSION_IDLE_TTL);
        for connection_id in expired_connection_ids {
            self.invalidate_continuations_for_connection(connection_id);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ContinuationKey {
    provider_id: String,
    account_id: String,
    auth_identity: String,
    model: String,
    stable_client_conversation_id: String,
    schema_version: &'static str,
}

#[derive(Debug, Clone)]
struct CachedContinuation {
    canonical_body: Value,
    full_input: Vec<Value>,
    assistant_output_items: Vec<Value>,
    response_id: String,
    connection_id: u64,
    updated_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContinuationDisabledReason {
    None,
    MissingKey,
    MissingSession,
    Busy,
    InvalidInput,
    BodyMismatch,
    PrefixMismatch,
    MissingResponseId,
    ConnectionNotReused,
}

impl ContinuationDisabledReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::MissingKey => "missing_key",
            Self::MissingSession => "missing_session",
            Self::Busy => "busy",
            Self::InvalidInput => "invalid_input",
            Self::BodyMismatch => "body_mismatch",
            Self::PrefixMismatch => "prefix_mismatch",
            Self::MissingResponseId => "missing_response_id",
            Self::ConnectionNotReused => "connection_not_reused",
        }
    }
}

#[derive(Debug)]
struct ContinuationAttempt {
    lease: Option<TurnLease>,
    receipt: Option<watch::Receiver<bool>>,
    key: Option<ContinuationKey>,
    send_body: Value,
    canonical_body: Value,
    full_input: Vec<Value>,
    used: bool,
    update_on_success: bool,
    disabled_reason: ContinuationDisabledReason,
}

impl Default for ContinuationAttempt {
    fn default() -> Self {
        Self {
            lease: None,
            receipt: None,
            key: None,
            canonical_body: Value::Null,
            full_input: Vec::new(),
            send_body: Value::Null,
            used: false,
            update_on_success: false,
            disabled_reason: ContinuationDisabledReason::MissingKey,
        }
    }
}
impl ContinuationAttempt {
    fn disabled(body: Value, disabled_reason: ContinuationDisabledReason) -> Self {
        Self {
            send_body: body,
            disabled_reason,
            ..Self::default()
        }
    }
    fn exclusive(&self) -> bool {
        self.lease.as_ref().is_some_and(TurnLease::exclusive)
    }
}

struct CachedWebSocketConnection {
    connection: ChatGptWsConnection,
    key: WebSocketConnectionKey,
    connection_id: u64,
    last_used: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WebSocketConnectionKey {
    provider_id: String,
    account_id: String,
    auth_identity: String,
    model: String,
    session_id: String,
    thread_id: String,
    window_id: String,
}

fn websocket_connection_key(
    provider: &ChatGptProvider,
    token: &ChatGptToken,
    body: &Value,
) -> WebSocketConnectionKey {
    let runtime_ids = provider.runtime_ids_snapshot();
    WebSocketConnectionKey {
        provider_id: provider.id.clone(),
        account_id: token.account_id.as_deref().unwrap_or_default().to_string(),
        auth_identity: super::model_identity::with_routing_headers(
            &token.model_cache_identity(),
            &provider.runtime,
        ),
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        session_id: runtime_ids.session_id,
        thread_id: runtime_ids.thread_id,
        window_id: runtime_ids.window_id,
    }
}

/// Diagnose a mismatch without logging prompts, tools, identities or values.
fn continuation_body_mismatch_fields(cached: &Value, current: &Value) -> Vec<String> {
    let mut fields = std::collections::BTreeSet::new();
    for key in cached
        .as_object()
        .into_iter()
        .flat_map(|object| object.keys())
        .chain(
            current
                .as_object()
                .into_iter()
                .flat_map(|object| object.keys()),
        )
    {
        if cached.get(key) != current.get(key) {
            fields.insert(key.chars().take(64).collect::<String>());
            if fields.len() >= 16 {
                break;
            }
        }
    }
    fields.into_iter().collect()
}

fn continuation_delta(cached: &CachedContinuation, full_input: &[Value]) -> Option<Vec<Value>> {
    if cached.assistant_output_items.is_empty() {
        return None;
    }
    let suffix = full_input
        .strip_prefix(cached.full_input.as_slice())?
        .strip_prefix(cached.assistant_output_items.as_slice())?;
    (!suffix.is_empty()).then(|| suffix.to_vec())
}

fn continuation_key(
    provider: &ChatGptProvider,
    token: &ChatGptToken,
    body: &Value,
    stable_client_conversation_id: Option<&str>,
) -> Option<ContinuationKey> {
    Some(ContinuationKey {
        provider_id: provider.id.clone(),
        account_id: token.account_id.as_deref()?.trim().to_string(),
        auth_identity: super::model_identity::with_routing_headers(
            &token.model_cache_identity(),
            &provider.runtime,
        ),
        model: body.get("model")?.as_str()?.trim().to_string(),
        stable_client_conversation_id: stable_client_conversation_id?.trim().to_string(),
        schema_version: CHATGPT_CONTINUATION_SCHEMA_VERSION,
    })
    .filter(|key| {
        !key.provider_id.is_empty()
            && !key.account_id.is_empty()
            && !key.model.is_empty()
            && !key.stable_client_conversation_id.is_empty()
            && !key.stable_client_conversation_id.starts_with("cp-synth-")
    })
}

fn response_input_items(body: &Value) -> Option<Vec<Value>> {
    body.get("input").and_then(Value::as_array).cloned()
}

fn canonical_request_body(body: &Value) -> Value {
    let mut body = body.clone();
    if let Some(object) = body.as_object_mut() {
        object.remove("input");
        object.remove("previous_response_id");
        object.remove("type");
        object.remove("generate");
        if let Some(meta) = object
            .get_mut("client_metadata")
            .and_then(Value::as_object_mut)
        {
            meta.remove("turn_id");
            // Ignore only transient IDs. Unrecognized metadata must participate
            // in equality instead of silently authorizing continuation.
            if let Some(raw) = meta.get("x-codex-turn-metadata").and_then(Value::as_str)
                && let Ok(Value::Object(mut fields)) = serde_json::from_str::<Value>(raw)
            {
                fields.remove("turn_id");
                meta.insert("x-codex-turn-metadata".into(), Value::Object(fields));
            }
        }
    }
    canonical_json_value(body)
}

fn canonical_json_value(value: Value) -> Value {
    match value {
        Value::Array(values) => {
            Value::Array(values.into_iter().map(canonical_json_value).collect())
        }
        Value::Object(object) => {
            let sorted = object
                .into_iter()
                .map(|(key, value)| (key, canonical_json_value(value)))
                .collect::<BTreeMap<_, _>>();
            let mut mapped = Map::new();
            for (key, value) in sorted {
                mapped.insert(key, value);
            }
            Value::Object(mapped)
        }
        value => value,
    }
}

fn is_successful_completed_event(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("response.completed")
        && event
            .get("response")
            .and_then(|response| response.get("status"))
            .and_then(Value::as_str)
            .is_none_or(|status| status == "completed")
}

fn terminal_response_id(event: &Value) -> Option<&str> {
    event
        .get("response")
        .unwrap_or(event)
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn terminal_assistant_output_items(event: &Value) -> Option<Vec<Value>> {
    let output = event.pointer("/response/output")?.as_array()?;
    if output.is_empty() {
        return None;
    }
    let mut items = Vec::new();
    for item in output {
        // A client that cannot replay this item exactly must send the full request.
        if item["type"] == "reasoning" {
            items.push(item.clone());
            continue;
        }
        let allowed: &[&str] = match item["type"].as_str()? {
            "message" => &["type", "id", "status", "role", "content"],
            "function_call" => &["type", "id", "status", "name", "call_id", "arguments"],
            "custom_tool_call" => &["type", "id", "status", "name", "call_id", "input"],
            _ => return None,
        };
        if item
            .as_object()?
            .keys()
            .any(|k| !allowed.contains(&k.as_str()))
            || item.get("phase").is_some()
            || item.get("status").is_some_and(|s| s != "completed")
        {
            return None;
        }

        items.push(assistant_output_item_to_input_prefix_item(item)?);
    }
    Some(items)
}

fn assistant_output_item_to_input_prefix_item(item: &Value) -> Option<Value> {
    match item.get("type").and_then(Value::as_str) {
        Some("message") => assistant_message_output_to_input_item(item),
        Some("function_call") => assistant_function_call_output_to_input_item(item),
        Some("custom_tool_call") => assistant_custom_tool_call_output_to_input_item(item),
        Some(_) | None => None,
    }
}

fn assistant_message_output_to_input_item(item: &Value) -> Option<Value> {
    let role = item
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("assistant");
    if role != "assistant" {
        return None;
    }
    let content = item.get("content")?.as_array()?;
    let [part] = content.as_slice() else {
        return None;
    };
    if part
        .as_object()?
        .keys()
        .any(|k| !matches!(k.as_str(), "type" | "text" | "annotations"))
        || part["type"] != "output_text"
        || part
            .get("annotations")
            .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
    {
        return None;
    }
    let text = part["text"].as_str()?;
    Some(Value::Object(Map::from_iter([
        ("role".to_string(), Value::String("assistant".to_string())),
        ("content".to_string(), Value::String(text.to_owned())),
    ])))
}

fn assistant_function_call_output_to_input_item(item: &Value) -> Option<Value> {
    let call_id = item.get("call_id").and_then(Value::as_str)?;
    let name = item.get("name").and_then(Value::as_str)?;
    let arguments = item
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some(Value::Object(Map::from_iter([
        (
            "type".to_string(),
            Value::String("function_call".to_string()),
        ),
        ("call_id".to_string(), Value::String(call_id.to_string())),
        ("name".to_string(), Value::String(name.to_string())),
        (
            "arguments".to_string(),
            Value::String(arguments.to_string()),
        ),
    ])))
}

fn assistant_custom_tool_call_output_to_input_item(item: &Value) -> Option<Value> {
    let call_id = item.get("call_id").and_then(Value::as_str)?;
    let name = item.get("name").and_then(Value::as_str)?;
    let input = item.get("input").and_then(Value::as_str)?;
    Some(Value::Object(Map::from_iter([
        (
            "type".to_string(),
            Value::String("custom_tool_call".to_string()),
        ),
        ("call_id".to_string(), Value::String(call_id.to_string())),
        ("name".to_string(), Value::String(name.to_string())),
        ("input".to_string(), Value::String(input.to_string())),
    ])))
}

pub(super) struct ChatGptWebSocketStreamStart {
    pub(super) stream: BoxStream<'static, Result<ProviderEvent, ProviderError>>,
    pub(super) websocket_reused: bool,
    pub(super) continuation_used: bool,
    pub(super) continuation_disabled_reason: &'static str,
    pub(super) request_body_bytes: usize,
    pub(super) upstream_send_body_bytes: usize,
}

pub(super) struct ChatGptWebSocketRequestContext<'a> {
    pub(super) session: super::WebSocketSession,
    pub(super) attempts: crate::http::UpstreamRetryBudget,
    pub(super) marker_mode: ReasoningMarkerMode,
    pub(super) stable_client_conversation_id: Option<&'a str>,
    pub(super) request_id: u64,
    pub(super) responses_lite: ResponsesLiteDecision,
}

pub(super) async fn open_websocket_stream<F>(
    provider: &ChatGptProvider,
    body: Value,
    token: &ChatGptToken,
    context: ChatGptWebSocketRequestContext<'_>,
    on_event: F,
    responses_correlation: crate::responses::ResponsesCorrelation,
) -> Result<ChatGptWebSocketStreamStart, ChatGptWebSocketStartError>
where
    F: Fn(&Value) + Send + Sync + 'static,
{
    let ChatGptWebSocketRequestContext {
        session: websocket_session,
        attempts,
        marker_mode,
        stable_client_conversation_id,
        request_id,
        responses_lite,
    } = context;
    let request_body_bytes = serde_json::to_vec(&body).map_or(0, |bytes| bytes.len());
    let idle_timeout = websocket_idle_timeout(provider);
    let connection_key = websocket_connection_key(provider, token, &body);
    let (mut connection, reused, checked_out_connection_id) = match checkout_connection(
        provider,
        &websocket_session,
        token,
        &connection_key,
        &body,
        stable_client_conversation_id,
    )
    .await
    {
        Ok((stream, reused, connection_id)) => (stream, reused, connection_id),
        Err(error) => {
            return Err(error);
        }
    };
    let mut continuation = websocket_session.lock().await.prepare_continuation(
        provider,
        token,
        &body,
        stable_client_conversation_id,
        checked_out_connection_id,
        request_id,
    );
    continuation.receipt = Some(attempts.delivery.subscribe());
    let upstream_send_body_bytes =
        serde_json::to_vec(&continuation.send_body).map_or(0, |bytes| bytes.len());
    let continuation_used = continuation.used;
    let continuation_disabled_reason = continuation.disabled_reason.as_str();
    info!(
        request_id,
        transport = "websocket",
        continuation_key_present = continuation.key.is_some(),
        continuation_used = continuation.used,
        continuation_disabled_reason = continuation.disabled_reason.as_str(),
        continuation_send_body_bytes = upstream_send_body_bytes,
        continuation_websocket_reused = reused,
        websocket_connection_id = checked_out_connection_id.unwrap_or(0),
        prompt_cache_key_present = body.get("prompt_cache_key").is_some(),
        stable_client_conversation_id_present = stable_client_conversation_id.is_some(),
        continuation_delta_items = continuation
            .send_body
            .get("input")
            .and_then(|value| value.as_array())
            .map(Vec::len)
            .unwrap_or(0),
        continuation_cached_input_items = continuation.full_input.len(),
        continuation_schema_version = CHATGPT_CONTINUATION_SCHEMA_VERSION,
        "ChatGPT websocket continuation decision"
    );

    let request_text = match response_create_request_text(
        continuation.send_body.clone(),
        responses_lite.is_enabled(),
    ) {
        Ok(request_text) => request_text,
        Err(error) => {
            websocket_session
                .lock()
                .await
                .fail_continuation_for_connection(&continuation, checked_out_connection_id);
            return Err(error);
        }
    };
    if provider.raw_log.raw_api_payloads {
        let request_id_str = request_id.to_string();
        crate::raw_log::log_raw_api_payload_str(
            "upstream_request",
            &provider.id,
            "websocket",
            Some(&request_id_str),
            &request_text,
        );
    }
    let mut startup_events = Vec::new();
    let mut startup_bytes = 0_usize;
    let mut startup_phase = ChatGptWebSocketPhase::Send;
    let startup_timeout = provider
        .chatgpt_config
        .websocket_startup_timeout_seconds
        .map(Duration::from_secs)
        .unwrap_or(CHATGPT_WEBSOCKET_STARTUP_TIMEOUT);
    let startup_started = Instant::now();
    // One budget covers sending and every prelude/control frame. Individual
    // ping/pong or metadata messages must not extend startup indefinitely.
    let startup = tokio::time::timeout(startup_timeout, async {
        let attempt_id = attempts
            .begin()
            .map_err(|e| ChatGptWebSocketStartError::new(e, false))?;
        tracing::debug!(
            request_id,
            attempt_id,
            "starting upstream WebSocket attempt"
        );
        let mut early_events = send_websocket_request(
            &mut connection,
            request_text,
            idle_timeout,
            &mut startup_phase,
        )
        .await?
        .into_iter();
        startup_phase = ChatGptWebSocketPhase::FirstEvent;
        loop {
            let event = if let Some(event) = early_events.next() {
                event
            } else {
                read_next_json_event(&mut connection.stream, idle_timeout, true)
                    .await
                    .map_err(|mut error| {
                        if error.message_too_large() && !startup_events.is_empty() {
                            error.fallback_allowed = false;
                        }
                        error
                    })?
            };
            if websocket_event_can_emit_downstream_sse(&event) {
                return Ok(event);
            }
            let event_bytes = event.to_string().len();
            if startup_events.len() >= CHATGPT_WEBSOCKET_STARTUP_MAX_EVENTS
                || event_bytes > CHATGPT_WEBSOCKET_STARTUP_MAX_BYTES.saturating_sub(startup_bytes)
            {
                return Err(ChatGptWebSocketStartError::with_phase(
                    ProviderError::Network(
                        "ChatGPT websocket startup prelude exceeded its buffer limit".to_string(),
                    ),
                    true,
                    ChatGptWebSocketPhase::FirstEvent,
                ));
            }
            info!(
                request_id,
                transport = "websocket",
                event_type = event
                    .get("type")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown"),
                websocket_prelude_events = startup_events.len() + 1,
                "ChatGPT websocket prelude upstream event received before downstream stream start"
            );
            startup_bytes += event_bytes;
            startup_events.push(event);
        }
    })
    .await
    .unwrap_or_else(|_| {
        Err(ChatGptWebSocketStartError::with_phase(
            ProviderError::Timeout,
            startup_phase != ChatGptWebSocketPhase::AfterFirstEvent,
            startup_phase,
        ))
    });
    let first_event = match startup {
        Ok(event) => event,
        Err(mut error) => {
            info!(
                request_id,
                transport = "websocket",
                websocket_failure_phase = error.phase.as_str(),
                websocket_reused = reused,
                websocket_connection_id = checked_out_connection_id.unwrap_or(0),
                continuation_used = continuation.used,
                startup_elapsed_ms = startup_started.elapsed().as_millis() as u64,
                startup_timeout_ms = startup_timeout.as_millis() as u64,
                websocket_prelude_events = startup_events.len(),
                websocket_prelude_bytes = startup_bytes,
                "ChatGPT websocket startup did not complete"
            );
            if continuation_error_allows_sse_fallback(&continuation, &error.error) {
                websocket_session
                    .lock()
                    .await
                    .fail_continuation_for_connection(&continuation, checked_out_connection_id);
                info!(
                    request_id,
                    transport = "websocket",
                    websocket_reused = reused,
                    websocket_connection_id = checked_out_connection_id.unwrap_or(0),
                    continuation_used = continuation.used,
                    websocket_prelude_events = startup_events.len(),
                    "ChatGPT websocket continuation response id was rejected"
                );
                close_or_release_websocket(connection.stream).await;
                error.fallback_allowed = true;
                return Err(error);
            }
            websocket_session
                .lock()
                .await
                .fail_continuation_for_connection(&continuation, checked_out_connection_id);
            return Err(error);
        }
    };
    let first_event_terminal = is_terminal_response_event(&first_event);
    let (tx_event, rx_event) = mpsc::channel::<Result<Value, ProviderError>>(1600);
    for startup_event in startup_events {
        if tx_event.send(Ok(startup_event)).await.is_err() {
            websocket_session
                .lock()
                .await
                .fail_continuation_for_connection(&continuation, checked_out_connection_id);
            return Err(ChatGptWebSocketStartError::new(
                response_consumer_dropped_error(),
                false,
            ));
        }
    }
    if tx_event.send(Ok(first_event.clone())).await.is_err() {
        websocket_session
            .lock()
            .await
            .fail_continuation_for_connection(&continuation, checked_out_connection_id);
        return Err(ChatGptWebSocketStartError::new(
            response_consumer_dropped_error(),
            false,
        ));
    }

    let runtime_ids = provider.runtime_ids_handle();
    let websocket = Arc::clone(&provider.websocket);
    let (abort_tx, mut abort_rx) = watch::channel(false);
    tokio::spawn(async move {
        let server_failure = |retry_after| {
            rotate_chatgpt_runtime_ids_after_server_error(&runtime_ids, request_id, "websocket");
            websocket
                .lock()
                .expect("websocket state lock poisoned")
                .fall_back(&websocket_session, false, retry_after, request_id);
        };
        if first_event_terminal {
            let server_error = super::chatgpt_event_is_server_error(&first_event);
            if server_error {
                server_failure(
                    crate::responses::native_failure_metadata(&first_event)
                        .and_then(|meta| meta.retry_after),
                );
                close_or_release_websocket(connection.stream).await;
            } else {
                complete_and_store_connection(
                    websocket_session,
                    connection,
                    connection_key,
                    &continuation,
                    &first_event,
                    WebSocketCompletionContext {
                        request_id,
                        request_websocket_reused: reused,
                        checked_out_connection_id,
                    },
                )
                .await;
            }
            return;
        }

        loop {
            tokio::select! {
                _ = abort_rx.changed() => {
                    websocket_session
                        .lock()
                        .await
                        .fail_continuation_for_connection(&continuation, checked_out_connection_id);
                    close_or_release_websocket(connection.stream).await;
                    return;
                }
                result = read_next_json_event(&mut connection.stream, idle_timeout, false) => {
                    match result {
                        Ok(event) => {
                            let terminal = is_terminal_response_event(&event);
                            if tx_event.send(Ok(event.clone())).await.is_err() {
                                websocket_session
                                    .lock()
                                    .await
                                    .fail_continuation_for_connection(
                                        &continuation,
                                        checked_out_connection_id,
                                    );
                                close_or_release_websocket(connection.stream).await;
                                return;
                            }
                            if terminal {
                                let server_error = super::chatgpt_event_is_server_error(&event);
                                if server_error {
                                    server_failure(crate::responses::native_failure_metadata(&event).and_then(|meta| meta.retry_after));
                                    close_or_release_websocket(connection.stream).await;
                                } else {
                                    complete_and_store_connection(
                                        websocket_session,
                                        connection,
                                        connection_key,
                                        &continuation,
                                        &event,
                                        WebSocketCompletionContext {
                                            request_id,
                                            request_websocket_reused: reused,
                                            checked_out_connection_id,
                                        },
                                    )
                                    .await;
                                }
                                return;
                            }
                        }
                        Err(error) => {
                            let server_error = provider_error_is_chatgpt_server_error(&error.error);
                            websocket_session
                                .lock()
                                .await
                                .fail_continuation_for_connection(
                                    &continuation,
                                    checked_out_connection_id,
                                );
                            if server_error {
                                server_failure(error.error.upstream_metadata().and_then(|meta| meta.retry_after));
                            }
                            let _ = tx_event.send(Err(error.error)).await;
                            return;
                        }
                    }
                }
            }
        }
    });

    let stream = crate::responses::stream_responses_json_events_with_context_and_observer(
        rx_event,
        marker_mode,
        responses_correlation,
        on_event,
    );
    Ok(ChatGptWebSocketStreamStart {
        stream: Box::pin(AbortOnDropStream::new(stream, abort_tx)),
        websocket_reused: reused,
        continuation_used,
        continuation_disabled_reason,
        request_body_bytes,
        upstream_send_body_bytes,
    })
}

async fn checkout_connection(
    provider: &ChatGptProvider,
    websocket_session: &super::WebSocketSession,
    token: &ChatGptToken,
    key: &WebSocketConnectionKey,
    body: &Value,
    stable_client_conversation_id: Option<&str>,
) -> Result<(ChatGptWsConnection, bool, Option<u64>), ChatGptWebSocketStartError> {
    let cached = {
        let mut session = websocket_session.lock().await;
        let preferred_connection_id =
            session.preferred_connection_id(provider, token, body, stable_client_conversation_id);
        session.take_fresh(key, preferred_connection_id)
    };
    if let Some((connection, connection_id)) = cached {
        return Ok((connection, true, Some(connection_id)));
    }

    let url = websocket_url(provider)?;
    let headers = websocket_headers(provider, token, body)?;
    let connection = connect_websocket(provider, url, headers).await?;
    Ok((connection, false, None))
}

#[derive(Debug, PartialEq, Eq)]
enum CacheOutcome {
    Stored,
    Disabled,
    NotExclusive,
    Unsuccessful,
    MissingResponseId,
    UnrepresentableOutput,
    TooLarge,
}

struct WebSocketCompletionContext {
    request_id: u64,
    request_websocket_reused: bool,
    checked_out_connection_id: Option<u64>,
}

async fn complete_and_store_connection(
    websocket_session: Arc<tokio::sync::Mutex<ChatGptWebSocketSession>>,
    connection: ChatGptWsConnection,
    key: WebSocketConnectionKey,
    continuation: &ContinuationAttempt,
    terminal_event: &Value,
    context: WebSocketCompletionContext,
) {
    let WebSocketCompletionContext {
        request_id,
        request_websocket_reused,
        checked_out_connection_id,
    } = context;
    // No session lock while the projection or the downstream is pending.
    // Unconfirmed prefixes never enter the continuation registry.
    if continuation.update_on_success {
        let accepted = match continuation.receipt.clone() {
            Some(mut receipt) => receipt.wait_for(|v| *v).await.is_ok(),
            None => false,
        };
        if !accepted {
            websocket_session
                .lock()
                .await
                .fail_continuation_for_connection(continuation, checked_out_connection_id);
            close_or_release_websocket(connection.stream).await;
            return;
        }
    }
    let mut session = websocket_session.lock().await;
    let cached_connection_id = session.store_connection(connection, key, checked_out_connection_id);
    let cache_outcome =
        session.complete_continuation(continuation, terminal_event, cached_connection_id);
    let continuation_cached = cache_outcome == CacheOutcome::Stored;
    drop(session);

    info!(
        request_id,
        transport = "websocket",
        websocket_reused = request_websocket_reused,
        websocket_cached = true,
        websocket_connection_id = cached_connection_id,
        continuation_cached,
        continuation_cache_outcome=?cache_outcome,
        "ChatGPT websocket response stream completed"
    );
}

fn websocket_url(provider: &ChatGptProvider) -> Result<Url, ChatGptWebSocketStartError> {
    let mut url = Url::parse(&provider.endpoint).map_err(|error| {
        ChatGptWebSocketStartError::new(
            ProviderError::InvalidRequest(format!(
                "invalid ChatGPT websocket endpoint {}: {error}",
                provider.endpoint
            )),
            false,
        )
    })?;

    let scheme = match url.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        other => {
            return Err(ChatGptWebSocketStartError::new(
                ProviderError::InvalidRequest(format!(
                    "unsupported ChatGPT websocket endpoint scheme: {other}"
                )),
                false,
            ));
        }
    };
    url.set_scheme(scheme).map_err(|_| {
        ChatGptWebSocketStartError::new(
            ProviderError::InvalidRequest(format!(
                "failed to convert ChatGPT endpoint to websocket URL: {}",
                provider.endpoint
            )),
            false,
        )
    })?;

    if !provider.runtime.request.query_params.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (name, value) in &provider.runtime.request.query_params {
            pairs.append_pair(name, value);
        }
    }

    Ok(url)
}

fn websocket_headers(
    provider: &ChatGptProvider,
    token: &ChatGptToken,
    body: &Value,
) -> Result<HeaderMap, ChatGptWebSocketStartError> {
    let mut headers = provider.translated_responses_headers();
    let authorization = format!("Bearer {}", token.access_token);
    let runtime_ids = provider.runtime_ids_snapshot();
    let session_id = super::responses::codex_client_metadata_value(body, "session_id")
        .unwrap_or(&runtime_ids.session_id);
    let thread_id = super::responses::codex_client_metadata_value(body, "thread_id")
        .unwrap_or(&runtime_ids.thread_id);
    let window_id = super::responses::codex_client_metadata_value(body, "x-codex-window-id")
        .unwrap_or(&runtime_ids.window_id);
    let client_request_id = super::chatgpt_runtime_id();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&authorization).map_err(invalid_header_error("authorization"))?,
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(USER_AGENT, provider.request_headers.user_agent.clone());
    headers.insert(
        HeaderName::from_static("originator"),
        provider.request_headers.originator.clone(),
    );
    headers.insert(
        HeaderName::from_static("x-client-request-id"),
        HeaderValue::from_str(&client_request_id)
            .map_err(invalid_header_error("x-client-request-id"))?,
    );
    headers.insert(
        HeaderName::from_static("session-id"),
        HeaderValue::from_str(session_id).map_err(invalid_header_error("session-id"))?,
    );
    headers.insert(
        HeaderName::from_static("thread-id"),
        HeaderValue::from_str(thread_id).map_err(invalid_header_error("thread-id"))?,
    );
    headers.insert(
        HeaderName::from_static("x-codex-window-id"),
        HeaderValue::from_str(window_id).map_err(invalid_header_error("x-codex-window-id"))?,
    );
    headers.insert(
        HeaderName::from_static(OPENAI_BETA_HEADER),
        HeaderValue::from_static(RESPONSES_WEBSOCKETS_BETA),
    );
    if let Some(routing_hint) = super::responses::codex_routing_hint(body) {
        headers.insert(
            HeaderName::from_static("x-codex-routing-hint"),
            HeaderValue::from_str(&routing_hint)
                .map_err(invalid_header_error("x-codex-routing-hint"))?,
        );
    }
    if let Some(turn_metadata) =
        super::responses::codex_turn_metadata(body).filter(|v| v.len() <= 4096)
    {
        headers.insert(
            HeaderName::from_static("x-codex-turn-metadata"),
            HeaderValue::from_str(turn_metadata)
                .map_err(invalid_header_error("x-codex-turn-metadata"))?,
        );
    }

    if let Some(account_id) = token.account_id.as_deref() {
        headers.insert(
            HeaderName::from_static("chatgpt-account-id"),
            HeaderValue::from_str(account_id)
                .map_err(invalid_header_error("chatgpt-account-id"))?,
        );
    }

    for (name, value) in &provider.runtime.request.extra_headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            ChatGptWebSocketStartError::new(
                ProviderError::InvalidRequest(format!(
                    "invalid provider runtime header {name}: {error}"
                )),
                false,
            )
        })?;
        let header_value = HeaderValue::from_str(value).map_err(|error| {
            ChatGptWebSocketStartError::new(
                ProviderError::InvalidRequest(format!(
                    "invalid provider runtime header {name}: {error}"
                )),
                false,
            )
        })?;
        headers.insert(header_name, header_value);
    }

    Ok(headers)
}

fn invalid_header_error(
    name: &'static str,
) -> impl FnOnce(reqwest::header::InvalidHeaderValue) -> ChatGptWebSocketStartError {
    move |error| {
        ChatGptWebSocketStartError::new(
            ProviderError::InvalidRequest(format!(
                "invalid ChatGPT websocket header {name}: {error}"
            )),
            false,
        )
    }
}

async fn connect_websocket(
    provider: &ChatGptProvider,
    url: Url,
    headers: HeaderMap,
) -> Result<ChatGptWsConnection, ChatGptWebSocketStartError> {
    let mut request = url.as_str().into_client_request().map_err(|error| {
        ChatGptWebSocketStartError::new(
            ProviderError::InvalidRequest(format!(
                "failed to build ChatGPT websocket request: {error}"
            )),
            false,
        )
    })?;
    request.headers_mut().extend(headers);
    provider
        .routing_cookies
        .websocket_request_headers(&url, request.headers_mut());
    let connector = websocket_tls_connector(&provider.extra_ca_certs)?;
    let resolved_proxy = resolve_websocket_proxy(provider.proxy.as_deref(), &url)?;
    let proxy_source = resolved_proxy.source;
    let proxy_enabled = resolved_proxy.url.is_some();
    let connect_timeout = websocket_connect_timeout(provider);
    let map_connect_error = |error| {
        if let WsError::Http(response) = &error {
            provider
                .routing_cookies
                .store_websocket_response(&url, response.headers());
        }
        map_websocket_connect_error(error)
    };

    let (stream, response) = tokio::time::timeout(connect_timeout, async {
        if let Some(proxy) = resolved_proxy.url.as_deref() {
            let socket = connect_proxy_tunnel(proxy, &url, connect_timeout).await?;
            client_async_tls_with_config(request, socket, None, connector)
                .await
                .map_err(map_connect_error)
        } else {
            connect_async_tls_with_config(request, None, false, connector)
                .await
                .map_err(map_connect_error)
        }
    })
    .await
    .map_err(|_| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::Timeout,
            true,
            ChatGptWebSocketPhase::Connect,
        )
    })??;

    provider
        .routing_cookies
        .store_websocket_response(&url, response.headers());
    info!(
        transport = "websocket",
        status = response.status().as_u16(),
        endpoint = %url,
        proxy = proxy_enabled,
        proxy_source = proxy_source.as_str(),
        extra_ca_certs = provider.extra_ca_certs.len(),
        "ChatGPT websocket connected"
    );
    Ok(ChatGptWsConnection {
        stream,
        max_message_bytes: websocket_max_message_bytes(response.headers()),
    })
}

fn websocket_max_message_bytes(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(CHATGPT_WEBSOCKET_MAX_MESSAGE_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| *limit > 0)
}

fn resolve_websocket_proxy(
    provider_proxy: Option<&str>,
    target_url: &Url,
) -> Result<ResolvedChatGptWebSocketProxy, ChatGptWebSocketStartError> {
    if let Some(proxy) = provider_proxy
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        validate_websocket_proxy_url(proxy)?;
        return Ok(ResolvedChatGptWebSocketProxy {
            url: Some(proxy.to_string()),
            source: ChatGptWebSocketProxySource::Provider,
        });
    }

    if no_proxy_matches(target_url)? {
        return Ok(ResolvedChatGptWebSocketProxy {
            url: None,
            source: ChatGptWebSocketProxySource::None,
        });
    }

    for key in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        if let Some(proxy) = proxy_variable(key)
            .and_then(|value| value.into_string().ok())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            validate_websocket_proxy_url(&proxy)?;
            return Ok(ResolvedChatGptWebSocketProxy {
                url: Some(proxy),
                source: ChatGptWebSocketProxySource::Env,
            });
        }
    }

    Ok(ResolvedChatGptWebSocketProxy {
        url: None,
        source: ChatGptWebSocketProxySource::None,
    })
}

fn validate_websocket_proxy_url(proxy: &str) -> Result<(), ChatGptWebSocketStartError> {
    let proxy_url = Url::parse(proxy).map_err(|error| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::InvalidRequest(format!("invalid ChatGPT websocket proxy URL: {error}")),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        )
    })?;
    if proxy_url.scheme() != "http" {
        return Err(ChatGptWebSocketStartError::with_phase(
            ProviderError::InvalidRequest(
                "ChatGPT websocket transport currently supports HTTP proxy URLs only".to_string(),
            ),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        ));
    }
    if proxy_url.host_str().is_none() {
        return Err(ChatGptWebSocketStartError::with_phase(
            ProviderError::InvalidRequest(
                "ChatGPT websocket proxy URL is missing host".to_string(),
            ),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        ));
    }
    if proxy_url.port_or_known_default().is_none() {
        return Err(ChatGptWebSocketStartError::with_phase(
            ProviderError::InvalidRequest(
                "ChatGPT websocket proxy URL is missing port".to_string(),
            ),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        ));
    }
    Ok(())
}

// Environment-based proxy tests run concurrently with loopback traffic.
// Keep their injected proxy local to the test task.
#[cfg(test)]
tokio::task_local! {
    pub(super) static PROXY_FIXTURE:String;
}

fn proxy_variable(key: &str) -> Option<std::ffi::OsString> {
    #[cfg(test)]
    if let Ok(value) = PROXY_FIXTURE.try_with(|url| match key {
        "HTTPS_PROXY" => Some(std::ffi::OsString::from(url)),
        "NO_PROXY" => Some(std::ffi::OsString::from("127.0.0.1,localhost")),
        _ => None,
    }) {
        return value;
    }
    env::var_os(key)
}

fn no_proxy_matches(target_url: &Url) -> Result<bool, ChatGptWebSocketStartError> {
    let Some(raw_no_proxy) = proxy_variable("NO_PROXY").or_else(|| proxy_variable("no_proxy"))
    else {
        return Ok(false);
    };
    let Some(no_proxy) = raw_no_proxy.to_str() else {
        return Ok(false);
    };
    let target_host = target_url.host_str().ok_or_else(|| {
        ChatGptWebSocketStartError::new(
            ProviderError::InvalidRequest(
                "ChatGPT websocket target URL is missing host".to_string(),
            ),
            false,
        )
    })?;
    let target_port = target_url.port_or_known_default();
    let normalized_host = target_host
        .trim_matches('[')
        .trim_matches(']')
        .to_ascii_lowercase();

    Ok(no_proxy
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| no_proxy_entry_matches(entry, &normalized_host, target_port)))
}

fn no_proxy_entry_matches(entry: &str, target_host: &str, target_port: Option<u16>) -> bool {
    if entry == "*" {
        return true;
    }

    let normalized_entry = entry.to_ascii_lowercase();
    if let Some((entry_host, entry_port)) = parse_no_proxy_host_port(&normalized_entry)
        && Some(entry_port) == target_port
        && entry_host == target_host
    {
        return true;
    }

    if let Some(domain) = normalized_entry.strip_prefix('.') {
        return target_host == domain || target_host.ends_with(&format!(".{domain}"));
    }

    normalized_entry == target_host
}

fn parse_no_proxy_host_port(entry: &str) -> Option<(&str, u16)> {
    let (host, port) = entry.rsplit_once(':')?;
    if host.is_empty() || host.contains(':') {
        return None;
    }
    Some((host, port.parse().ok()?))
}

fn websocket_tls_connector(
    extra_ca_certs: &[String],
) -> Result<Option<Connector>, ChatGptWebSocketStartError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    for path in extra_ca_certs {
        let pem = fs::read(path).map_err(|error| {
            ChatGptWebSocketStartError::new(
                ProviderError::Network(format!("failed to read extra CA cert {path}: {error}")),
                false,
            )
        })?;
        let certs = rustls_pemfile::certs(&mut pem.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                ChatGptWebSocketStartError::new(
                    ProviderError::Network(format!(
                        "failed to parse extra CA cert {path}: {error}"
                    )),
                    false,
                )
            })?;
        let (valid, _invalid) = roots.add_parsable_certificates(certs);
        if valid == 0 {
            return Err(ChatGptWebSocketStartError::new(
                ProviderError::Network(format!(
                    "extra CA cert {path} did not contain valid certificates"
                )),
                false,
            ));
        }
    }

    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Some(Connector::Rustls(Arc::new(config))))
}

async fn connect_proxy_tunnel(
    proxy: &str,
    target_url: &Url,
    connect_timeout: Duration,
) -> Result<TcpStream, ChatGptWebSocketStartError> {
    let proxy_url = Url::parse(proxy).map_err(|error| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::InvalidRequest(format!("invalid ChatGPT websocket proxy URL: {error}")),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        )
    })?;
    if proxy_url.scheme() != "http" {
        return Err(ChatGptWebSocketStartError::with_phase(
            ProviderError::InvalidRequest(
                "ChatGPT websocket transport currently supports HTTP proxy URLs only".to_string(),
            ),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        ));
    }

    let proxy_host = proxy_url.host_str().ok_or_else(|| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::InvalidRequest(
                "ChatGPT websocket proxy URL is missing host".to_string(),
            ),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        )
    })?;
    let proxy_port = proxy_url.port_or_known_default().ok_or_else(|| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::InvalidRequest(
                "ChatGPT websocket proxy URL is missing port".to_string(),
            ),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        )
    })?;
    let target_host = target_url.host_str().ok_or_else(|| {
        ChatGptWebSocketStartError::new(
            ProviderError::InvalidRequest(
                "ChatGPT websocket target URL is missing host".to_string(),
            ),
            false,
        )
    })?;
    let target_port = target_url.port_or_known_default().ok_or_else(|| {
        ChatGptWebSocketStartError::new(
            ProviderError::InvalidRequest(
                "ChatGPT websocket target URL is missing port".to_string(),
            ),
            false,
        )
    })?;
    let target_authority = format!("{target_host}:{target_port}");
    let mut socket = tokio::time::timeout(
        connect_timeout,
        TcpStream::connect((proxy_host, proxy_port)),
    )
    .await
    .map_err(|_| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::Timeout,
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        )
    })?
    .map_err(|error| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::Network(format!(
                "failed to connect ChatGPT websocket proxy: {error}"
            )),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        )
    })?;

    let mut request =
        format!("CONNECT {target_authority} HTTP/1.1\r\nHost: {target_authority}\r\n");
    if !proxy_url.username().is_empty() {
        let credentials = format!(
            "{}:{}",
            proxy_url.username(),
            proxy_url.password().unwrap_or_default()
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
        request.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    request.push_str("Proxy-Connection: Keep-Alive\r\n\r\n");

    tokio::time::timeout(connect_timeout, socket.write_all(request.as_bytes()))
        .await
        .map_err(|_| {
            ChatGptWebSocketStartError::with_phase(
                ProviderError::Timeout,
                true,
                ChatGptWebSocketPhase::ProxyConnect,
            )
        })?
        .map_err(|error| {
            ChatGptWebSocketStartError::with_phase(
                ProviderError::Network(format!(
                    "failed to write ChatGPT websocket proxy CONNECT: {error}"
                )),
                true,
                ChatGptWebSocketPhase::ProxyConnect,
            )
        })?;

    let response = read_proxy_connect_response(&mut socket, connect_timeout).await?;
    let status = parse_proxy_connect_status(&response).ok_or_else(|| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::Network("invalid ChatGPT websocket proxy CONNECT response".to_string()),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        )
    })?;
    if !(200..300).contains(&status) {
        return Err(ChatGptWebSocketStartError::with_phase(
            ProviderError::Network(format!(
                "ChatGPT websocket proxy CONNECT failed with HTTP {status}"
            )),
            true,
            ChatGptWebSocketPhase::ProxyConnect,
        ));
    }

    Ok(socket)
}

async fn read_proxy_connect_response(
    socket: &mut TcpStream,
    connect_timeout: Duration,
) -> Result<Vec<u8>, ChatGptWebSocketStartError> {
    let mut response = Vec::new();
    let mut buffer = [0_u8; 512];
    loop {
        let read = tokio::time::timeout(connect_timeout, socket.read(&mut buffer))
            .await
            .map_err(|_| {
                ChatGptWebSocketStartError::with_phase(
                    ProviderError::Timeout,
                    true,
                    ChatGptWebSocketPhase::ProxyConnect,
                )
            })?
            .map_err(|error| {
                ChatGptWebSocketStartError::with_phase(
                    ProviderError::Network(format!(
                        "failed to read ChatGPT websocket proxy CONNECT response: {error}"
                    )),
                    true,
                    ChatGptWebSocketPhase::ProxyConnect,
                )
            })?;
        if read == 0 {
            break;
        }
        response.extend_from_slice(&buffer[..read]);
        if response.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if response.len() > 16 * 1024 {
            return Err(ChatGptWebSocketStartError::with_phase(
                ProviderError::Network(
                    "ChatGPT websocket proxy CONNECT response too large".to_string(),
                ),
                true,
                ChatGptWebSocketPhase::ProxyConnect,
            ));
        }
    }
    Ok(response)
}

fn parse_proxy_connect_status(response: &[u8]) -> Option<u16> {
    let text = std::str::from_utf8(response).ok()?;
    let line = text.lines().next()?;
    let mut parts = line.split_whitespace();
    let _http_version = parts.next()?;
    parts.next()?.parse().ok()
}

fn map_websocket_connect_error(error: WsError) -> ChatGptWebSocketStartError {
    match error {
        WsError::Http(response) => {
            let status = StatusCode::from_u16(response.status().as_u16())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let headers = response.headers().clone();
            let body = response
                .body()
                .as_ref()
                .and_then(|bytes| String::from_utf8(bytes.clone()).ok())
                .unwrap_or_default();
            let fallback_allowed = websocket_http_fallback_allowed(status, &body);
            ChatGptWebSocketStartError::with_phase(
                map_chatgpt_error_status_body_with_headers(status, &headers, body),
                fallback_allowed,
                ChatGptWebSocketPhase::Connect,
            )
        }
        other => ChatGptWebSocketStartError::with_phase(
            ProviderError::Network(format!("ChatGPT websocket connect failed: {other}")),
            true,
            ChatGptWebSocketPhase::Connect,
        ),
    }
}

fn response_create_request_text(
    mut body: Value,
    use_responses_lite: bool,
) -> Result<String, ChatGptWebSocketStartError> {
    let object = body.as_object_mut().ok_or_else(|| {
        ChatGptWebSocketStartError::new(
            ProviderError::InvalidRequest(
                "ChatGPT websocket request body must be an object".to_string(),
            ),
            false,
        )
    })?;
    object.insert(
        "type".to_string(),
        Value::String("response.create".to_string()),
    );
    if use_responses_lite {
        let client_metadata = object
            .entry("client_metadata")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(client_metadata) = client_metadata.as_object_mut() {
            client_metadata.insert(
                WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY.to_string(),
                Value::String("true".to_string()),
            );
        }
    }
    serde_json::to_string(&body).map_err(|error| {
        ChatGptWebSocketStartError::new(
            ProviderError::InvalidRequest(format!(
                "failed to encode ChatGPT websocket request: {error}"
            )),
            false,
        )
    })
}

async fn send_websocket_request(
    connection: &mut ChatGptWsConnection,
    request_text: String,
    idle_timeout: Duration,
    phase: &mut ChatGptWebSocketPhase,
) -> Result<Vec<Value>, ChatGptWebSocketStartError> {
    let send_error =
        |error| ChatGptWebSocketStartError::with_phase(error, true, ChatGptWebSocketPhase::Send);
    if let Some(limit) = connection.max_message_bytes
        && request_text.len() > limit
    {
        return Err(send_error(ProviderError::RequestTooLarge(format!(
            "ChatGPT websocket request has {} bytes and exceeds the peer's {limit}-byte message limit",
            request_text.len(),
        ))));
    }
    tokio::time::timeout(idle_timeout, async {
        let (mut writer, mut reader) = (&mut connection.stream).split();
        let upload = send_websocket_text(&mut writer, request_text);
        tokio::pin!(upload);
        let mut early_events = Vec::new();
        let mut buffered_bytes = 0;
        let mut write_failure = None;
        // A peer may stop reading mid-frame to reject the upload. Give writes
        // priority, and after a broken pipe inspect only immediately ready replies.
        for _ in 0..CHATGPT_WEBSOCKET_STARTUP_MAX_EVENTS {
            let incoming = if write_failure.is_some() {
                reader.next().now_or_never().flatten()
            } else {
                tokio::select! {
                    biased;
                    result = &mut upload => match result {
                        Ok(()) => return Ok(early_events),
                        Err(error) => {
                            write_failure = Some(error);
                            continue;
                        }
                    },
                    incoming = reader.next() => incoming,
                }
            };
            let Some(Ok(message)) = incoming else {
                break;
            };
            match message {
                Message::Text(text) => {
                    let event = parse_text_event(&text, true)?;
                    if event["type"] == "response.failed"
                        && let Some(error) = crate::responses::responses_error_event(&event)
                    {
                        return Err(ChatGptWebSocketStartError::new(error, false));
                    }
                    let started = websocket_event_can_emit_downstream_sse(&event);
                    buffered_bytes += text.len();
                    early_events.push(event);
                    if started {
                        *phase = ChatGptWebSocketPhase::AfterFirstEvent;
                        break;
                    }
                    if buffered_bytes >= CHATGPT_WEBSOCKET_STARTUP_MAX_BYTES {
                        break;
                    }
                }
                Message::Close(frame) => {
                    return Err(websocket_close_error(frame, early_events.is_empty()));
                }
                Message::Binary(_) => return Err(unexpected_binary_event()),
                // tungstenite queues the pong and flushes it on the next read or write.
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
        let result = match write_failure {
            Some(error) => Err(error),
            None => upload.await,
        };
        result.map_err(|error| {
            let mut failure = send_error(ProviderError::Network(format!(
                "failed to send ChatGPT websocket request: {error}"
            )));
            failure.fallback_allowed = early_events.is_empty();
            failure
        })?;
        Ok(early_events)
    })
    .await
    .map_err(|_| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::Timeout,
            *phase != ChatGptWebSocketPhase::AfterFirstEvent,
            *phase,
        )
    })?
}

async fn send_websocket_text(
    stream: &mut (impl Sink<Message, Error = WsError> + Unpin),
    request_text: String,
) -> Result<(), WsError> {
    if request_text.len() <= CHATGPT_WEBSOCKET_SEND_FRAME_BYTES {
        return stream.send(Message::Text(request_text.into())).await;
    }
    let bytes = Bytes::from(request_text);
    for start in (0..bytes.len()).step_by(CHATGPT_WEBSOCKET_SEND_FRAME_BYTES) {
        let end = (start + CHATGPT_WEBSOCKET_SEND_FRAME_BYTES).min(bytes.len());
        let opcode = if start == 0 {
            Data::Text
        } else {
            Data::Continue
        };
        let frame = Frame::message(
            bytes.slice(start..end),
            OpCode::Data(opcode),
            end == bytes.len(),
        );
        stream.feed(Message::Frame(frame)).await?;
    }
    stream.flush().await
}

async fn read_next_json_event(
    stream: &mut ChatGptWsStream,
    idle_timeout: Duration,
    before_first_event: bool,
) -> Result<Value, ChatGptWebSocketStartError> {
    loop {
        let message = tokio::time::timeout(idle_timeout, stream.next())
            .await
            .map_err(|_| {
                ChatGptWebSocketStartError::with_phase(
                    ProviderError::Timeout,
                    before_first_event,
                    websocket_read_phase(before_first_event),
                )
            })?;
        let message = match message {
            Some(Ok(message)) => message,
            Some(Err(error)) => {
                let error =
                    ProviderError::Network(format!("ChatGPT websocket read failed: {error}"));
                return Err(ChatGptWebSocketStartError::with_phase(
                    error,
                    before_first_event,
                    websocket_read_phase(before_first_event),
                ));
            }
            None => {
                let error = ProviderError::Network(
                    "ChatGPT websocket closed before response.completed".to_string(),
                );
                return Err(ChatGptWebSocketStartError::with_phase(
                    error,
                    before_first_event,
                    websocket_read_phase(before_first_event),
                ));
            }
        };

        match message {
            Message::Text(text) => return parse_text_event(&text, before_first_event),
            Message::Binary(_) => return Err(unexpected_binary_event()),
            Message::Close(frame) => return Err(websocket_close_error(frame, before_first_event)),
            Message::Ping(payload) => {
                stream.send(Message::Pong(payload)).await.map_err(|error| {
                    ChatGptWebSocketStartError::with_phase(
                        ProviderError::Network(format!(
                            "failed to send ChatGPT websocket pong: {error}"
                        )),
                        before_first_event,
                        websocket_read_phase(before_first_event),
                    )
                })?;
            }
            Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

fn unexpected_binary_event() -> ChatGptWebSocketStartError {
    ChatGptWebSocketStartError::new(
        ProviderError::UpstreamError {
            status: 200,
            body: "unexpected binary ChatGPT websocket event".to_string(),
        },
        false,
    )
}

fn websocket_close_error(
    frame: Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>,
    before_first_event: bool,
) -> ChatGptWebSocketStartError {
    let error = if frame
        .as_ref()
        .is_some_and(|frame| frame.code == CloseCode::Size)
    {
        ProviderError::RequestTooLarge(
            "ChatGPT websocket peer rejected the message size (1009)".into(),
        )
    } else {
        let reason = frame
            .as_ref()
            .map(|frame| frame.reason.as_str())
            .filter(|reason| !reason.is_empty())
            .unwrap_or("no close reason");
        ProviderError::Network(format!(
            "ChatGPT websocket closed before response.completed: {reason}"
        ))
    };
    ChatGptWebSocketStartError::with_phase(
        error,
        before_first_event,
        websocket_read_phase(before_first_event),
    )
}

fn websocket_read_phase(before_first_event: bool) -> ChatGptWebSocketPhase {
    if before_first_event {
        ChatGptWebSocketPhase::FirstEvent
    } else {
        ChatGptWebSocketPhase::AfterFirstEvent
    }
}

fn parse_text_event(
    text: &str,
    before_first_event: bool,
) -> Result<Value, ChatGptWebSocketStartError> {
    let value = serde_json::from_str::<Value>(text).map_err(|error| {
        ChatGptWebSocketStartError::with_phase(
            ProviderError::UpstreamError {
                status: 200,
                body: format!("invalid ChatGPT websocket event JSON: {error}"),
            },
            false,
            ChatGptWebSocketPhase::Protocol,
        )
    })?;

    if value.get("type").and_then(|value| value.as_str()) == Some("error") {
        return Err(ChatGptWebSocketStartError::with_phase(
            map_wrapped_websocket_error_event(&value, text),
            false,
            ChatGptWebSocketPhase::Protocol,
        ));
    }

    if before_first_event {
        info!(
            transport = "websocket",
            event_type = value
                .get("type")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown"),
            "ChatGPT websocket first upstream event received"
        );
    }

    Ok(value)
}

fn websocket_event_can_emit_downstream_sse(value: &Value) -> bool {
    value
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|event_type| event_type.starts_with("response."))
}

fn continuation_error_allows_sse_fallback(
    continuation: &ContinuationAttempt,
    error: &ProviderError,
) -> bool {
    continuation.used && provider_error_is_previous_response_not_found(error)
}

pub(super) fn provider_error_is_previous_response_not_found(error: &ProviderError) -> bool {
    if error
        .upstream_metadata()
        .and_then(|metadata| metadata.body_preview.as_deref())
        .and_then(|body| serde_json::from_str::<Value>(body).ok())
        .is_some_and(|value| {
            value.pointer("/error/code").and_then(Value::as_str)
                == Some(PREVIOUS_RESPONSE_NOT_FOUND_CODE)
        })
    {
        return true;
    }

    let message = error
        .upstream_metadata()
        .and_then(|metadata| metadata.message.as_deref())
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string());
    let lower = message.to_ascii_lowercase();
    lower.contains("previous response") && lower.contains("not found")
}

fn websocket_http_fallback_allowed(status: StatusCode, body: &str) -> bool {
    if matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::TOO_MANY_REQUESTS
    ) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    !lower.contains("usage_limit") && !lower.contains("rate_limit")
}

fn map_wrapped_websocket_error_event(value: &Value, original_text: &str) -> ProviderError {
    let explicit_status = responses_error_status(value);
    let status = explicit_status.unwrap_or(200);
    let error = value.get("error").unwrap_or(value);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(original_text);
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let headers = responses_error_headers(value, error);
    let metadata =
        upstream_error_metadata_from_parts(status, &headers, original_text, message.to_string());
    // The ChatGPT adapter keeps its existing context-overflow message and downstream status.
    if code != "context_length_exceeded"
        && let Some(error) = terminal_responses_error(code, explicit_status, message)
    {
        return error.with_upstream_metadata(metadata);
    }
    if code == WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE || code == "server_is_overloaded" {
        return ProviderError::Overloaded {
            message: message.into(),
            retry_after: metadata.retry_after,
        }
        .with_upstream_metadata(metadata);
    }
    if code == "policy_capacity_unavailable" {
        return ProviderError::PolicyCapacityUnavailable {
            message: message.into(),
            retry_after: metadata.retry_after,
        }
        .with_upstream_metadata(metadata);
    }
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    map_chatgpt_error_status_body_with_headers(status, &headers, original_text.to_string())
}

fn is_terminal_response_event(value: &Value) -> bool {
    matches!(
        value.get("type").and_then(|value| value.as_str()),
        Some("response.completed" | "response.incomplete" | "response.failed")
    )
}

fn websocket_idle_timeout(provider: &ChatGptProvider) -> Duration {
    provider
        .runtime
        .request
        .stream_idle_timeout_seconds
        .map(Duration::from_secs)
        .unwrap_or(CHATGPT_WEBSOCKET_IDLE_TIMEOUT)
}

fn websocket_connect_timeout(provider: &ChatGptProvider) -> Duration {
    websocket_connect_timeout_for_runtime(&provider.runtime)
}

fn websocket_connect_timeout_for_runtime(
    runtime: &aisub2api_config::settings::ProviderRuntimeConfig,
) -> Duration {
    runtime
        .request
        .attempt_timeout_seconds
        .map(Duration::from_secs)
        .unwrap_or(CHATGPT_WEBSOCKET_CONNECT_TIMEOUT)
}

async fn close_or_release_websocket(mut stream: ChatGptWsStream) {
    let _ = tokio::time::timeout(Duration::from_secs(1), stream.close(None)).await;
}

fn response_consumer_dropped_error() -> ProviderError {
    ProviderError::Network("ChatGPT websocket response consumer dropped".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aisub2api_config::settings::{ProviderRequestConfig, ProviderRuntimeConfig};
    use serde_json::json;

    #[tokio::test]
    async fn blocked_upload_honors_peer_rejections_before_the_write_timeout() {
        use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};

        for (prelude, size_close) in [(false, true), (true, true), (false, false)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (mut socket, _) = listener.accept().await.unwrap();
            let server = tokio::spawn(async move {
                // Consume only the frame header and leave the upload blocked.
                let mut header = [0; 14];
                socket.read_exact(&mut header).await.unwrap();
                let mut peer = WebSocketStream::from_raw_socket(socket, Role::Server, None).await;
                peer.send(Message::Ping(Bytes::new())).await.unwrap();
                if prelude {
                    peer.send(Message::Text(r#"{"type":"codex.rate_limits"}"#.into()))
                        .await
                        .unwrap();
                }
                if size_close {
                    peer.close(Some(CloseFrame {
                        code: CloseCode::Size,
                        reason: "limit".into(),
                    }))
                    .await
                    .unwrap();
                } else {
                    peer.send(Message::Text(
                        r#"{"type":"error","status":429,"error":{"code":"rate_limit_exceeded"}}"#
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
                peer
            });
            let mut connection = ChatGptWsConnection {
                stream: WebSocketStream::from_raw_socket(
                    MaybeTlsStream::Plain(client),
                    Role::Client,
                    None,
                )
                .await,
                max_message_bytes: None,
            };
            let error = send_websocket_request(
                &mut connection,
                "a".repeat(12 * CHATGPT_WEBSOCKET_SEND_FRAME_BYTES),
                Duration::from_secs(3),
                &mut ChatGptWebSocketPhase::Send,
            )
            .await
            .unwrap_err();
            assert_eq!(error.fallback_allowed, size_close && !prelude);
            if size_close {
                assert!(error.message_too_large(), "{error:?}");
            } else {
                assert_eq!(error.error.upstream_metadata().unwrap().status, 429);
            }
            drop(server.await.unwrap());
        }
    }

    #[tokio::test]
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite handshake callbacks use its HTTP error response"
    )]
    async fn websocket_frames_reassemble_utf8_and_respect_the_peer_message_limit() {
        use tokio_tungstenite::accept_hdr_async_with_config;
        use tokio_tungstenite::tungstenite::{
            handshake::server::{Request, Response},
            protocol::WebSocketConfig,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "ws://{}/responses",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let provider = super::super::tests::test_chatgpt_provider(url.to_string()).await;
        let request = format!("{}界", "a".repeat(CHATGPT_WEBSOCKET_SEND_FRAME_BYTES - 1));
        let expected = request.clone();
        let limit = request.len();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut websocket = accept_hdr_async_with_config(
                socket,
                move |_: &Request, mut response: Response| {
                    response.headers_mut().insert(
                        CHATGPT_WEBSOCKET_MAX_MESSAGE_HEADER,
                        HeaderValue::from(limit),
                    );
                    Ok(response)
                },
                Some(
                    WebSocketConfig::default()
                        .max_frame_size(Some(CHATGPT_WEBSOCKET_SEND_FRAME_BYTES)),
                ),
            )
            .await
            .unwrap();
            let message = websocket.next().await.unwrap().unwrap();
            assert_eq!(message.into_text().unwrap().as_str(), expected);
        });

        let mut connection = connect_websocket(&provider, url, HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(connection.max_message_bytes, Some(limit));
        let oversized = send_websocket_request(
            &mut connection,
            format!("{request}a"),
            Duration::from_secs(2),
            &mut ChatGptWebSocketPhase::Send,
        )
        .await;
        assert!(oversized.unwrap_err().message_too_large());
        send_websocket_request(
            &mut connection,
            request,
            Duration::from_secs(2),
            &mut ChatGptWebSocketPhase::Send,
        )
        .await
        .unwrap();
        server.await.unwrap();
    }

    #[test]
    fn websocket_message_limit_ignores_missing_and_invalid_advertisements() {
        let mut headers = HeaderMap::new();
        assert_eq!(websocket_max_message_bytes(&headers), None);
        for value in ["", "0", "-1", "1MiB", "99999999999999999999999"] {
            headers.insert(
                CHATGPT_WEBSOCKET_MAX_MESSAGE_HEADER,
                HeaderValue::from_static(value),
            );
            assert_eq!(websocket_max_message_bytes(&headers), None);
        }
    }

    #[test]
    fn websocket_connection_limit_preserves_retry_after() {
        let value = json!({"type":"error", "status":429, "error":{"code":"websocket_connection_limit_reached", "message":"too many sockets"}, "headers":{"retry-after-ms":90500, "x-request-id":"req-ws"}});
        let error = map_wrapped_websocket_error_event(&value, &value.to_string());
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::Overloaded {
                retry_after: Some(91),
                ..
            }
        ));
        assert_eq!(
            error.upstream_metadata().unwrap().request_id.as_deref(),
            Some("req-ws")
        );
    }

    #[test]
    fn websocket_terminal_provider_codes_match_http_and_sse() {
        let policy = json!({
            "type":"error",
            "status":503,
            "error":{"code":"policy_capacity_unavailable","message":"policy route unavailable"},
            "headers":{"retry-after":"30"}
        });
        let error = map_wrapped_websocket_error_event(&policy, &policy.to_string());
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::PolicyCapacityUnavailable {
                retry_after: Some(30),
                ..
            }
        ));

        let missing_model = json!({
            "type":"error",
            "status":403,
            "error":{"code":"model_not_found","message":"unknown model"}
        });
        let error = map_wrapped_websocket_error_event(&missing_model, &missing_model.to_string());
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::ModelNotFound(message) if message == "unknown model"
        ));

        let context_error = json!({"type":"error", "status_code":503, "error":{
            "code":"context_length_exceeded", "message":"temporarily unavailable", "headers":{"Retry-After":2}
        }});
        let error = map_wrapped_websocket_error_event(&context_error, &context_error.to_string());
        assert!(matches!(
            error.without_upstream_metadata(),
            ProviderError::Overloaded {
                retry_after: Some(2),
                ..
            }
        ));
    }

    #[test]
    fn websocket_connect_timeout_uses_runtime_attempt_timeout_override() {
        let default_runtime = ProviderRuntimeConfig::default();
        assert_eq!(
            websocket_connect_timeout_for_runtime(&default_runtime),
            CHATGPT_WEBSOCKET_CONNECT_TIMEOUT
        );

        let runtime = ProviderRuntimeConfig {
            request: ProviderRequestConfig {
                attempt_timeout_seconds: Some(45),
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(
            websocket_connect_timeout_for_runtime(&runtime),
            Duration::from_secs(45)
        );
    }

    #[test]
    fn response_create_request_text_wraps_body_with_type() {
        let text = response_create_request_text(
            json!({
                "model": "gpt-5.3-codex",
                "input": [],
                "stream": true
            }),
            false,
        )
        .expect("request text");
        let value: Value = serde_json::from_str(&text).unwrap();

        assert_eq!(value["type"], "response.create");
        assert_eq!(value["model"], "gpt-5.3-codex");
        assert_eq!(value["stream"], true);
    }

    #[test]
    fn response_create_request_text_adds_responses_lite_metadata_when_enabled() {
        let text = response_create_request_text(
            json!({
                "model": "gpt-5.5",
                "input": [],
                "stream": true
            }),
            true,
        )
        .expect("request text");
        let value: Value = serde_json::from_str(&text).unwrap();

        assert_eq!(value["type"], "response.create");
        assert_eq!(
            value["client_metadata"][WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY],
            "true"
        );
    }

    #[test]
    fn response_create_request_text_preserves_existing_client_metadata() {
        let text = response_create_request_text(
            json!({
                "model": "gpt-5.5",
                "input": [],
                "client_metadata": {"x-codex-window-id": "window-1"}
            }),
            true,
        )
        .expect("request text");
        let value: Value = serde_json::from_str(&text).unwrap();

        assert_eq!(value["client_metadata"]["x-codex-window-id"], "window-1");
        assert_eq!(
            value["client_metadata"][WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY],
            "true"
        );
    }

    #[test]
    fn continuation_canonical_body_ignores_transport_only_fields() {
        let first = canonical_request_body(&json!({
            "type": "response.create",
            "generate": false,
            "previous_response_id": "resp-1",
            "input": [{"role": "user", "content": "hi"}],
            "model": "gpt-5.3-codex",
            "text": {"verbosity": "high"},
            "tools": [{"name": "Read", "type": "function"}],
            "client_metadata": {"turn_id": "turn-1"},
            "stream_options": {"reasoning_summary_delivery": "sequential_cutoff"}
        }));
        let second = canonical_request_body(&json!({
            "tools": [{"type": "function", "name": "Read"}],
            "text": {"verbosity": "high"},
            "model": "gpt-5.3-codex",
            "client_metadata": {"turn_id": "turn-2"},
            "stream_options": {"reasoning_summary_delivery": "sequential_cutoff"},
            "input": [{"role": "user", "content": "different"}]
        }));
        let changed = canonical_request_body(&json!({
            "model": "gpt-5.3-codex",
            "text": {"verbosity": "low"},
            "tools": [{"name": "Read", "type": "function"}],
            "input": [{"role": "user", "content": "hi"}]
        }));

        assert_eq!(first, second);
        assert_ne!(first, changed);
        assert_eq!(
            continuation_body_mismatch_fields(&first, &changed),
            ["client_metadata", "stream_options", "text"]
        );
    }

    #[test]
    fn continuation_mismatch_diagnostics_are_bounded_and_only_name_fields() {
        let cached = json!({"instructions":"private prompt", "tools":[{"name":"private-tool"}]});
        let current = json!({"instructions":"new private prompt", "reasoning":{"effort":"high"}});
        assert_eq!(
            continuation_body_mismatch_fields(&cached, &current),
            ["instructions", "reasoning", "tools"]
        );
        let mut changed = Map::new();
        for index in 0..30 {
            changed.insert(format!("field-{index:02}"), json!("private value"));
        }
        assert_eq!(
            continuation_body_mismatch_fields(&json!({}), &Value::Object(changed)).len(),
            16
        );
        let long_key = "模".repeat(80);
        let changed = Value::Object(Map::from_iter([(long_key, json!("private value"))]));
        let names = continuation_body_mismatch_fields(&json!({}), &changed);
        assert_eq!(names[0].chars().count(), 64);
    }

    #[test]
    fn continuation_extracts_supported_assistant_output_prefix_items() {
        let event = json!({
            "type": "response.completed",
            "response": {
                "id": "resp-1",
                "status": "completed",
                "output": [
                    {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "hello"}]
                    },
                    {
                        "type": "function_call",
                        "call_id": "call-1",
                        "name": "Read",
                        "arguments": "{\"file\":\"a\"}"
                    },
                    {
                        "type": "custom_tool_call",
                        "call_id": "call-2",
                        "name": "Bash",
                        "input": "git status --short"
                    }
                ]
            }
        });

        let items = terminal_assistant_output_items(&event).expect("supported output items");
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], json!({"role": "assistant", "content": "hello"}));
        assert_eq!(
            items[1],
            json!({
                "type": "function_call",
                "call_id": "call-1",
                "name": "Read",
                "arguments": "{\"file\":\"a\"}"
            })
        );
        assert_eq!(
            items[2],
            json!({
                "type": "custom_tool_call",
                "call_id": "call-2",
                "name": "Bash",
                "input": "git status --short"
            })
        );
    }

    #[test]
    fn missing_output_cannot_seed_a_continuation() {
        let event = json!({
            "type": "response.completed",
            "response": {
                "id": "resp-1",
                "status": "completed"
            }
        });

        assert!(terminal_assistant_output_items(&event).is_none());
    }

    #[test]
    fn continuation_requires_all_output_items_including_reasoning() {
        let prev = json!({"role":"user","content":"first"});
        let answer = json!({"role":"assistant","content":"original"});
        let next = json!({"role":"user","content":"next"});
        let reasoning = json!({"type":"reasoning","encrypted_content":"opaque"});
        let mut cached = CachedContinuation {
            canonical_body: json!({}),
            full_input: vec![prev.clone()],
            assistant_output_items: vec![answer.clone()],
            response_id: "r".into(),
            connection_id: 1,
            updated_at: Instant::now(),
        };
        for suffix in [
            vec![],
            vec![json!({"role":"assistant","content":"edited"})],
            vec![json!({"type":"function_call","call_id":"unrelated"})],
        ] {
            let mut request = vec![prev.clone()];
            request.extend(suffix);
            request.push(next.clone());
            assert!(continuation_delta(&cached, &request).is_none());
        }
        let event = json!({"response":{"output":[reasoning,{"type":"message","role":"assistant","content":[{"type":"output_text","text":"original"}]}]}});
        cached.assistant_output_items = terminal_assistant_output_items(&event).unwrap();
        assert!(
            continuation_delta(&cached, &[prev.clone(), answer.clone(), next.clone()]).is_none()
        );
        assert_eq!(
            continuation_delta(&cached, &[prev, reasoning, answer, next.clone()]),
            Some(vec![next])
        );
    }

    #[test]
    fn continuation_rejects_unsupported_assistant_output_prefix_items() {
        let event = json!({
            "type": "response.completed",
            "response": {
                "id": "resp-1",
                "status": "completed",
                "output": [{"type": "custom_tool_call", "call_id": "call-1"}]
            }
        });

        assert!(terminal_assistant_output_items(&event).is_none());
    }

    #[test]
    fn turn_ownership_expires_on_drop_and_never_resurrects_an_overlapping_branch() {
        let turns = ActiveTurns::default();
        let first = turns.acquire("a");
        let second = turns.acquire("a");
        assert!(!first.exclusive());
        drop(second);
        assert!(!first.exclusive());
        drop(first);
        assert!(turns.acquire("a").exclusive());
        for n in 0..2048 {
            drop(turns.acquire(&n.to_string()));
        }
        assert!(turns.0.lock().unwrap().is_empty());
    }

    #[test]
    fn rejected_history_has_no_persistent_state() {
        let mut session = ChatGptWebSocketSession::new(1);
        let terminal = serde_json::json!({"type":"response.completed","response":{"id":"r","output":[{"type":"message","phase":"final_answer","content":[{"type":"output_text","text":"test","logprobs":[]}]}]}});
        for i in 0..2048 {
            let key = ContinuationKey {
                provider_id: "p".into(),
                account_id: "owner".into(),
                auth_identity: "id".into(),
                model: "m".into(),
                stable_client_conversation_id: i.to_string(),
                schema_version: CHATGPT_CONTINUATION_SCHEMA_VERSION,
            };
            let turn = ContinuationAttempt {
                lease: Some(session.turns.acquire(&key.stable_client_conversation_id)),
                key: Some(key),
                update_on_success: true,
                ..Default::default()
            };
            assert_eq!(
                session.complete_continuation(&turn, &terminal, 1),
                CacheOutcome::UnrepresentableOutput
            );
        }
        assert!(session.turns.0.lock().unwrap().is_empty());
        assert!(session.continuations.is_empty());
    }

    #[test]
    fn continuation_does_not_cache_response_id_when_connection_not_cached() {
        let mut session = ChatGptWebSocketSession::new(4);
        let key = ContinuationKey {
            provider_id: "chatgpt".to_string(),
            account_id: "account".to_string(),
            auth_identity: "owner".to_string(),
            model: "gpt-5.5".to_string(),
            stable_client_conversation_id: "conversation".to_string(),
            schema_version: CHATGPT_CONTINUATION_SCHEMA_VERSION,
        };
        let attempt = ContinuationAttempt {
            receipt: Default::default(),
            key: Some(key.clone()),
            send_body: json!({}),
            canonical_body: json!({"model": "gpt-5.5"}),
            full_input: vec![json!({"role": "user", "content": "hi"})],
            used: true,
            update_on_success: true,
            lease: Some(session.turns.acquire(&key.stable_client_conversation_id)),
            disabled_reason: ContinuationDisabledReason::None,
        };
        session.fail_continuation_for_connection(&attempt, Some(1));
        assert!(session.continuations.is_empty());
        drop(attempt);
        assert!(!session.turns.contains(&key.stable_client_conversation_id));
    }

    #[test]
    fn continuation_prunes_expired_entries() {
        let mut session = ChatGptWebSocketSession::new(4);
        let key = ContinuationKey {
            provider_id: "chatgpt".to_string(),
            account_id: "account".to_string(),
            auth_identity: "owner".to_string(),
            model: "gpt-5.3-codex".to_string(),
            stable_client_conversation_id: "conversation".to_string(),
            schema_version: CHATGPT_CONTINUATION_SCHEMA_VERSION,
        };
        session.continuations.insert(
            key,
            CachedContinuation {
                canonical_body: json!({"model": "gpt-5.3-codex"}),
                full_input: vec![json!({"role": "user", "content": "hi"})],
                assistant_output_items: Vec::new(),
                response_id: "resp-1".to_string(),
                connection_id: 1,
                updated_at: Instant::now()
                    - CHATGPT_WEBSOCKET_SESSION_IDLE_TTL
                    - Duration::from_secs(1),
            },
        );

        session.prune_expired_continuations();

        assert!(session.continuations.is_empty());
    }

    #[test]
    fn continuation_stale_previous_response_error_allows_sse_fallback_only_when_used() {
        let attempt = ContinuationAttempt {
            receipt: Default::default(),
            key: None,
            send_body: json!({}),
            canonical_body: json!({}),
            full_input: Vec::new(),
            used: true,
            update_on_success: true,
            lease: None,
            disabled_reason: ContinuationDisabledReason::None,
        };
        let error_event = json!({
            "type": "error",
            "status": 400,
            "error": {
                "type": "invalid_request_error",
                "message": "Previous response with id 'resp-ws-1' not found."
            }
        });
        let error = map_wrapped_websocket_error_event(&error_event, &error_event.to_string());

        assert!(continuation_error_allows_sse_fallback(&attempt, &error));

        let unused_attempt = ContinuationAttempt {
            used: false,
            ..attempt
        };
        assert!(!continuation_error_allows_sse_fallback(
            &unused_attempt,
            &error
        ));
    }

    #[test]
    fn continuation_error_detection_rejects_unrelated_invalid_request() {
        let error_event = json!({
            "type": "error",
            "status": 400,
            "error": {
                "type": "invalid_request_error",
                "message": "Unsupported parameter: store."
            }
        });
        let error = map_wrapped_websocket_error_event(&error_event, &error_event.to_string());

        assert!(!provider_error_is_previous_response_not_found(&error));
    }

    #[test]
    fn continuation_error_detection_uses_stable_error_code() {
        let error_event = json!({
            "type": "error",
            "status": 400,
            "error": {
                "type": "invalid_request_error",
                "code": "previous_response_not_found",
                "message": "The continuation cursor is stale."
            }
        });
        let error = map_wrapped_websocket_error_event(&error_event, &error_event.to_string());

        assert!(provider_error_is_previous_response_not_found(&error));
    }

    #[test]
    fn websocket_downstream_sse_boundary_excludes_non_response_prelude_events() {
        assert!(!websocket_event_can_emit_downstream_sse(&json!({
            "type": "codex.rate_limits",
            "rate_limits": {}
        })));
        assert!(websocket_event_can_emit_downstream_sse(&json!({
            "type": "response.created",
            "response": {"id": "resp-1", "model": "gpt-5.5"}
        })));
    }

    #[test]
    fn websocket_http_fallback_excludes_auth_and_rate_limits() {
        assert!(websocket_http_fallback_allowed(
            StatusCode::UPGRADE_REQUIRED,
            ""
        ));
        assert!(!websocket_http_fallback_allowed(
            StatusCode::UNAUTHORIZED,
            ""
        ));
        assert!(!websocket_http_fallback_allowed(
            StatusCode::TOO_MANY_REQUESTS,
            ""
        ));
        assert!(!websocket_http_fallback_allowed(
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"usage_limit_reached"}}"#,
        ));
    }
}
