//! A request is bound once, then sent to a single provider. No HTTP server
//! framework, persistence or concrete provider is needed to execute the plan.
pub mod capability;
pub mod execution;
pub mod provider;
use aisub2api_protocol::{Inbound, Protocol, chat};
use http::HeaderMap;
use provider::{Provider, ProviderError, ProviderRequestObserver, UpstreamResponse};
use serde_json::Value;

#[derive(Debug, Clone, Copy)]
pub struct Endpoints {
    pub messages: bool,
    pub chat: bool,
    pub responses: bool,
    pub native_responses: bool,
}
impl Endpoints {
    pub const fn messages() -> Self {
        Self {
            messages: true,
            chat: false,
            responses: false,
            native_responses: false,
        }
    }
    pub const fn responses() -> Self {
        Self {
            messages: false,
            chat: false,
            responses: true,
            native_responses: true,
        }
    }
    pub fn public_paths(self) -> Vec<&'static str> {
        [
            (Protocol::Messages, "/v1/messages"),
            (Protocol::Chat, "/chat/completions"),
            (Protocol::Responses, "/responses"),
        ]
        .into_iter()
        .filter_map(|(p, path)| self.select(p).is_ok().then_some(path))
        .collect()
    }
    pub fn select(self, source: Protocol) -> Result<Protocol, ProviderError> {
        match source {
            Protocol::Responses if self.native_responses => Ok(Protocol::Responses),
            Protocol::Responses => Err(ProviderError::InvalidRequest(
                "selected provider does not support native Responses requests".into(),
            )),
            Protocol::Chat if self.chat => Ok(Protocol::Chat),
            Protocol::Messages if self.messages => Ok(Protocol::Messages),
            _ if self.responses => Ok(Protocol::Responses),
            _ if self.messages => Ok(Protocol::Messages),
            _ if self.chat => Ok(Protocol::Chat),
            _ => Err(ProviderError::InvalidRequest(
                "no compatible endpoint for this model".into(),
            )),
        }
    }
}

