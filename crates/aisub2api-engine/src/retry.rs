//! Retry decisions are based on evidence of acceptance, never on the absence of output.
use crate::provider::ProviderError;
use aisub2api_config::settings::{
    ProviderRequestConfig, ProviderRetryConfig, ProviderRuntimeConfig,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
const MAX_SEND_ATTEMPTS: usize = 3;
const BASE_RETRY_DELAY: Duration = Duration::from_millis(200);
const MAX_RETRY_AFTER_DELAY: Duration = Duration::from_secs(5);
#[derive(Debug, Clone, Copy)]
pub struct UpstreamRequestPolicy {
    pub max_attempts: usize,
    pub attempt_timeout: Option<Duration>,
    pub base_retry_delay: Duration,
    pub connection_max_attempts: usize,
    pub connection_base_retry_delay: Duration,
    pub connection_max_retry_delay: Duration,
    pub retry_network_errors: bool,
    pub retry_timeout_errors: bool,
    pub retry_rate_limits: bool,
    pub retry_transient_statuses: bool,
}

impl Default for UpstreamRequestPolicy {
    fn default() -> Self {
        Self {
            max_attempts: MAX_SEND_ATTEMPTS,
            attempt_timeout: None,
            base_retry_delay: BASE_RETRY_DELAY,
            connection_max_attempts: MAX_SEND_ATTEMPTS,
            connection_base_retry_delay: BASE_RETRY_DELAY,
            connection_max_retry_delay: MAX_RETRY_AFTER_DELAY,
            retry_network_errors: true,
            retry_timeout_errors: true,
            retry_rate_limits: true,
            retry_transient_statuses: true,
        }
    }
}

impl UpstreamRequestPolicy {
    pub fn from_runtime_config(config: &ProviderRuntimeConfig) -> Self {
        Self::default().with_runtime_config(config)
    }

    pub fn with_runtime_config(mut self, config: &ProviderRuntimeConfig) -> Self {
        self.apply_retry_config(&config.retry);
        self.apply_request_config(&config.request);
        self
    }

    fn apply_retry_config(&mut self, retry: &ProviderRetryConfig) {
        if let Some(max_attempts) = retry.max_attempts {
            self.max_attempts = max_attempts;
            if retry.connection_max_attempts.is_none() {
                self.connection_max_attempts = max_attempts;
            }
        }
        if let Some(base_delay_ms) = retry.base_delay_ms {
            self.base_retry_delay = Duration::from_millis(base_delay_ms);
            if retry.connection_base_delay_ms.is_none() {
                self.connection_base_retry_delay = Duration::from_millis(base_delay_ms);
            }
        }
        if let Some(max_attempts) = retry.connection_max_attempts {
            self.connection_max_attempts = max_attempts;
        }
        if let Some(base_delay_ms) = retry.connection_base_delay_ms {
            self.connection_base_retry_delay = Duration::from_millis(base_delay_ms);
        }
        if let Some(max_delay_ms) = retry.connection_max_delay_ms {
            self.connection_max_retry_delay = Duration::from_millis(max_delay_ms);
        }
        if let Some(retry_network_errors) = retry.network_errors {
            self.retry_network_errors = retry_network_errors;
        }
        if let Some(retry_timeout_errors) = retry.timeout_errors {
            self.retry_timeout_errors = retry_timeout_errors;
        }
        if let Some(retry_rate_limits) = retry.rate_limits {
            self.retry_rate_limits = retry_rate_limits;
        }
        if let Some(retry_transient_statuses) = retry.transient_statuses {
            self.retry_transient_statuses = retry_transient_statuses;
        }
    }

    fn apply_request_config(&mut self, request: &ProviderRequestConfig) {
        if let Some(attempt_timeout_seconds) = request.attempt_timeout_seconds {
            self.attempt_timeout = Some(Duration::from_secs(attempt_timeout_seconds));
        }
    }

    pub fn retry_http(self, status: http::StatusCode, explicit: bool) -> bool {
        // A timeout or a broken gateway can be reported after acceptance.
        match status.as_u16() {
            429 => self.retry_rate_limits,
            408 | 504 => self.retry_timeout_errors && explicit,
            503 => self.retry_transient_statuses,
            409 | 500..=599 => self.retry_transient_statuses && explicit,
            _ => false,
        }
    }
    pub fn max_attempts(self) -> usize {
        self.max_attempts.max(1)
    }

    pub fn connection_max_attempts(self) -> usize {
        self.connection_max_attempts.max(1)
    }
}

/// The transport gets only a receiver. Dropping the last sender cancels
/// publication, including when a handler future is cancelled mid-delivery.
#[derive(Debug, Clone)]
pub struct DeliveryReceipt(tokio::sync::watch::Sender<bool>);
impl Default for DeliveryReceipt {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(false).0)
    }
}
impl DeliveryReceipt {
    pub fn commit(&self) {
        self.0.send_replace(true);
    }
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<bool> {
        self.0.subscribe()
    }
}

