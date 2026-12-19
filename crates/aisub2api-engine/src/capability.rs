use aisub2api_core::*;
use aisub2api_protocol::messages::*;
use serde_json::Value;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponsesLiteDecision {
    pub enabled: bool,
    pub source: ResponsesLiteDecisionSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsesLiteDecisionSource {
    ForcedOn,
    ForcedOff,
    OverrideEnabled,
    OverrideDisabled,
    DefaultPolicy,
    ModelCapability,
    UnknownModel,
}

impl ResponsesLiteDecision {
    pub fn disabled(source: ResponsesLiteDecisionSource) -> Self {
        Self {
            enabled: false,
            source,
        }
    }

    pub fn enabled(source: ResponsesLiteDecisionSource) -> Self {
        Self {
            enabled: true,
            source,
        }
    }

    pub fn is_enabled(self) -> bool {
        self.enabled
    }

    pub fn source_str(self) -> &'static str {
        match self.source {
            ResponsesLiteDecisionSource::ForcedOn => "forced_on",
            ResponsesLiteDecisionSource::ForcedOff => "forced_off",
            ResponsesLiteDecisionSource::OverrideEnabled => "override_enabled",
            ResponsesLiteDecisionSource::OverrideDisabled => "override_disabled",
            ResponsesLiteDecisionSource::DefaultPolicy => "default_policy",
            ResponsesLiteDecisionSource::ModelCapability => "model_capability",
            ResponsesLiteDecisionSource::UnknownModel => "unknown_model",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResponsesPolicy {
    pub lane: ResponsesLiteDecision,
    pub service_tier: Option<String>,
    pub parallel: bool,
    pub reasoning_summary: bool,
    pub ultra: Option<String>,
    pub verbosity: Option<bool>,
    pub model: Option<ModelInfo>,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestFeatures {
    pub streaming: bool,
    pub system_prompt: bool,
    pub tools: bool,
    pub tool_choice: bool,
    pub thinking: bool,
    pub reasoning_effort: bool,
    pub vision: bool,
    pub sampling: bool,
    pub stop_sequences: bool,
    pub prompt_cache_key: bool,
    pub fast_mode: bool,
    pub structured_outputs: bool,
    pub strict_tools: bool,
    pub token_efficient_tools: bool,
    pub context_management: bool,
}

impl RequestFeatures {
    pub fn from_input(input: &aisub2api_protocol::Inbound) -> Self {
        let b = match input {
            aisub2api_protocol::Inbound::Messages(m, _) => return Self::from_request(m),
            aisub2api_protocol::Inbound::Responses(v) | aisub2api_protocol::Inbound::Chat(v) => v,
        };
        let items = b.get("messages").unwrap_or(&b["input"]);
        let mut tools = b["tools"].as_array().into_iter().flatten().chain(
            items
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["type"] == "additional_tools")
                .flat_map(|v| v["tools"].as_array().into_iter().flatten()),
        );
        Self {
            streaming: input.stream(),
            system_prompt: b["instructions"].is_string()
                || items
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|v| matches!(v["role"].as_str(), Some("developer" | "system"))),
            vision: contains_image(items),
            tools: tools.clone().next().is_some(),
            tool_choice: !b["tool_choice"].is_null(),
            strict_tools: tools.any(strict_tool),
            reasoning_effort: b["reasoning_effort"].is_string()
                || b["reasoning"]["effort"].is_string(),
            sampling: ["temperature", "top_p", "top_k"]
                .iter()
                .any(|k| !b[*k].is_null()),
            stop_sequences: !b["stop"].is_null(),
            prompt_cache_key: !b["prompt_cache_key"].is_null(),
            fast_mode: b["service_tier"] == "priority",
            structured_outputs: b["response_format"]["type"] == "json_schema"
                || b["text"]["format"]["type"] == "json_schema",
            context_management: !b["context_management"].is_null(),
            ..Self::default()
        }
    }
    pub fn from_request(request: &MessagesRequest) -> Self {
        Self {
            streaming: request.stream,
            system_prompt: request.system.is_some(),
            tools: request
                .tools
                .as_ref()
                .is_some_and(|tools| !tools.is_empty()),
            tool_choice: request.tool_choice.is_some(),
            thinking: request.thinking.is_some(),
            reasoning_effort: request.extra.contains_key("reasoning_effort")
                || request
                    .extra
                    .get("output_config")
                    .is_some_and(|config| config.get("effort").is_some()),
            vision: request_uses_vision(request),
            sampling: request.temperature.is_some()
                || request.top_p.is_some()
                || request.top_k.is_some(),
            stop_sequences: request
                .stop_sequences
                .as_ref()
                .is_some_and(|sequences| !sequences.is_empty()),
            prompt_cache_key: request.extra.contains_key("prompt_cache_key"),
            fast_mode: request
                .extra
                .get("service_tier")
                .is_some_and(|v| v == "priority")
                || request.extra.contains_key("fast_mode"),
            structured_outputs: request
                .extra
                .get("output_config")
                .is_some_and(|config| config.get("format").is_some())
                || request.extra.contains_key("response_format"),
            strict_tools: request.tools.as_ref().is_some_and(|ts| {
                ts.iter()
                    .any(|t| t.extra.get("strict") == Some(&Value::Bool(true)))
            }) || request.extra.get("strict_tools").and_then(Value::as_bool)
                == Some(true),
            token_efficient_tools: request.extra.contains_key("token_efficient_tools"),
            context_management: request.extra.contains_key("context_management"),
        }
    }
}

pub(crate) fn validate_effort(
    input: &aisub2api_protocol::Inbound,
    levels: &[String],
    codex: bool,
) -> Result<(), crate::provider::ProviderError> {
    let check = |effort: &Value| {
        if effort.is_null() {
            return Ok(());
        }
        let e = effort.as_str().ok_or_else(|| {
            crate::provider::ProviderError::InvalidRequest(
                "reasoning effort must be a string".into(),
            )
        })?;
        let effective = if codex && input.model() == "gpt-6.3-astra" && e == "disabled" {
            "persistent"
        } else {
            e
        };
        if !levels.is_empty() && !levels.iter().any(|v| v == effective) {
            return Err(crate::provider::ProviderError::InvalidRequest(format!(
                "unsupported reasoning effort '{e}' for {}",
                input.model()
            )));
        }
        Ok(())
    };
    match input {
        aisub2api_protocol::Inbound::Messages(m, _) => {
            if let Some(e) = m.extra.get("output_config")
                && !m.extra.contains_key("reasoning_effort")
            {
                check(&e["effort"])?;
            }
            if let Some(e) = m.extra.get("reasoning_effort") {
                check(e)?
            }
            if let Some(e) = m.extra.get("reasoning") {
                check(&e["effort"])?
            }
        }
        aisub2api_protocol::Inbound::Chat(v) | aisub2api_protocol::Inbound::Responses(v) => {
            check(&v["reasoning_effort"])?;
            check(&v["reasoning"]["effort"])?;
            for item in v["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["type"] == "configuration_update")
            {
                check(&item["reasoning"]["effort"])?
            }
        }
    }
    Ok(())
}

fn request_uses_vision(request: &MessagesRequest) -> bool {
    request
        .messages
        .iter()
        .any(|message| match &message.content {
            MessageContent::Blocks(blocks) => blocks.iter().any(content_is_image),
            MessageContent::Text(_) => false,
        })
}

fn strict_tool(tool: &Value) -> bool {
    tool["strict"] == true
        || tool["function"]["strict"] == true
        || tool["tools"]
            .as_array()
            .is_some_and(|ts| ts.iter().any(strict_tool))
}

fn contains_image(value: &Value) -> bool {
    match value {
        Value::Array(a) => a.iter().any(contains_image),
        Value::Object(_) => {
            matches!(
                value["type"].as_str(),
                Some("image" | "input_image" | "image_url")
            ) || ["content", "output"]
                .iter()
                .any(|k| contains_image(&value[*k]))
        }
        _ => false,
    }
}

fn content_is_image(content: &Content) -> bool {
    match content {
        Content::Unknown(value) => contains_image(value),
        Content::ToolResult {
            content: Some(v), ..
        } => contains_image(v),
        _ => false,
    }
}

pub fn validate_request_capabilities(
    provider_id: &str,
    model: &str,
    capabilities: &ModelCapabilities,
    features: &RequestFeatures,
) -> Result<(), ErrorResponse> {
    reject_unsupported(
        provider_id,
        model,
        "streaming",
        features.streaming,
        capabilities.features.streaming,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "system prompt",
        features.system_prompt,
        capabilities.features.system_prompt,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "tools",
        features.tools,
        capabilities.features.tools,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "tool_choice",
        features.tool_choice,
        capabilities.features.tool_choice,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "thinking",
        features.thinking,
        capabilities.features.thinking,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "reasoning_effort",
        features.reasoning_effort,
        capabilities.features.reasoning_effort,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "prompt cache key",
        features.prompt_cache_key,
        prompt_cache_state(capabilities),
    )?;
    reject_unsupported(
        provider_id,
        model,
        "fast mode",
        features.fast_mode,
        capabilities.quality.fast_mode,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "structured outputs",
        features.structured_outputs,
        capabilities.quality.structured_outputs,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "strict tools",
        features.strict_tools,
        capabilities.quality.strict_tools,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "token-efficient tools",
        features.token_efficient_tools,
        capabilities.quality.token_efficient_tools,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "context management",
        features.context_management,
        context_management_state(capabilities),
    )?;
    reject_unsupported(
        provider_id,
        model,
        "vision input",
        features.vision,
        capabilities.modalities.input.image,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "sampling parameters",
        features.sampling,
        capabilities.features.sampling,
    )?;
    reject_unsupported(
        provider_id,
        model,
        "stop_sequences",
        features.stop_sequences,
        capabilities.features.stop_sequences,
    )
}

fn prompt_cache_state(capabilities: &ModelCapabilities) -> CapabilityState {
    if capabilities.quality.prompt_cache.state == CapabilityState::Unknown {
        capabilities.features.prompt_cache
    } else {
        capabilities.quality.prompt_cache.state
    }
}

fn context_management_state(capabilities: &ModelCapabilities) -> CapabilityState {
    match (
        capabilities
            .quality
            .context_management
            .thinking_preservation,
        capabilities.quality.context_management.tool_result_clearing,
    ) {
        (CapabilityState::Unsupported, _) | (_, CapabilityState::Unsupported) => {
            CapabilityState::Unsupported
        }
        (CapabilityState::Supported, CapabilityState::Supported) => CapabilityState::Supported,
        _ => CapabilityState::Unknown,
    }
}

fn reject_unsupported(
    provider_id: &str,
    model: &str,
    feature: &str,
    requested: bool,
    state: CapabilityState,
) -> Result<(), ErrorResponse> {
    if requested && state == CapabilityState::Unsupported {
        return Err(ErrorResponse::invalid_request(&format!(
            "model {model} via provider {provider_id} does not support {feature}"
        )));
    }
    Ok(())
}
