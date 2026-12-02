//! Provider trait and implementations for upstream API adapters.

pub mod account;
pub mod anthropic;
mod chat_completions;
pub mod chatgpt;
pub mod copilot;
pub mod http;
pub mod openai;
mod openai_compat;
pub mod provider;
pub mod raw_log;
mod reasoning_markers;
pub(crate) mod responses;
mod sse;
mod tool_args;
mod tool_choice;

pub use http::{apply_extra_ca_certs, fmt_err_chain, fmt_reqwest_err};
pub use openai_compat::{OpenAiRequestLogInfo, openai_request_log_info};
pub use provider::{
    NativeProviderEvent, NativeResponsesRequest, NativeResponsesResponse, Provider, ProviderError,
    ProviderEvent,
};
pub use raw_log::{
    RawLogOptions, log_raw_api_payload, log_raw_api_payload_str, log_raw_sse_event,
    log_raw_sse_frame, log_raw_sse_named_event,
};
pub use responses::native_failure_metadata as native_responses_failure_metadata;

use std::sync::Arc;

use aisub2api_config::Settings;
use aisub2api_config::settings::{ProviderConfig, ProviderType};

use crate::http::{ResponsePayloadLimits, UpstreamRequestPolicy};

/// Create a provider instance from config.
pub async fn create_provider(
    provider_id: &str,
    config: &ProviderConfig,
    settings: &Settings,
) -> Result<Arc<dyn Provider>, ProviderError> {
    let pt = config
        .provider_type
        .clone()
        .unwrap_or_else(|| ProviderType::parse(provider_id));

    let raw_log = RawLogOptions::from_settings(settings);

    match pt {
        ProviderType::OpenAI => Ok(Arc::new(
            openai::OpenAiProvider::new(
                provider_id,
                &config.api_key,
                &config.base_url,
                &config.proxy,
                settings.http.connect_timeout,
                settings.http.read_timeout,
                &settings.http.extra_ca_certs,
                UpstreamRequestPolicy::from_runtime_config(&config.runtime),
                config.runtime.clone(),
                ResponsePayloadLimits::from_settings(settings),
            )?
            .with_raw_log(raw_log),
        )),
        ProviderType::Anthropic => Ok(Arc::new(
            anthropic::AnthropicProvider::new(
                provider_id,
                &config.api_key,
                &config.base_url,
                &config.proxy,
                settings.http.connect_timeout,
                settings.http.read_timeout,
                &settings.http.extra_ca_certs,
                ResponsePayloadLimits::from_settings(settings),
            )?
            .with_raw_log(raw_log),
        )),
        ProviderType::CustomAnthropic(_) => Ok(Arc::new(
            anthropic::AnthropicProvider::new(
                provider_id,
                &config.api_key,
                &config.base_url,
                &config.proxy,
                settings.http.connect_timeout,
                settings.http.read_timeout,
                &settings.http.extra_ca_certs,
                ResponsePayloadLimits::from_settings(settings),
            )?
            .with_raw_log(raw_log),
        )),
        ProviderType::Copilot => Ok(Arc::new(
            copilot::CopilotProvider::new(provider_id, config, settings).await?,
        )),
        ProviderType::ChatGPT => Ok(Arc::new(
            chatgpt::ChatGptProvider::new(provider_id, config, settings).await?,
        )),
        ProviderType::OpenRouter | ProviderType::Google | ProviderType::Custom(_) => Ok(Arc::new(
            openai::OpenAiProvider::new(
                provider_id,
                &config.api_key,
                &config.base_url,
                &config.proxy,
                settings.http.connect_timeout,
                settings.http.read_timeout,
                &settings.http.extra_ca_certs,
                UpstreamRequestPolicy::from_runtime_config(&config.runtime),
                config.runtime.clone(),
                ResponsePayloadLimits::from_settings(settings),
            )?
            .with_raw_log(raw_log),
        )),
    }
}