/// Clones share the same physical send counter, including transport fallback.
/// Per-connection timing stays local to the currently active adapter.
#[derive(Debug, Clone)]
pub struct UpstreamRetryBudget {
    pub delivery: DeliveryReceipt,
    blocked: Arc<AtomicBool>,
    recoveries: Arc<AtomicUsize>,
    policy: UpstreamRequestPolicy,
    attempts: Arc<AtomicUsize>,
    connection_attempts: usize,
    pub last_attempt_elapsed_ms: u64,
}

impl UpstreamRetryBudget {
    pub fn new(policy: UpstreamRequestPolicy) -> Self {
        Self {
            policy,
            attempts: Default::default(),
            blocked: Default::default(),
            recoveries: Default::default(),
            delivery: Default::default(),
            connection_attempts: 0,
            last_attempt_elapsed_ms: 0,
        }
    }

    pub fn attempt_count(&self) -> usize {
        self.attempts.load(Ordering::Acquire)
    }
    pub fn can_replay(&self, error: &ProviderError) -> bool {
        self.has_request_attempts_remaining()
            && !error.upstream_metadata().is_some_and(|m| {
                m.headers.iter().any(|h| {
                    h.name.eq_ignore_ascii_case("x-should-retry")
                        && h.value.trim().eq_ignore_ascii_case("false")
                })
            })
    }
    pub fn has_request_attempts_remaining(&self) -> bool {
        !self.blocked.load(Ordering::Acquire)
            && self.attempts.load(Ordering::Acquire) < self.policy.max_attempts()
    }

    pub fn deny_replay(&self) {
        self.blocked.store(true, Ordering::Release)
    }

    pub fn begin(&self) -> Result<usize, ProviderError> {
        if !self.blocked.load(Ordering::Acquire)
            && let Ok(id) = self
                .attempts
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < self.policy.max_attempts()).then_some(n + 1)
                })
        {
            return Ok(id + 1);
        }
        Err(ProviderError::ServiceUnavailable(
            "upstream attempt budget exhausted".into(),
        ))
    }

    pub fn overload_retry_delay(&self, error: &ProviderError) -> Option<Duration> {
        let ProviderError::Overloaded { retry_after, .. } = error.without_upstream_metadata()
        else {
            return None;
        };
        if !self.can_replay(error) {
            return None;
        }
        // Delivery via SSE does not make a 500 or a gateway timeout safe
        // to repeat. An explicit overload rejection has its own wire code.
        let meta = error.upstream_metadata()?;
        let explicit = meta.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("x-should-retry")
                && h.value.trim().eq_ignore_ascii_case("true")
        });
        let status = match meta.status {
            400..=599 => http::StatusCode::from_u16(meta.status).ok()?,
            _ if meta.code.as_deref() == Some("server_is_overloaded") => {
                http::StatusCode::SERVICE_UNAVAILABLE
            }
            _ => http::StatusCode::INTERNAL_SERVER_ERROR,
        };
        if !self.policy.retry_http(status, explicit) {
            return None;
        }

        let delay = retry_after.map(Duration::from_secs).unwrap_or_else(|| {
            self.policy
                .base_retry_delay
                .saturating_mul(self.attempts.load(Ordering::Acquire) as u32)
        });
        (delay <= MAX_RETRY_AFTER_DELAY).then_some(delay)
    }
}

pub fn connection_retry_delay(attempt: usize, policy: UpstreamRequestPolicy) -> Duration {
    let exponent = u32::try_from(attempt.saturating_sub(1)).unwrap_or(u32::MAX);
    let multiplier = 2_u32.checked_pow(exponent).unwrap_or(u32::MAX);
    policy
        .connection_base_retry_delay
        .saturating_mul(multiplier)
        .min(policy.connection_max_retry_delay)
}

/// Only explicit, pre-output rejections may change the transport or the
/// request encoding. Each recovery is available at most once across adapters.
#[derive(Clone, Copy, Debug)]
pub enum Recovery {
    Authentication,
    UnsupportedCompression,
    UnknownParent,
    TransportRejected,
}

