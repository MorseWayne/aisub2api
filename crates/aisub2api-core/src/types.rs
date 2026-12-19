use serde::{Deserialize, Serialize};
pub const REASONING_MARKER_MODE_EXTRA_KEY: &str = "__aisub2api_reasoning_marker_mode";
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningMarkerMode {
    #[default]
    Strict,
    LegacyTags,
    SanitizeOnly,
    Disabled,
}

impl ReasoningMarkerMode {
    pub fn as_config_value(self) -> &'static str {
        match self {
            ReasoningMarkerMode::Strict => "strict",
            ReasoningMarkerMode::LegacyTags => "legacy_tags",
            ReasoningMarkerMode::SanitizeOnly => "sanitize_only",
            ReasoningMarkerMode::Disabled => "disabled",
        }
    }
}

/// Capability support state for a model feature or modality.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Supported,
    Unsupported,
    #[default]
    Unknown,
}

impl CapabilityState {
    pub fn from_bool(value: Option<bool>) -> Self {
        match value {
            Some(true) => Self::Supported,
            Some(false) => Self::Unsupported,
            None => Self::Unknown,
        }
    }

    pub fn is_supported(self) -> bool {
        self == Self::Supported
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointCapabilities {
    #[serde(default)]
    pub anthropic_messages: CapabilityState,
    #[serde(default)]
    pub openai_chat_completions: CapabilityState,
    #[serde(default)]
    pub openai_responses: CapabilityState,
}

impl Default for EndpointCapabilities {
    fn default() -> Self {
        Self {
            anthropic_messages: CapabilityState::Unknown,
            openai_chat_completions: CapabilityState::Unknown,
            openai_responses: CapabilityState::Unknown,
        }
    }
}

impl EndpointCapabilities {
    pub fn from_paths(paths: &[String]) -> Self {
        Self {
            anthropic_messages: path_state(paths, "/v1/messages"),
            openai_chat_completions: path_state(paths, "/chat/completions"),
            openai_responses: path_state(paths, "/responses"),
        }
    }

    pub fn supported_paths(&self) -> Vec<String> {
        let mut paths = Vec::new();
        if self.anthropic_messages.is_supported() {
            paths.push("/v1/messages".to_string());
        }
        if self.openai_chat_completions.is_supported() {
            paths.push("/chat/completions".to_string());
        }
        if self.openai_responses.is_supported() {
            paths.push("/responses".to_string());
        }
        paths
    }
}

/// Streaming behavior exposed by an OpenAI Responses-compatible endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponsesStreamingMode {
    Required,
    Optional,
    Unsupported,
    #[default]
    Unknown,
}

/// Accepted shapes for the OpenAI Responses `input` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponsesInputFormat {
    String,
    Items,
}

/// Endpoint-specific behavior that cannot be represented by a simple
/// supported/unsupported endpoint flag.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResponsesCapabilities {
    #[serde(default)]
    pub streaming: ResponsesStreamingMode,
    #[serde(default)]
    pub stateful: CapabilityState,
    #[serde(default)]
    pub storage: CapabilityState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_formats: Vec<ResponsesInputFormat>,
    #[serde(default)]
    pub structured_outputs: CapabilityState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported_parameters: Vec<String>,
}

impl ResponsesCapabilities {
    pub fn stateless(structured_outputs: CapabilityState) -> Self {
        Self {
            streaming: ResponsesStreamingMode::Optional,
            ..Self::streaming_stateless(structured_outputs)
        }
    }
    pub fn streaming_stateless(structured_outputs: CapabilityState) -> Self {
        Self {
            streaming: ResponsesStreamingMode::Required,
            stateful: CapabilityState::Unsupported,
            storage: CapabilityState::Unsupported,
            input_formats: vec![ResponsesInputFormat::String, ResponsesInputFormat::Items],
            structured_outputs,
            unsupported_parameters: Vec::new(),
        }
    }
}

