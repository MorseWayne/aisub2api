//! OpenAI-compatible provider adapter.
//!
//! Converts Anthropic Messages API requests to OpenAI ChatCompletion format
//! and converts streaming responses back to Anthropic SSE format.

mod request;

use std::time::Duration;

use aisub2api_config::settings::ProviderRuntimeConfig;
use aisub2api_core::*;
use aisub2api_protocol::messages::*;
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Map, Value, json};

use crate::http::{
    UpstreamRequestPolicy, apply_extra_ca_certs, apply_runtime_request_config, fmt_reqwest_err,
    map_upstream_response, read_upstream_response_json, send_upstream_request_with_policy,
};
use crate::openai_compat::{log_request_observability, openai_model_info, prefers_responses};
use crate::provider::{
    Provider, ProviderError, ProviderRequestMetadata, ProviderRequestObserver,
    ProviderRequestObserverEvent, ProviderRequestObserverEventKind,
};
use crate::reasoning_markers::marker_mode_from_request;
use aisub2api_engine::{Endpoints, ExecutionPlan, provider::UpstreamResponse};
use aisub2api_protocol::{Inbound, Protocol};

pub struct OpenAiProvider {
    native_openai: bool,
    id: String,
    client: Client,
    base_url: String,
    request_policy: UpstreamRequestPolicy,
    runtime: ProviderRuntimeConfig,
    payload_limits: crate::http::ResponsePayloadLimits,
    raw_log: crate::raw_log::RawLogOptions,
}

fn merge_model_info(mut upstream: ModelInfo) -> ModelInfo {
    let known = openai_model_info(&upstream.model_id);
    if upstream.vendor.is_none() {
        upstream.vendor = known.vendor;
    }
    upstream.capabilities = known.capabilities;
    upstream
}

fn apply_openai_responses_options(
    body: &mut Value,
    request: &MessagesRequest,
    runtime: &ProviderRuntimeConfig,
) {
    let Some(object) = body.as_object_mut() else {
        return;
    };

    insert_trimmed_string(
        object,
        "service_tier",
        request
            .extra
            .get("service_tier")
            .and_then(Value::as_str)
            .or(runtime.openai.service_tier.as_deref()),
    );
    insert_trimmed_string(
        object,
        "prompt_cache_key",
        request
            .extra
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .or_else(|| {
                request
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("prompt_cache_key"))
                    .and_then(Value::as_str)
            }),
    );
    insert_trimmed_string(
        object,
        "safety_identifier",
        request
            .extra
            .get("safety_identifier")
            .and_then(Value::as_str),
    );
    if let Some(value) = request.extra.get("prompt_cache_options")
        && value.is_object()
    {
        object.insert("prompt_cache_options".to_string(), value.clone());
    }
    if let Some(value) = request.extra.get("parallel_tool_calls")
        && value.is_boolean()
    {
        object.insert("parallel_tool_calls".to_string(), value.clone());
    }
    for key in ["stream_options", "client_metadata"] {
        if let Some(value) = request.extra.get(key)
            && value.is_object()
        {
            object.insert(key.to_string(), value.clone());
        }
    }
    if let Some(verbosity) = openai_responses_verbosity(request) {
        object.entry("text").or_insert_with(|| json!({}))["verbosity"] = json!(verbosity);
    }
}

