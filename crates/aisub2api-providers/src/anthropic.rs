//! Anthropic Messages provider adapter.
//!
//! Mostly passthrough — rewrites auth token and base URL.

use std::time::Duration;

use aisub2api_core::*;
use aisub2api_protocol::SseEvent;
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Client;
use serde_json::Value;
use tracing::debug;

use crate::http::{
    ResponsePayloadLimits, apply_extra_ca_certs, fmt_reqwest_err, map_upstream_response,
    read_upstream_response_text,
};
use crate::provider::{Provider, ProviderError, ProviderEvent, ProviderRequestObserver};
use crate::sse::stream_anthropic_response;
#[cfg(test)]
use crate::sse::{SseDecoder, parse_anthropic_sse_frame};
use crate::tool_choice::normalize_for_anthropic_messages;
use aisub2api_engine::{ExecutionPlan, provider::UpstreamResponse};
use aisub2api_protocol::Inbound;

pub struct AnthropicProvider {
    id: String,
    client: Client,
    request_policy: crate::http::UpstreamRequestPolicy,
    base_url: String,
    payload_limits: ResponsePayloadLimits,
    raw_log: crate::raw_log::RawLogOptions,
}

impl AnthropicProvider {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: &str,
        api_key: &str,
        base_url: &str,
        proxy: &str,
        connect_timeout: u64,
        read_timeout: u64,
        extra_ca_certs: &[String],
        payload_limits: ResponsePayloadLimits,
    ) -> Result<Self, ProviderError> {
        let mut builder = crate::http::upstream_client()
            .connect_timeout(Duration::from_secs(connect_timeout))
            .read_timeout(Duration::from_secs(read_timeout))
            .default_headers({
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    "x-api-key",
                    api_key.parse().map_err(|e| {
                        ProviderError::Network(format!("invalid api-key header: {e}"))
                    })?,
                );
                headers.insert("anthropic-version", "2023-06-01".parse().unwrap());
                headers
            });

        if !proxy.is_empty() {
            builder = builder.proxy(
                reqwest::Proxy::all(proxy)
                    .map_err(|e| ProviderError::Network(format!("invalid proxy: {e}")))?,
            );
        }

        builder = apply_extra_ca_certs(builder, extra_ca_certs)?;

        let client = builder.build().map_err(|e| {
            ProviderError::Network(format!(
                "failed to build HTTP client: {}",
                fmt_reqwest_err(&e)
            ))
        })?;

        Ok(Self {
            id: id.to_string(),
            client,
            request_policy: Default::default(),
            base_url: base_url.trim_end_matches('/').to_string(),
            payload_limits,
            raw_log: crate::raw_log::RawLogOptions::default(),
        })
    }

    pub fn with_request_policy(mut self, policy: crate::http::UpstreamRequestPolicy) -> Self {
        self.request_policy = policy;
        self
    }
    pub fn with_raw_log(mut self, raw_log: crate::raw_log::RawLogOptions) -> Self {
        self.raw_log = raw_log;
        self
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn request_policy(&self) -> crate::http::UpstreamRequestPolicy {
        self.request_policy
    }
    fn id(&self) -> &str {
        &self.id
    }

    async fn send(
        &self,
        plan: ExecutionPlan,
        _observer: Option<ProviderRequestObserver>,
    ) -> Result<UpstreamResponse, ProviderError> {
        let Inbound::Messages(request, raw) = plan.payload else {
            return Err(ProviderError::InvalidRequest(
                "expected a Messages request".into(),
            ));
        };
        let request = *request;
        let headers = plan.headers;
        let url = format!("{}/v1/messages", self.base_url);

        let mut request = request;
        // Only translated requests need an Anthropic projection. The native
        // path retains the original blocks, extra attributes and explicit TTLs.
        let mut body = if let Some(mut raw) = raw {
            raw["model"] = Value::String(request.model.clone());
            raw
        } else {
            request.lift_instructions_for_messages_api();
            normalize_for_anthropic_messages(&mut request);
            serde_json::to_value(&request)
                .map_err(|e| ProviderError::Network(format!("failed to serialize request: {e}")))?
        };
        if count_existing_cache_controls(&body) == 0 && body.get("cache_control").is_none() {
            inject_cache_control(&mut body);
        }

        debug!("Anthropic request to {url}");
        if self.raw_log.raw_api_payloads {
            crate::raw_log::log_raw_api_payload("upstream_request", &self.id, &url, None, &body);
        }

        let mut upstream_request = self.client.post(&url).json(&body);
        // Only protocol negotiation belongs to the client. Authentication and
        // routing continue to come from this provider's configuration.
        for name in ["anthropic-beta", "anthropic-version"] {
            for value in headers.get_all(name) {
                upstream_request = upstream_request.header(name, value.clone());
            }
        }
        let response = crate::http::send_generation(upstream_request, plan.budget).await?;

        if !response.status().is_success() {
            return Err(map_upstream_response(response).await);
        }

        if request.stream {
            let raw_sse_events = self.raw_log.raw_sse_events;
            let provider_id = self.id.clone();
            let stream: crate::provider::EventStream = Box::pin(
                stream_anthropic_response(response, self.payload_limits.max_sse_frame_bytes).map(
                    move |event| {
                        if raw_sse_events && let Ok(sse) = &event {
                            crate::raw_log::log_raw_sse_named_event(
                                &provider_id,
                                "/v1/messages",
                                None,
                                &sse.event,
                                &sse.data,
                            );
                        }
                        event.map(ProviderEvent::from)
                    },
                ),
            );
            Ok(stream.into())
        } else {
            let body =
                read_upstream_response_text(response, self.payload_limits.max_response_body_bytes)
                    .await?;
            let data = aisub2api_protocol::messages::document(&body)
                .map_err(|e| ProviderError::Network(e.into()))?;
            let event = SseEvent {
                event: "message".to_string(),
                data,
            };
            let stream = futures::stream::iter(vec![Ok(event)]);
            Ok(UpstreamResponse {
                headers: Default::default(),
                stream: Box::pin(stream.map(|event| event.map(ProviderEvent::from))),
            })
        }
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        // Anthropic doesn't have a standard /models endpoint.
        // Return well-known Claude models.
        Ok(vec![
            anthropic_model("claude-opus-4-20250514", CapabilityState::Supported),
            anthropic_model("claude-sonnet-4-20250514", CapabilityState::Supported),
            anthropic_model("claude-3-5-haiku-20241022", CapabilityState::Unsupported),
        ])
    }
}