pub enum Attempt {
    NotConnected,
    Rejected(Option<Duration>),
    Ambiguous,
    Accepted,
}

impl UpstreamRetryBudget {
    pub fn policy(&self) -> UpstreamRequestPolicy {
        self.policy
    }
    pub fn recover(&self, cause: Recovery, error: Option<&ProviderError>) -> bool {
        if !self.has_request_attempts_remaining() || error.is_some_and(|e| !self.can_replay(e)) {
            return false;
        }
        let flag = 1 << cause as usize;
        self.recoveries.fetch_or(flag, Ordering::AcqRel) & flag == 0
    }
    pub fn reserve_refresh(&self) -> bool {
        self.recover(Recovery::Authentication, None)
    }

    /// The adapter submits one request per invocation and classifies transport
    /// evidence. Neither the HTTP client nor its caller owns the retry loop.
    pub async fn drive<T, S, R>(
        &mut self,
        mut send: impl FnMut(usize) -> S,
        mut observe_retry: impl FnMut(Result<T, ProviderError>, u64, usize, usize) -> R,
    ) -> Result<T, ProviderError>
    where
        S: Future<Output = (Result<T, ProviderError>, Attempt)>,
        R: Future<Output = Result<(), ProviderError>>,
    {
        loop {
            let id = self.begin()?;
            let start = tokio::time::Instant::now();
            let (result, decision) = send(id).await;
            self.last_attempt_elapsed_ms = start.elapsed().as_millis() as u64;
            let Some((attempt, max, delay)) = self.record(decision) else {
                return result;
            };
            observe_retry(result, self.last_attempt_elapsed_ms, attempt, max).await?;
            tokio::time::sleep(delay).await;
        }
    }
    pub fn record(&mut self, attempt: Attempt) -> Option<(usize, usize, Duration)> {
        let policy = self.policy;
        if matches!(attempt, Attempt::NotConnected) {
            self.connection_attempts += 1;
            return (self.has_request_attempts_remaining()
                && policy.retry_network_errors
                && self.connection_attempts < policy.connection_max_attempts())
            .then(|| {
                (
                    self.connection_attempts,
                    policy.connection_max_attempts(),
                    connection_retry_delay(self.connection_attempts, policy),
                )
            });
        }
        if matches!(attempt, Attempt::Ambiguous) {
            self.deny_replay();
        }
        let Attempt::Rejected(delay) = attempt else {
            return None;
        };
        if !self.has_request_attempts_remaining() {
            return None;
        }
        let delay = delay.unwrap_or_else(|| {
            policy
                .base_retry_delay
                .saturating_mul(self.attempts.load(Ordering::Acquire) as u32)
        });
        (delay <= MAX_RETRY_AFTER_DELAY).then_some((
            self.attempts.load(Ordering::Acquire),
            policy.max_attempts(),
            delay,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cloned_budget_cannot_repeat_recovery_or_bypass_exhaustion() {
        let b = UpstreamRetryBudget::new(Default::default());
        assert_eq!(b.begin().unwrap(), 1);
        assert!(b.reserve_refresh());
        assert!(!b.clone().reserve_refresh());
        assert_eq!(b.clone().begin().unwrap(), 2);
        assert!(b.recover(Recovery::UnsupportedCompression, None));
        assert_eq!(b.begin().unwrap(), 3);
        assert!(!b.clone().recover(Recovery::TransportRejected, None));
        assert!(b.begin().is_err());
    }
    #[test]
    fn ambiguous_send_is_never_replayed() {
        let mut b = UpstreamRetryBudget::new(UpstreamRequestPolicy::default());
        b.begin().unwrap();
        assert!(b.record(Attempt::Ambiguous).is_none());
        assert!(b.clone().begin().is_err());
    }
    #[test]
    fn rejection_and_stream_overload_share_one_budget() {
        let mut b = UpstreamRetryBudget::new(UpstreamRequestPolicy {
            max_attempts: 2,
            ..Default::default()
        });
        b.begin().unwrap();
        assert!(b.record(Attempt::Rejected(None)).is_some());
        b.clone().begin().unwrap();
        assert!(b.record(Attempt::Accepted).is_none());
        assert!(!b.reserve_refresh());
        assert!(
            b.overload_retry_delay(&ProviderError::Overloaded {
                message: "busy".into(),
                retry_after: None
            })
            .is_none()
        );
    }
}