fn openai_responses_verbosity(request: &MessagesRequest) -> Option<&str> {
    if !request.model.starts_with("gpt-5") && !crate::openai_compat::is_gpt_6_astra(&request.model)
    {
        return None;
    }

    request
        .extra
        .get("verbosity")
        .and_then(Value::as_str)
        .or_else(|| {
            request
                .extra
                .get("text")
                .and_then(|value| value.get("verbosity"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|value| matches!(*value, "low" | "medium" | "high"))
}

fn insert_trimmed_string(object: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
        object
            .entry(key.to_string())
            .or_insert_with(|| value.into());
    }
}

fn normalize_openai_56_reasoning(request: &mut MessagesRequest) {
    if !request.model.starts_with("gpt-5.6") {
        return;
    }
    if request
        .extra
        .get("reasoning_effort")
        .and_then(Value::as_str)
        == Some("minimal")
    {
        request
            .extra
            .insert("reasoning_effort".to_string(), json!("low"));
    }
    if let Some(reasoning) = request
        .extra
        .get_mut("reasoning")
        .and_then(Value::as_object_mut)
        && let Some(effort) = reasoning.get("effort").and_then(Value::as_str)
    {
        match effort {
            "minimal" => {
                reasoning.insert("effort".to_string(), json!("low"));
            }
            "ultra" => {
                reasoning.insert("effort".to_string(), json!("max"));
            }
            _ => {}
        }
    }
}

impl OpenAiProvider {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: &str,
        api_key: &str,
        base_url: &str,
        proxy: &str,
        connect_timeout: u64,
        read_timeout: u64,
        extra_ca_certs: &[String],
        request_policy: UpstreamRequestPolicy,
        runtime: ProviderRuntimeConfig,
        payload_limits: crate::http::ResponsePayloadLimits,
    ) -> Result<Self, ProviderError> {
        let mut builder = crate::http::upstream_client()
            .connect_timeout(Duration::from_secs(connect_timeout))
            .read_timeout(Duration::from_secs(read_timeout))
            .default_headers({
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    "Authorization",
                    format!("Bearer {api_key}")
                        .parse()
                        .map_err(|e| ProviderError::Network(format!("invalid auth header: {e}")))?,
                );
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
            base_url: base_url.trim_end_matches('/').to_string(),
            native_openai: true,
            request_policy,
            runtime,
            payload_limits,
            raw_log: crate::raw_log::RawLogOptions::default(),
        })
    }

    pub(crate) fn chat_compatible(mut self) -> Self {
        self.native_openai = false;
        self
    }
    pub fn with_raw_log(mut self, raw_log: crate::raw_log::RawLogOptions) -> Self {
        self.raw_log = raw_log;
        self
    }

    fn responses_request_body(&self, request: &MessagesRequest) -> Result<Value, ProviderError> {
        let mut body = crate::responses::convert_to_responses(request)?;
        apply_openai_responses_options(&mut body, request, &self.runtime);
        Ok(body)
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn request_policy(&self) -> crate::http::UpstreamRequestPolicy {
        self.request_policy
    }
    fn id(&self) -> &str {
        &self.id
    }
    fn plan_options(
        &self,
        payload: &mut Inbound,
        upstream: Protocol,
        model: Option<&ModelInfo>,
    ) -> Result<(), ProviderError> {
        let Inbound::Messages(request, _) = payload else {
            return Ok(());
        };
        if upstream == Protocol::Responses {
            normalize_openai_56_reasoning(request);
            if crate::openai_compat::is_gpt_6_astra(&request.model) {
                // Messages clients can disable thinking; Astra's lowest supported
                // effort is low. Native Responses requests remain passthrough.
                if request
                    .thinking
                    .as_ref()
                    .and_then(|thinking| thinking.r#type.as_deref())
                    == Some("disabled")
                {
                    request.thinking = None;
                    request
                        .extra
                        .insert("reasoning_effort".to_string(), json!("low"));
                }
                for key in ["reasoning_effort", "reasoning"] {
                    if let Some(value) = request.extra.get_mut(key) {
                        let effort = if key == "reasoning" {
                            value.get_mut("effort")
                        } else {
                            Some(value)
                        };
                        if let Some(effort) = effort {
                            match effort.as_str() {
                                Some("none" | "minimal") => *effort = json!("low"),
                                Some("ultra") => *effort = json!("max"),
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        crate::openai_compat::plan_messages_effort(request, model, upstream == Protocol::Responses);
        Ok(())
    }

    async fn endpoints(&self, model: &str) -> Endpoints {
        if !self.native_openai {
            return Endpoints {
                messages: false,
                chat: true,
                responses: false,
                native_responses: false,
            };
        }
        let capabilities = openai_model_info(model)
            .capabilities
            .endpoints
            .supported_paths();
        Endpoints {
            chat: capabilities.iter().any(|p| p == "/chat/completions"),
            messages: false,
            responses: prefers_responses(model),
            native_responses: true,
        }
    }
    async fn send(
        &self,
        plan: ExecutionPlan,
        observer: Option<ProviderRequestObserver>,
    ) -> Result<UpstreamResponse, ProviderError> {
        let stream = plan.stream;
        let native = plan.client == Protocol::Responses;
        let url = format!(
            "{}/{}",
            self.base_url,
            if plan.upstream == Protocol::Chat {
                "chat/completions"
            } else {
                "responses"
            }
        );
        let mut correlation = crate::responses::ResponsesCorrelation::default();
        let mut mode = Default::default();
        let mut body = match plan.payload {
            Inbound::Messages(request, _) => {
                if plan.upstream == Protocol::Chat {
                    request::convert_request(&request)
                } else {
                    mode = marker_mode_from_request(&request);
                    correlation = crate::responses::ResponsesCorrelation::from_request(&request);
                    self.responses_request_body(&request)?
                }
            }
            Inbound::Chat(mut body) => {
                if body.get("max_completion_tokens").is_some() {
                    body.as_object_mut().unwrap().remove("max_tokens");
                }
                body
            }
            Inbound::Responses(body) => body,
        };
        if body.get("service_tier").is_none()
            && let Some(tier) = self.runtime.openai.service_tier.as_deref()
        {
            body["service_tier"] = json!(tier);
        }
        let bytes = crate::provider::serialized_json_size(&body);
        if let Some(observe) = &observer {
            observe(ProviderRequestObserverEvent {
                event: ProviderRequestObserverEventKind::RequestMetadata,
                request_metadata: Some(ProviderRequestMetadata {
                    transport: Some(if stream { "sse" } else { "json" }.into()),
                    responses_lite: plan
                        .headers
                        .get("x-openai-internal-codex-responses-lite")
                        .and_then(|v| v.to_str().ok())
                        .map(|v| v.eq_ignore_ascii_case("true")),
                    prompt_cache_key_present: Some(body.get("prompt_cache_key").is_some()),
                    request_body_bytes: bytes,
                    upstream_send_body_bytes: bytes,
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        log_request_observability("openai", &url, &body, None);
        if self.raw_log.raw_api_payloads {
            crate::raw_log::log_raw_api_payload("upstream_request", &self.id, &url, None, &body);
        }
        let request = apply_runtime_request_config(
            self.client.post(&url).headers(plan.headers),
            &self.runtime,
        )?
        .header(
            reqwest::header::ACCEPT,
            if stream {
                "text/event-stream"
            } else {
                "application/json"
            },
        )
        .json(&body);
        let response = crate::http::send_generation(request, plan.budget).await?;
        if plan.upstream == Protocol::Chat {
            return crate::native_chat::receive(
                response,
                stream,
                self.payload_limits,
                body["n"].as_u64().unwrap_or(1),
            )
            .await;
        }
        if !response.status().is_success() {
            return Err(map_upstream_response(response).await);
        }
        let headers = response.headers().clone();
        // Some compatible endpoints return a complete document despite a
        // streaming preference. Decode the actual upstream representation.
        let media = headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::trim);
        let event_stream = match media {
            Some(m) if m.eq_ignore_ascii_case("text/event-stream") => true,
            Some(m) if m.eq_ignore_ascii_case("application/json") => false,
            _ => stream,
        };
        let events: crate::provider::EventStream = if event_stream {
            let log = self.raw_log.raw_sse_events;
            let id = self.id.clone();
            let notify = move |v: &Value| {
                if log {
                    crate::raw_log::log_raw_sse_event(&id, "/responses", None, v)
                }
                crate::responses::notify_stream_metadata(observer.as_ref(), v);
            };
            if native {
                crate::responses::stream_native_responses_response(
                    response,
                    self.payload_limits.max_sse_frame_bytes,
                    notify,
                )
            } else {
                crate::responses::stream_responses_response_with_context_and_observer(
                    response,
                    mode,
                    correlation,
                    self.payload_limits.max_sse_frame_bytes,
                    notify,
                )
            }
        } else {
            let data = read_upstream_response_json(
                response,
                self.payload_limits.max_response_body_bytes,
                "invalid Responses JSON",
            )
            .await?;
            let frame = crate::responses::decode_document(data, correlation)?;
            Box::pin(futures::stream::iter([Ok(frame)]))
        };
        Ok(UpstreamResponse {
            headers,
            stream: events,
        })
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let url = format!("{}/models", self.base_url);
        let upstream_request = apply_runtime_request_config(self.client.get(&url), &self.runtime)?;
        let response =
            send_upstream_request_with_policy(upstream_request, self.request_policy).await?;

        if !response.status().is_success() {
            return Err(map_upstream_response(response).await);
        }

        let data: Value = read_upstream_response_json(
            response,
            self.payload_limits.max_response_body_bytes,
            "failed to parse models response",
        )
        .await?;

        let models = data["data"]
            .as_array()
            .map(|a| a.as_slice())
            .unwrap_or(&[])
            .iter()
            .filter_map(|m| {
                m["id"].as_str().map(|id| {
                    let info = ModelInfo {
                        model_id: id.to_string(),
                        vendor: Some("openai".to_string()),
                        is_chat_default: None,
                        capabilities: ModelCapabilities::default(),
                    };
                    if self.native_openai {
                        merge_model_info(info)
                    } else {
                        let mut info = info;
                        info.vendor = None;
                        info.capabilities.endpoints =
                            EndpointCapabilities::from_paths(&["/chat/completions".to_string()]);
                        info
                    }
                })
            })
            .collect();

        Ok(models)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_model_info_adds_known_responses_endpoint() {
        let info = merge_model_info(ModelInfo {
            model_id: "gpt-5.5".to_string(),
            vendor: Some("openai".to_string()),
            is_chat_default: None,
            capabilities: ModelCapabilities::default(),
        });

        assert_eq!(info.capabilities.limits.context_window, Some(400_000));
        assert_eq!(
            info.capabilities.endpoints.supported_paths(),
            vec!["/chat/completions", "/responses"]
        );
    }

    #[test]
    fn openai_responses_body_applies_runtime_and_request_options() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("parallel_tool_calls".to_string(), json!(false));
        extra.insert("verbosity".to_string(), json!("high"));
        extra.insert("service_tier".to_string(), json!("priority"));
        extra.insert("prompt_cache_key".to_string(), json!("request-thread"));
        extra.insert("safety_identifier".to_string(), json!("tenant-42"));
        extra.insert("prompt_cache_options".to_string(), json!({"ttl": "24h"}));
        extra.insert(
            "stream_options".to_string(),
            json!({"reasoning_summary_delivery": "sequential_cutoff"}),
        );
        extra.insert(
            "client_metadata".to_string(),
            json!({"x-codex-turn-metadata": "{\"turn_id\":\"turn-1\"}"}),
        );
        let runtime = ProviderRuntimeConfig {
            openai: aisub2api_config::settings::OpenAiRuntimeConfig {
                service_tier: Some("flex".to_string()),
            },
            ..Default::default()
        };
        let provider = OpenAiProvider::new(
            "openai",
            "test-key",
            "http://127.0.0.1:1",
            "",
            1,
            1,
            &[],
            UpstreamRequestPolicy::default(),
            runtime,
            crate::http::ResponsePayloadLimits {
                max_response_body_bytes: 1024 * 1024,
                max_sse_frame_bytes: 1024 * 1024,
            },
        )
        .unwrap();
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
            tools: Some(vec![Tool {
                name: "search".to_string(),
                description: None,
                input_schema: json!({"type": "object"}),
                extra: Default::default(),
            }]),
            tool_choice: None,
            thinking: None,
            metadata: Some(json!({"prompt_cache_key": "thread-123"})),
            extra,
        };

        let body = provider.responses_request_body(&req).unwrap();

        assert_eq!(body["service_tier"], "priority");
        assert_eq!(body["prompt_cache_key"], "request-thread");
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["text"], json!({"verbosity": "high"}));
        assert_eq!(body["safety_identifier"], "tenant-42");
        assert_eq!(body["prompt_cache_options"], json!({"ttl": "24h"}));
        assert_eq!(
            body["stream_options"],
            json!({"reasoning_summary_delivery": "sequential_cutoff"})
        );
        assert_eq!(
            body["client_metadata"],
            json!({"x-codex-turn-metadata": "{\"turn_id\":\"turn-1\"}"})
        );
    }

    #[test]
    fn astra_messages_normalize_reasoning_aliases_without_losing_controls() {
        let provider = OpenAiProvider::new(
            "openai",
            "test-key",
            "http://127.0.0.1:1",
            "",
            1,
            1,
            &[],
            UpstreamRequestPolicy::default(),
            ProviderRuntimeConfig::default(),
            crate::http::ResponsePayloadLimits {
                max_response_body_bytes: 1024 * 1024,
                max_sse_frame_bytes: 1024 * 1024,
            },
        )
        .unwrap();
        for (controls, expected) in [
            (json!({"thinking":{"type":"disabled"}}), "low"),
            (json!({"reasoning_effort":"none"}), "low"),
            (json!({"reasoning_effort":"minimal"}), "low"),
            (json!({"reasoning_effort":"ultra"}), "max"),
            (
                json!({"reasoning":{"effort":"minimal", "summary":"auto"}}),
                "low",
            ),
            (json!({"metadata":{"intent":"fast"}}), "low"),
        ] {
            let mut value = json!({"model":"gpt-6-astra", "messages":[{"role":"user","content":"hello"}], "stream":true});
            value
                .as_object_mut()
                .unwrap()
                .extend(controls.as_object().unwrap().clone());
            let mut payload =
                Inbound::Messages(Box::new(serde_json::from_value(value).unwrap()), None);
            provider
                .plan_options(&mut payload, Protocol::Responses, None)
                .unwrap();
            let Inbound::Messages(request, _) = payload else {
                unreachable!()
            };
            let body = provider.responses_request_body(&request).unwrap();
            assert_eq!(body["model"], "gpt-6-astra");
            assert_eq!(body["reasoning"]["effort"], expected);
            if controls.get("reasoning").is_some() {
                assert_eq!(body["reasoning"]["summary"], "auto");
            }
        }
    }

    #[test]
    fn openai_gpt_56_maps_legacy_minimal_effort_to_low() {
        let provider = OpenAiProvider::new(
            "openai",
            "test-key",
            "http://127.0.0.1:1",
            "",
            1,
            1,
            &[],
            UpstreamRequestPolicy::default(),
            ProviderRuntimeConfig::default(),
            crate::http::ResponsePayloadLimits {
                max_response_body_bytes: 1024 * 1024,
                max_sse_frame_bytes: 1024 * 1024,
            },
        )
        .unwrap();
        let mut req = MessagesRequest {
            model: "gpt-5.6-sol".to_string(),
            system: None,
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
            extra: Default::default(),
        };
        req.extra
            .insert("reasoning_effort".to_string(), json!("minimal"));

        let mut payload = Inbound::Messages(Box::new(req), None);
        provider
            .plan_options(&mut payload, Protocol::Responses, None)
            .unwrap();
        let Inbound::Messages(req, _) = payload else {
            unreachable!()
        };
        let body = provider.responses_request_body(&req).unwrap();
        assert_eq!(body["reasoning"]["effort"], "low");
    }

    #[test]
    fn openai_responses_body_omits_unknown_request_options() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("parallel_tool_calls".to_string(), json!("false"));
        extra.insert("verbosity".to_string(), json!("verbose"));
        let provider = OpenAiProvider::new(
            "openai",
            "test-key",
            "http://127.0.0.1:1",
            "",
            1,
            1,
            &[],
            UpstreamRequestPolicy::default(),
            ProviderRuntimeConfig::default(),
            crate::http::ResponsePayloadLimits {
                max_response_body_bytes: 1024 * 1024,
                max_sse_frame_bytes: 1024 * 1024,
            },
        )
        .unwrap();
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
            thinking: None,
            metadata: Some(json!({"prompt_cache_key": "   "})),
            extra,
        };

        let body = provider.responses_request_body(&req).unwrap();

        assert!(body.get("parallel_tool_calls").is_none());
        assert!(body.get("prompt_cache_key").is_none());
        assert!(body.get("text").is_none());
    }
}