fn anthropic_model(model_id: &str, thinking: CapabilityState) -> ModelInfo {
    ModelInfo {
        model_id: model_id.to_string(),
        vendor: Some("anthropic".to_string()),
        is_chat_default: None,
        capabilities: ModelCapabilities {
            endpoints: EndpointCapabilities {
                anthropic_messages: CapabilityState::Supported,
                openai_chat_completions: CapabilityState::Unsupported,
                openai_responses: CapabilityState::Unsupported,
            },
            modalities: ModalityCapabilities {
                input: InputModalities {
                    image: CapabilityState::Supported,
                    ..Default::default()
                },
                ..Default::default()
            },
            features: FeatureCapabilities {
                streaming: CapabilityState::Supported,
                system_prompt: CapabilityState::Supported,
                tools: CapabilityState::Supported,
                tool_choice: CapabilityState::Supported,
                thinking,
                prompt_cache: CapabilityState::Supported,
                sampling: CapabilityState::Supported,
                stop_sequences: CapabilityState::Supported,
                ..Default::default()
            },
            quality: QualityGateCapabilities {
                tool_search: ToolSearchCapability::supported(
                    QualityGateHeaderKind::Anthropic1p,
                    QualityGateBetaLocation::Header,
                ),
                fine_grained_tool_streaming: CapabilityState::Unknown,
                prompt_cache: PromptCacheCapability::basic(),
                interleaved_thinking: thinking,
                token_counting: TokenCountingCapability::none(),
                ..Default::default()
            },
            supported_parameters: vec![
                "system".to_string(),
                "messages".to_string(),
                "max_tokens".to_string(),
                "stream".to_string(),
                "tools".to_string(),
                "tool_choice".to_string(),
                "thinking".to_string(),
                "temperature".to_string(),
                "top_p".to_string(),
                "top_k".to_string(),
                "stop_sequences".to_string(),
            ],
            ..Default::default()
        },
    }
}