#[derive(Debug)]
pub struct ExecutionPlan {
    pub budget: retry::UpstreamRetryBudget,
    pub provider_id: String,
    pub owner: Option<String>,
    pub credential_revision: Option<u64>,
    pub model: String,
    pub client: Protocol,
    pub upstream: Protocol,
    pub stream: bool,
    pub vision: bool,
    pub headers: HeaderMap,
    pub payload: Inbound,
    pub responses_policy: Option<capability::ResponsesPolicy>,
}
impl ExecutionPlan {
    pub async fn bind(
        provider: &dyn Provider,
        input: Inbound,
        headers: HeaderMap,
    ) -> Result<Self, ProviderError> {
        Self::bind_with_model(provider, input, headers, None).await
    }
    pub async fn bind_with_model(
        provider: &dyn Provider,
        mut input: Inbound,
        headers: HeaderMap,
        cached: Option<&aisub2api_core::ModelInfo>,
    ) -> Result<Self, ProviderError> {
        let client = input.protocol();
        let model = input.model().to_owned();
        let stream = input.stream();
        let previous_owner = provider.model_cache_identity();
        let credential_revision = provider.credential_revision().await?;
        let owner = provider.model_cache_identity();
        let cached = cached.filter(|_| owner == previous_owner);
        let upstream = provider.endpoints(&model).await.select(client)?;
        if upstream != Protocol::Messages
            && let Inbound::Messages(_, raw) = &mut input
        {
            *raw = None;
        }
        let responses_policy = provider.responses_policy(&model);
        let info = responses_policy
            .as_ref()
            .and_then(|p| p.model.as_ref())
            .or_else(|| cached.filter(|m| m.model_id == model));
        let features = capability::RequestFeatures::from_input(&input);
        if let Some(info) = info {
            capability::validate_request_capabilities(
                provider.id(),
                &model,
                &info.capabilities,
                &features,
            )
            .map_err(|e| ProviderError::InvalidRequest(e.error.message))?;
        }
        if let Inbound::Messages(m, _) = &mut input
            && upstream != Protocol::Messages
        {
            if let Some(format) = m
                .extra
                .get("output_config")
                .and_then(|c| c.get("format"))
                .or_else(|| m.extra.get("output_format"))
                && (format["type"] != "json_schema" || !format["schema"].is_object())
            {
                return Err(ProviderError::InvalidRequest(
                    "unsupported output_config.format".into(),
                ));
            }
            aisub2api_protocol::validate_translation(m, upstream)
                .map_err(ProviderError::InvalidRequest)?;
            if let Some(effort) = m
                .extra
                .get("output_config")
                .and_then(|v| v.get("effort"))
                .cloned()
            {
                m.extra.entry("reasoning_effort".into()).or_insert(effort);
            }
        }
        let mut payload = match (input, upstream) {
            (Inbound::Chat(v), Protocol::Responses) => {
                Inbound::Responses(chat::to_responses(v).map_err(field_error)?)
            }
            (Inbound::Chat(v), Protocol::Messages) => {
                let (mut request, _) = chat::to_messages(v).map_err(field_error)?;
                if request.messages.iter().any(|m| m.role.is_instruction()) {
                    return Err(ProviderError::InvalidRequest("Messages cannot preserve mid-conversation system or developer instructions".into()));
                }
                // Messages requires a positive output budget even when Chat omitted one.
                let default = info
                    .and_then(|m| m.capabilities.limits.max_output_tokens)
                    .unwrap_or(4096)
                    .min(4096);
                request.max_tokens.get_or_insert(default);
                Inbound::Messages(Box::new(request), None)
            }
            (p, _) => p,
        };
        if let Some(policy) = &responses_policy {
            let (explicit_parallel, verbosity) = match &mut payload {
                Inbound::Messages(m, _) => {
                    if m.stop_sequences.as_ref().is_some_and(|s| !s.is_empty()) {
                        return Err(ProviderError::InvalidRequest(
                            "stop_sequences cannot be enforced by this Responses endpoint".into(),
                        ));
                    }
                    if let Some(ultra) = policy.ultra.as_deref() {
                        if let Some(v) = m
                            .extra
                            .get_mut("reasoning_effort")
                            .filter(|v| **v == "ultra")
                        {
                            *v = ultra.into();
                        }
                        if let Some(v) = m
                            .extra
                            .get_mut("reasoning")
                            .and_then(|v| v.get_mut("effort"))
                            .filter(|v| **v == "ultra")
                        {
                            *v = ultra.into();
                        }
                    }
                    (
                        m.extra.get("parallel_tool_calls").and_then(Value::as_bool),
                        m.extra.contains_key("verbosity"),
                    )
                }
                Inbound::Responses(b) => {
                    if let Some(ultra) = policy.ultra.as_deref() {
                        if b["reasoning"]["effort"] == "ultra" {
                            b["reasoning"]["effort"] = ultra.into()
                        }
                        if let Some(items) = b["input"].as_array_mut() {
                            for item in items {
                                if item["type"] == "configuration_update"
                                    && item["reasoning"]["effort"] == "ultra"
                                {
                                    item["reasoning"]["effort"] = ultra.into()
                                }
                            }
                        }
                    }
                    (
                        b["parallel_tool_calls"].as_bool(),
                        b.pointer("/text/verbosity").is_some(),
                    )
                }
                _ => (None, false),
            };
            if verbosity && policy.verbosity == Some(false) {
                return Err(ProviderError::InvalidRequest(
                    "selected model does not support verbosity".into(),
                ));
            }
            if explicit_parallel == Some(true) && !policy.parallel {
                return Err(ProviderError::InvalidRequest(
                    "parallel_tool_calls conflicts with the selected model or Lite mode".into(),
                ));
            }
        }
        provider.plan_options(&mut payload, upstream, info)?;
        if payload.model() != model {
            return Err(ProviderError::InvalidRequest(
                "provider changed the planned model".into(),
            ));
        }
        if let Some(info) = info {
            capability::validate_effort(
                &payload,
                &info.capabilities.limits.reasoning_effort_levels,
                responses_policy.is_some(),
            )?;
        }
        Ok(Self {
            budget: retry::UpstreamRetryBudget::new(provider.request_policy()),
            provider_id: provider.id().to_string(),
            credential_revision,
            owner,
            model,
            stream,
            vision: features.vision,
            client,
            upstream,
            headers,
            payload,
            responses_policy,
        })
    }
    pub async fn execute(
        self,
        provider: &dyn Provider,
        observer: Option<ProviderRequestObserver>,
    ) -> Result<UpstreamResponse, ProviderError> {
        if self.provider_id != provider.id()
            || self.owner.is_some() && self.owner != provider.model_cache_identity()
        {
            return Err(ProviderError::ServiceUnavailable(
                "provider identity changed while binding request".into(),
            ));
        }
        provider.send(self, observer).await
    }
}
fn field_error(e: chat::RequestError) -> ProviderError {
    ProviderError::InvalidRequest(format!(
        "{}: {}",
        e.param.as_deref().unwrap_or("body"),
        e.message
    ))
}

pub mod retry;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Mock(AtomicUsize);
    #[async_trait::async_trait]
    impl Provider for Mock {
        fn id(&self) -> &str {
            "fixture"
        }
        fn model_cache_identity(&self) -> Option<String> {
            Some(self.0.load(Ordering::Acquire).to_string())
        }
        async fn endpoints(&self, _: &str) -> Endpoints {
            Endpoints::responses()
        }
        async fn send(
            &self,
            _: ExecutionPlan,
            _: Option<ProviderRequestObserver>,
        ) -> Result<UpstreamResponse, ProviderError> {
            panic!("owner mismatch must fail before transport")
        }
        async fn list_models(&self) -> Result<Vec<aisub2api_core::ModelInfo>, ProviderError> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn account_changed_after_planning_never_dispatches() {
        let mock = Mock(AtomicUsize::new(1));
        let plan = ExecutionPlan::bind(
            &mock,
            Inbound::Chat(json!({"model":"m","messages":[{"role":"user","content":"hi"}]})),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(plan.upstream, Protocol::Responses);
        mock.0.store(2, Ordering::Release);
        assert!(matches!(
            plan.execute(&mock, None).await,
            Err(ProviderError::ServiceUnavailable(_))
        ));
    }

    #[test]
    fn internal_endpoints_do_not_grant_a_public_native_route() {
        let provider = Endpoints {
            chat: true,
            responses: true,
            messages: false,
            native_responses: false,
        };
        assert_eq!(provider.select(Protocol::Chat).unwrap(), Protocol::Chat);
        assert_eq!(
            provider.select(Protocol::Messages).unwrap(),
            Protocol::Responses
        );
        assert!(provider.select(Protocol::Responses).is_err());
    }
}