fn path_state(paths: &[String], path: &str) -> CapabilityState {
    if paths.iter().any(|candidate| candidate == path) {
        CapabilityState::Supported
    } else {
        CapabilityState::Unsupported
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModalityCapabilities {
    #[serde(default)]
    pub input: InputModalities,
    #[serde(default)]
    pub output: OutputModalities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputModalities {
    #[serde(default = "supported_capability")]
    pub text: CapabilityState,
    #[serde(default)]
    pub image: CapabilityState,
    #[serde(default)]
    pub document: CapabilityState,
    #[serde(default = "unsupported_capability")]
    pub audio: CapabilityState,
    #[serde(default = "unsupported_capability")]
    pub video: CapabilityState,
}

impl Default for InputModalities {
    fn default() -> Self {
        Self {
            text: CapabilityState::Supported,
            image: CapabilityState::Unknown,
            document: CapabilityState::Unknown,
            audio: CapabilityState::Unsupported,
            video: CapabilityState::Unsupported,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputModalities {
    #[serde(default = "supported_capability")]
    pub text: CapabilityState,
    #[serde(default = "unsupported_capability")]
    pub image: CapabilityState,
    #[serde(default = "unsupported_capability")]
    pub audio: CapabilityState,
}

impl Default for OutputModalities {
    fn default() -> Self {
        Self {
            text: CapabilityState::Supported,
            image: CapabilityState::Unsupported,
            audio: CapabilityState::Unsupported,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FeatureCapabilities {
    #[serde(default)]
    pub streaming: CapabilityState,
    #[serde(default)]
    pub system_prompt: CapabilityState,
    #[serde(default)]
    pub tools: CapabilityState,
    #[serde(default)]
    pub tool_choice: CapabilityState,
    #[serde(default)]
    pub thinking: CapabilityState,
    #[serde(default)]
    pub adaptive_thinking: CapabilityState,
    #[serde(default)]
    pub reasoning_effort: CapabilityState,
    #[serde(default)]
    pub prompt_cache: CapabilityState,
    #[serde(default)]
    pub sampling: CapabilityState,
    #[serde(default)]
    pub stop_sequences: CapabilityState,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QualityGateCapabilities {
    #[serde(default)]
    pub tool_search: ToolSearchCapability,
    #[serde(default)]
    pub fine_grained_tool_streaming: CapabilityState,
    #[serde(default)]
    pub prompt_cache: PromptCacheCapability,
    #[serde(default)]
    pub context_management: ContextManagementCapability,
    #[serde(default)]
    pub interleaved_thinking: CapabilityState,
    #[serde(default)]
    pub max_effort: CapabilityState,
    #[serde(default)]
    pub structured_outputs: CapabilityState,
    #[serde(default)]
    pub strict_tools: CapabilityState,
    #[serde(default)]
    pub token_efficient_tools: CapabilityState,
    #[serde(default)]
    pub fast_mode: CapabilityState,
    #[serde(default)]
    pub token_counting: TokenCountingCapability,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityGateHeaderKind {
    #[default]
    None,
    #[serde(rename = "anthropic_1p")]
    Anthropic1p,
    #[serde(rename = "anthropic_3p")]
    Anthropic3p,
    ExtraBody,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityGateBetaLocation {
    #[default]
    None,
    Header,
    ExtraBody,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ToolSearchCapability {
    #[serde(default)]
    pub state: CapabilityState,
    #[serde(default)]
    pub header_kind: QualityGateHeaderKind,
    #[serde(default)]
    pub beta_location: QualityGateBetaLocation,
}

impl ToolSearchCapability {
    pub fn supported(
        header_kind: QualityGateHeaderKind,
        beta_location: QualityGateBetaLocation,
    ) -> Self {
        Self {
            state: CapabilityState::Supported,
            header_kind,
            beta_location,
        }
    }

    pub fn unsupported() -> Self {
        Self {
            state: CapabilityState::Unsupported,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheScope {
    #[default]
    Unknown,
    None,
    Basic,
    GlobalScope,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PromptCacheCapability {
    #[serde(default)]
    pub state: CapabilityState,
    #[serde(default)]
    pub scope: PromptCacheScope,
}

impl PromptCacheCapability {
    pub fn basic() -> Self {
        Self {
            state: CapabilityState::Supported,
            scope: PromptCacheScope::Basic,
        }
    }

    pub fn unsupported() -> Self {
        Self {
            state: CapabilityState::Unsupported,
            scope: PromptCacheScope::None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ContextManagementCapability {
    #[serde(default)]
    pub thinking_preservation: CapabilityState,
    #[serde(default)]
    pub tool_result_clearing: CapabilityState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenCountingMode {
    #[default]
    Unknown,
    None,
    Rough,
    Native,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct TokenCountingCapability {
    #[serde(default)]
    pub mode: TokenCountingMode,
}

impl TokenCountingCapability {
    pub fn none() -> Self {
        Self {
            mode: TokenCountingMode::None,
        }
    }

    pub fn rough() -> Self {
        Self {
            mode: TokenCountingMode::Rough,
        }
    }

    pub fn native() -> Self {
        Self {
            mode: TokenCountingMode::Native,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_thinking_budget: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_thinking_budget: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_effort_levels: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelCapabilities {
    #[serde(default)]
    pub endpoints: EndpointCapabilities,
    #[serde(default)]
    pub modalities: ModalityCapabilities,
    #[serde(default)]
    pub features: FeatureCapabilities,
    #[serde(default)]
    pub limits: ModelLimits,
    #[serde(default)]
    pub quality: QualityGateCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses: Option<ResponsesCapabilities>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_parameters: Vec<String>,
}

fn supported_capability() -> CapabilityState {
    CapabilityState::Supported
}

fn unsupported_capability() -> CapabilityState {
    CapabilityState::Unsupported
}

/// Information about an available model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_chat_default: Option<bool>,
    #[serde(default)]
    pub capabilities: ModelCapabilities,
}

/// Errors from provider interactions.
#[derive(Debug, Clone, Serialize)]
pub struct AnthropicError {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
}

/// Anthropic-style error response wrapper.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorResponse {
    #[serde(rename = "type")]
    pub r#type: String,
    pub error: AnthropicError,
}

impl ErrorResponse {
    pub fn authentication(message: &str) -> Self {
        Self {
            r#type: "error".to_string(),
            error: AnthropicError {
                error_type: "authentication_error".to_string(),
                message: message.to_string(),
            },
        }
    }

    pub fn permission(message: &str) -> Self {
        Self {
            r#type: "error".to_string(),
            error: AnthropicError {
                error_type: "permission_error".to_string(),
                message: message.to_string(),
            },
        }
    }

    pub fn rate_limit(message: &str) -> Self {
        Self {
            r#type: "error".to_string(),
            error: AnthropicError {
                error_type: "rate_limit_error".to_string(),
                message: message.to_string(),
            },
        }
    }

    pub fn api_error(message: &str) -> Self {
        Self {
            r#type: "error".to_string(),
            error: AnthropicError {
                error_type: "api_error".to_string(),
                message: message.to_string(),
            },
        }
    }

    pub fn timeout(message: &str) -> Self {
        Self {
            r#type: "error".to_string(),
            error: AnthropicError {
                error_type: "timeout_error".to_string(),
                message: message.to_string(),
            },
        }
    }

    pub fn request_too_large(message: &str) -> Self {
        Self {
            r#type: "error".to_string(),
            error: AnthropicError {
                error_type: "request_too_large".to_string(),
                message: message.to_string(),
            },
        }
    }

    pub fn invalid_request(message: &str) -> Self {
        Self {
            r#type: "error".to_string(),
            error: AnthropicError {
                error_type: "invalid_request_error".to_string(),
                message: message.to_string(),
            },
        }
    }

    pub fn not_found(message: &str) -> Self {
        Self {
            r#type: "error".to_string(),
            error: AnthropicError {
                error_type: "not_found_error".to_string(),
                message: message.to_string(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_capabilities_serialize_canonical_shape() {
        let info = ModelInfo {
            model_id: "gpt-5.5".to_string(),
            vendor: Some("openai".to_string()),
            is_chat_default: None,
            capabilities: ModelCapabilities {
                endpoints: EndpointCapabilities {
                    anthropic_messages: CapabilityState::Unsupported,
                    openai_chat_completions: CapabilityState::Supported,
                    openai_responses: CapabilityState::Supported,
                },
                modalities: ModalityCapabilities {
                    input: InputModalities {
                        image: CapabilityState::Unknown,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                features: FeatureCapabilities {
                    streaming: CapabilityState::Supported,
                    tools: CapabilityState::Supported,
                    thinking: CapabilityState::Supported,
                    reasoning_effort: CapabilityState::Supported,
                    ..Default::default()
                },
                limits: ModelLimits {
                    context_window: Some(400_000),
                    max_output_tokens: Some(128_000),
                    reasoning_effort_levels: vec!["low".to_string(), "high".to_string()],
                    ..Default::default()
                },
                quality: QualityGateCapabilities {
                    tool_search: ToolSearchCapability::supported(
                        QualityGateHeaderKind::Anthropic1p,
                        QualityGateBetaLocation::Header,
                    ),
                    prompt_cache: PromptCacheCapability::basic(),
                    context_management: ContextManagementCapability {
                        thinking_preservation: CapabilityState::Supported,
                        tool_result_clearing: CapabilityState::Unsupported,
                    },
                    structured_outputs: CapabilityState::Supported,
                    token_counting: TokenCountingCapability::native(),
                    ..Default::default()
                },
                responses: Some(ResponsesCapabilities {
                    unsupported_parameters: vec!["max_output_tokens".to_string()],
                    ..ResponsesCapabilities::streaming_stateless(CapabilityState::Supported)
                }),
                supported_parameters: vec!["messages".to_string(), "tools".to_string()],
            },
        };

        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(
            value["capabilities"]["endpoints"]["openai_responses"],
            "supported"
        );
        assert_eq!(
            value["capabilities"]["modalities"]["input"]["image"],
            "unknown"
        );
        assert_eq!(value["capabilities"]["limits"]["context_window"], 400_000);
        assert_eq!(
            value["capabilities"]["quality"]["tool_search"]["header_kind"],
            "anthropic_1p"
        );
        assert_eq!(
            value["capabilities"]["quality"]["prompt_cache"]["scope"],
            "basic"
        );
        assert_eq!(
            value["capabilities"]["quality"]["token_counting"]["mode"],
            "native"
        );
        assert_eq!(value["capabilities"]["supported_parameters"][1], "tools");
        assert_eq!(value["capabilities"]["responses"]["streaming"], "required");
        assert_eq!(
            value["capabilities"]["responses"]["stateful"],
            "unsupported"
        );
        assert_eq!(value["capabilities"]["responses"]["storage"], "unsupported");
        assert_eq!(
            value["capabilities"]["responses"]["input_formats"][0],
            "string"
        );
        assert_eq!(
            value["capabilities"]["responses"]["unsupported_parameters"][0],
            "max_output_tokens"
        );

        let parsed: ModelInfo = serde_json::from_value(value).unwrap();
        assert!(
            parsed
                .capabilities
                .endpoints
                .openai_responses
                .is_supported()
        );
        assert_eq!(parsed.capabilities.limits.max_output_tokens, Some(128_000));
        assert_eq!(
            parsed.capabilities.responses.unwrap().streaming,
            ResponsesStreamingMode::Required
        );
        assert_eq!(
            parsed.capabilities.quality.prompt_cache.scope,
            PromptCacheScope::Basic
        );
    }
}