/// Inject `cache_control: {"type": "ephemeral"}` into the request body to enable
/// Anthropic's prompt caching. Marks (up to 4 breakpoints, the API max):
///   1. Last system block
///   2. Last tool definition
///   3. Latest user message (most valuable during tool-use loops)
///
/// If the request already has cache_control annotations from the client, those
/// count toward the cap so we don't exceed 4 total.
fn inject_cache_control(body: &mut Value) {
    let cache_control = serde_json::json!({"type": "ephemeral"});

    // Count existing cache_control annotations to respect the 4-breakpoint cap.
    let existing = count_existing_cache_controls(body);
    let mut budget = 4u32.saturating_sub(existing);

    // 1. Inject on the last system prompt block.
    if budget > 0 && body.get("system").is_some() {
        let system = body.get_mut("system").unwrap();
        match system {
            Value::String(text) => {
                let text = std::mem::take(text);
                *system = Value::Array(vec![cache_controlled_text_block(text, &cache_control)]);
                budget -= 1;
            }
            Value::Array(blocks) => {
                if let Some(last) = blocks.last_mut()
                    && let Value::Object(obj) = last
                {
                    obj.insert("cache_control".to_string(), cache_control.clone());
                    budget -= 1;
                }
            }
            _ => {}
        }
    }

    // 2. Inject on the last tool definition.
    if budget > 0
        && let Some(Value::Array(tools)) = body.get_mut("tools")
        && let Some(last_tool) = tools.last_mut()
        && let Value::Object(obj) = last_tool
    {
        obj.insert("cache_control".to_string(), cache_control.clone());
        budget -= 1;
    }

    // 3. Inject on the latest user message (most impactful during tool-use loops).
    if budget > 0
        && let Some(Value::Array(messages)) = body.get_mut("messages")
        && let Some(last_user) = messages
            .iter_mut()
            .rev()
            .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
    {
        match last_user.get_mut("content") {
            Some(Value::Array(blocks)) => {
                if let Some(last_block) = blocks.last_mut()
                    && let Value::Object(obj) = last_block
                {
                    obj.insert("cache_control".to_string(), cache_control);
                }
            }
            Some(content @ Value::String(_)) => {
                let Value::String(text) = content else {
                    unreachable!();
                };
                let text = std::mem::take(text);
                *content = Value::Array(vec![cache_controlled_text_block(text, &cache_control)]);
            }
            _ => {}
        }
    }
}

fn cache_controlled_text_block(text: String, cache_control: &Value) -> Value {
    let mut block = serde_json::Map::with_capacity(3);
    block.insert("type".to_string(), Value::String("text".to_string()));
    block.insert("text".to_string(), Value::String(text));
    block.insert("cache_control".to_string(), cache_control.clone());
    Value::Object(block)
}

