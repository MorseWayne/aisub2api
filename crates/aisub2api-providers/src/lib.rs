//! Provider trait and implementations for upstream API adapters.

pub mod account;
pub mod anthropic;
pub mod chatgpt;
pub mod http;
pub mod openai;
mod openai_compat;
pub use aisub2api_engine::provider;
pub mod raw_log;
pub(crate) use aisub2api_protocol::reasoning_markers;
mod native_chat;
pub(crate) mod responses;
mod sse;
pub(crate) use aisub2api_protocol::tool_choice;

pub use http::{apply_extra_ca_certs, fmt_err_chain, fmt_reqwest_err};
pub use openai_compat::{OpenAiRequestLogInfo, openai_request_log_info};
pub use provider::{Provider, ProviderError, ProviderEvent};
pub use raw_log::{
    RawLogOptions, log_raw_api_payload, log_raw_api_payload_str, log_raw_sse_event,
    log_raw_sse_frame, log_raw_sse_named_event,
};
pub use responses::native_error as native_responses_error;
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
    let pt = config.resolve_type(provider_id);
    for name in [provider_id, pt.as_str()] {
        ProviderType::check_supported(name)
            .map_err(|e| ProviderError::InvalidRequest(e.to_string()))?;
    }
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
            .with_request_policy(UpstreamRequestPolicy::from_runtime_config(&config.runtime))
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
            .with_request_policy(UpstreamRequestPolicy::from_runtime_config(&config.runtime))
            .with_raw_log(raw_log),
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
            .chat_compatible()
            .with_raw_log(raw_log),
        )),
    }
}