/// Count existing `cache_control` annotations in the request body.
fn count_existing_cache_controls(body: &Value) -> u32 {
    let mut count = 0u32;

    // Check system blocks
    if let Some(Value::Array(blocks)) = body.get("system") {
        for block in blocks {
            if block.get("cache_control").is_some() {
                count += 1;
            }
        }
    }

    // Check tool definitions
    if let Some(Value::Array(tools)) = body.get("tools") {
        for tool in tools {
            if tool.get("cache_control").is_some() {
                count += 1;
            }
        }
    }

    // Check message content blocks
    if let Some(Value::Array(messages)) = body.get("messages") {
        for msg in messages {
            if let Some(Value::Array(blocks)) = msg.get("content") {
                for block in blocks {
                    if block.get("cache_control").is_some() {
                        count += 1;
                    }
                }
            }
        }
    }

    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use aisub2api_protocol::messages::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn base_request(messages: Vec<Message>) -> MessagesRequest {
        MessagesRequest {
            model: "claude-sonnet-4".to_string(),
            system: None,
            messages,
            max_tokens: Some(4096),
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

    async fn retry_then_success_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = attempts.clone();

        let handle = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 4096];
                let _ = socket.read(&mut request).await.unwrap();
                let attempt = server_attempts.fetch_add(1, Ordering::SeqCst);
                let (status, body) = if attempt == 0 {
                    (
                        "500 Internal Server Error\r\nx-should-retry: true",
                        r#"{"error":{"message":"temporary upstream failure"}}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"id":"msg_test","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        (format!("http://{addr}"), attempts, handle)
    }

    #[test]
    fn inject_cache_control_wraps_string_prompts() {
        let mut body = serde_json::json!({
            "system": "system prompt",
            "messages": [
                {"role": "user", "content": "first user"},
                {"role": "assistant", "content": [{"type": "text", "text": "answer"}]},
                {"role": "user", "content": "latest user"}
            ]
        });

        inject_cache_control(&mut body);

        assert_eq!(body["system"][0]["text"], "system prompt");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["messages"][0]["content"], "first user");
        assert_eq!(body["messages"][2]["content"][0]["text"], "latest user");
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }

    #[test]
    fn anthropic_sse_decoder_waits_for_complete_frames() {
        let mut decoder = SseDecoder::new(1024 * 1024);
        decoder
            .push(b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\"")
            .unwrap();

        assert!(decoder.next_frame().is_none());

        decoder
            .push(b"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
            .unwrap();

        let first = parse_anthropic_sse_frame(&decoder.next_frame().unwrap()).unwrap();
        assert_eq!(first.event, "content_block_delta");
        assert_eq!(first.data["type"], "content_block_delta");

        let second = parse_anthropic_sse_frame(&decoder.next_frame().unwrap()).unwrap();
        assert_eq!(second.event, "message_stop");
        assert_eq!(second.data["type"], "message_stop");
        assert!(decoder.next_frame().is_none());
    }

    #[test]
    fn cache_control_does_not_trim_message_text() {
        let mut input = serde_json::json!({"messages":[{"role":"user","content":"preserve  \n"}]});
        inject_cache_control(&mut input);
        assert_eq!(input["messages"][0]["content"][0]["text"], "preserve  \n");
    }

    #[tokio::test]
    async fn anthropic_chat_retries_explicitly_retryable_upstream_status() {
        let (base_url, attempts, server) = retry_then_success_server().await;
        let provider = AnthropicProvider::new(
            "anthropic",
            "test-key",
            &base_url,
            "",
            5,
            5,
            &[],
            ResponsePayloadLimits {
                max_response_body_bytes: 1024 * 1024,
                max_sse_frame_bytes: 1024 * 1024,
            },
        )
        .unwrap();
        let mut request = base_request(vec![Message {
            role: Role::User,
            content: MessageContent::Text("hello".to_string()),
        }]);
        request.stream = false;

        let mut stream = ExecutionPlan::bind(
            &provider,
            Inbound::Messages(Box::new(request), None),
            Default::default(),
        )
        .await
        .unwrap()
        .execute(&provider, None)
        .await
        .unwrap()
        .stream;
        let event = stream.next().await.unwrap().unwrap();
        let event = event.event();

        assert_eq!(event.event, "message");
        assert_eq!(event.data["id"], "msg_test");
        assert!(stream.next().await.is_none());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        server.await.unwrap();
    }
}
