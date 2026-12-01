use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, RwLock};
use tokio::time::sleep;
use tracing::{error, info, warn};

use crate::account::{contains_credential, read_record, write_private_file};
use crate::http::{fmt_reqwest_err, read_upstream_response_json, read_upstream_response_text};
use crate::provider::ProviderError;

const GITHUB_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const GITHUB_SCOPES: &str = "read:user";
const GITHUB_DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const GITHUB_ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const COPILOT_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
const GITHUB_USER_URL: &str = "https://api.github.com/user";
const IDENTITY_FILE: &str = "github_identity.json";

#[derive(Deserialize)]
struct GitHubUser {
    login: String,
}

#[derive(Deserialize, Serialize)]
struct CachedGitHubIdentity {
    // Bind the sidecar to the plaintext legacy token file, including when an
    // older executable replaces that file without knowing about the sidecar.
    token_sha256: String,
    login: String,
}

fn github_identity(token: &str, login: String) -> Option<CachedGitHubIdentity> {
    // Fail closed on terminal controls, whitespace, credential-shaped strings,
    // and unbounded display values. Never fall back to displaying the token.
    if !(1..=39).contains(&login.len()) || contains_credential(&login, &[token]) {
        return None;
    }
    // GitHub.com Enterprise Managed Users append _<3–8 alphanumeric shortcode>.
    let name = match login.split_once('_') {
        Some((name, code))
            if (3..=8).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            name
        }
        Some(_) => return None,
        None => &login,
    };
    if name.is_empty()
        || name.starts_with('-')
        || name.ends_with('-')
        || name.contains("--")
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    Some(CachedGitHubIdentity {
        token_sha256: format!("{:x}", Sha256::digest(token.as_bytes())),
        login,
    })
}

const POLL_INTERVAL_SECS: u64 = 5;
const MAX_POLL_ATTEMPTS: u32 = 60;
const DEVICE_CODE_REQUEST_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopilotToken {
    pub token: String,
    pub expires_at: i64,
    pub refresh_in: i64,
}

#[derive(Debug, Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval: u64,
}

/// Public device code info returned to callers for display.
#[derive(Debug, Clone)]
pub struct DeviceCodeInfo {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum AccessTokenResponse {
    Success {
        access_token: String,
        #[allow(dead_code)]
        token_type: String,
        #[allow(dead_code)]
        scope: String,
    },
    Error {
        error: String,
        #[serde(rename = "error_description")]
        #[allow(dead_code)]
        error_description: Option<String>,
        interval: Option<u64>,
    },
}

/// Manages GitHub OAuth Device Flow and Copilot token lifecycle.
pub struct CopilotAuth {
    github_token: RwLock<Option<String>>,
    copilot_token: RwLock<Option<CopilotToken>>,
    token_refresh_lock: Mutex<()>,
    token_dir: PathBuf,
    http_client: Client,
    oauth_app: String,
    max_response_body_bytes: u64,
}

impl CopilotAuth {
    /// Create a new auth manager.  Loads persisted GitHub token if available.
    pub async fn new(
        http_client: Client,
        oauth_app: &str,
        max_response_body_bytes: u64,
    ) -> Result<Arc<Self>, ProviderError> {
        let token_dir = Self::token_dir();
        fs::create_dir_all(&token_dir)
            .map_err(|e| ProviderError::Network(format!("failed to create token dir: {e}")))?;

        let github_token = Self::load_github_token(&token_dir);

        let auth = Arc::new(Self {
            github_token: RwLock::new(github_token),
            copilot_token: RwLock::new(None),
            token_refresh_lock: Mutex::new(()),
            token_dir,
            http_client,
            oauth_app: oauth_app.to_string(),
            max_response_body_bytes,
        });

        if auth.github_token.read().await.is_some() {
            info!("Loaded existing GitHub token from disk");
            match auth.refresh_copilot_token().await {
                Ok(_) => info!("Copilot token refreshed"),
                Err(e) => warn!("Failed initial Copilot token refresh: {e}"),
            }
        }

        Ok(auth)
    }

    pub(crate) fn cached_account_in(dir: &Path) -> io::Result<Option<String>> {
        let token = read_record(&Self::github_token_path(dir), 64 * 1024)?;
        let token = token.trim();
        if token.is_empty() {
            return Err(io::ErrorKind::NotFound.into());
        }
        // A missing/invalid sidecar is an unknown identity, not a missing grant.
        let identity: Option<CachedGitHubIdentity> = read_record(&dir.join(IDENTITY_FILE), 1024)
            .ok()
            .and_then(|body| serde_json::from_str(&body).ok());
        Ok(identity.and_then(|cached| {
            let validated = github_identity(token, cached.login)?;
            (cached.token_sha256 == validated.token_sha256).then(|| format!("@{}", validated.login))
        }))
    }

    pub(crate) fn token_dir() -> PathBuf {
        aisub2api_config::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("copilot")
    }

    fn github_token_path(dir: &Path) -> PathBuf {
        dir.join("github_token")
    }

    fn load_github_token(dir: &Path) -> Option<String> {
        let path = Self::github_token_path(dir);
        fs::read_to_string(&path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    async fn store_github_grant(&self, token: &str, user_url: &str) {
        let identity_path = self.token_dir.join(IDENTITY_FILE);
        {
            let mut current = self.github_token.write().await;
            if current.as_deref() != Some(token) {
                self.copilot_token.write().await.take();
            }
            *current = Some(token.to_string());
            let _ = fs::remove_file(&identity_path);
            if let Err(e) = write_private_file(&Self::github_token_path(&self.token_dir), token) {
                error!("Failed to save GitHub token: {e}");
                return;
            }
        }

        // The grant is already usable. Make exactly one short, optional profile
        // request during login, not on provider startup, token refresh or UI read.
        let Ok(response) = self
            .http_client
            .get(user_url)
            .bearer_auth(token)
            .header("User-Agent", "aisub2api")
            .header("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(1))
            .send()
            .await
        else {
            return;
        };
        if !response.status().is_success() {
            return;
        }
        let Ok(user) = read_upstream_response_json::<GitHubUser>(
            response,
            self.max_response_body_bytes.min(32 * 1024),
            "invalid GitHub profile",
        )
        .await
        else {
            return;
        };
        let Some(identity) = github_identity(token, user.login) else {
            return;
        };
        if Self::load_github_token(&self.token_dir).as_deref() == Some(token)
            && let Ok(body) = serde_json::to_string(&identity)
        {
            let _ = write_private_file(&identity_path, &body);
        }
    }

    /// Check if we have a valid GitHub token.
    pub async fn has_github_token(&self) -> bool {
        self.github_token.read().await.is_some()
    }

    async fn reload_github_token_from_disk(&self) -> bool {
        let Some(token) = Self::load_github_token(&self.token_dir) else {
            return false;
        };

        let mut current = self.github_token.write().await;
        if current.as_deref() == Some(token.as_str()) {
            return true;
        }

        *current = Some(token);
        info!("Reloaded GitHub token from disk");
        true
    }

    /// Request a device code from GitHub and return info for display.
    /// Caller should show the URL + user_code to the user, then call
    /// `complete_device_code` to poll for completion.
    pub async fn start_device_code(&self) -> Result<DeviceCodeInfo, ProviderError> {
        let resp = self.request_device_code().await?;
        Ok(DeviceCodeInfo {
            device_code: resp.device_code,
            user_code: resp.user_code,
            verification_uri: resp.verification_uri,
            interval: resp.interval,
        })
    }

    /// Poll GitHub until the user authorizes the device code.
    /// Returns the GitHub access token on success.
    pub async fn complete_device_code(
        &self,
        info: &DeviceCodeInfo,
    ) -> Result<String, ProviderError> {
        let dc = DeviceCodeResponse {
            device_code: info.device_code.clone(),
            user_code: info.user_code.clone(),
            verification_uri: info.verification_uri.clone(),
            interval: info.interval,
        };
        self.poll_for_token(&dc).await
    }

    /// Run the GitHub OAuth Device Flow interactively.
    /// Returns the GitHub access token.
    pub async fn run_device_flow(&self) -> Result<String, ProviderError> {
        info!("Starting GitHub OAuth device flow...");

        let device_code = self.request_device_code().await?;

        eprintln!();
        eprintln!("╔══════════════════════════════════════════════════════════╗");
        eprintln!("║  Copilot Authentication Required                         ║");
        eprintln!("╠══════════════════════════════════════════════════════════╣");
        eprintln!("║  Please visit: {}  ║", device_code.verification_uri);
        eprintln!(
            "║  Enter code:   {}                                  ║",
            device_code.user_code
        );
        eprintln!("╚══════════════════════════════════════════════════════════╝");
        eprintln!();

        self.poll_for_token(&device_code).await
    }

    async fn request_device_code(&self) -> Result<DeviceCodeResponse, ProviderError> {
        let client = &self.http_client;
        for attempt in 1..=DEVICE_CODE_REQUEST_ATTEMPTS {
            let resp = client
                .post(GITHUB_DEVICE_CODE_URL)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .json(&serde_json::json!({
                    "client_id": GITHUB_CLIENT_ID,
                    "scope": GITHUB_SCOPES,
                }))
                .send()
                .await;

            let resp = match resp {
                Ok(resp) => resp,
                Err(e) => {
                    let err = fmt_reqwest_err(&e);
                    if attempt == DEVICE_CODE_REQUEST_ATTEMPTS {
                        return Err(ProviderError::Network(format!(
                            "device code request failed after {attempt} attempts: {err}"
                        )));
                    }
                    warn!(
                        "device code request failed (attempt {attempt}/{DEVICE_CODE_REQUEST_ATTEMPTS}): {err}; retrying"
                    );
                    sleep(Duration::from_millis(500 * u64::from(attempt))).await;
                    continue;
                }
            };

            if !resp.status().is_success() {
                let body = read_upstream_response_text(resp, self.max_response_body_bytes)
                    .await
                    .unwrap_or_default();
                return Err(ProviderError::Authentication(format!(
                    "device code request rejected: {body}"
                )));
            }

            return read_upstream_response_json(
                resp,
                self.max_response_body_bytes,
                "invalid device code response",
            )
            .await;
        }

        unreachable!("device code request loop must return");
    }

    async fn poll_for_token(&self, dc: &DeviceCodeResponse) -> Result<String, ProviderError> {
        let client = &self.http_client;
        let mut poll_interval = Duration::from_secs(dc.interval.max(POLL_INTERVAL_SECS));

        for attempt in 0..MAX_POLL_ATTEMPTS {
            sleep(poll_interval).await;

            let resp = client
                .post(GITHUB_ACCESS_TOKEN_URL)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .json(&serde_json::json!({
                    "client_id": GITHUB_CLIENT_ID,
                    "device_code": dc.device_code,
                    "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                }))
                .send()
                .await
                .map_err(|e| {
                    ProviderError::Network(format!("token poll failed: {}", fmt_reqwest_err(&e)))
                })?;

            let body_text = read_upstream_response_text(resp, self.max_response_body_bytes).await?;
            let parsed: AccessTokenResponse = serde_json::from_str(&body_text)
                .map_err(|e| ProviderError::Network(format!("invalid token response: {e}")))?;

            match parsed {
                AccessTokenResponse::Success { access_token, .. } => {
                    self.store_github_grant(&access_token, GITHUB_USER_URL)
                        .await;
                    info!("GitHub OAuth device flow completed successfully");
                    return Ok(access_token);
                }
                AccessTokenResponse::Error {
                    error, interval, ..
                } => {
                    if error == "authorization_pending" {
                        info!(
                            "Waiting for authorization... (attempt {}/{})",
                            attempt + 1,
                            MAX_POLL_ATTEMPTS
                        );
                        continue;
                    }
                    if error == "slow_down" {
                        poll_interval = slow_down_poll_interval(poll_interval, interval);
                        continue;
                    }
                    if error == "expired_token" {
                        return Err(ProviderError::Authentication(
                            "device code expired, please restart authentication".to_string(),
                        ));
                    }
                    return Err(ProviderError::Authentication(format!(
                        "authorization failed: {error}"
                    )));
                }
            }
        }

        Err(ProviderError::Authentication(
            "authorization timed out, please try again".to_string(),
        ))
    }

    /// Exchange the GitHub token for a Copilot token.
    pub async fn refresh_copilot_token(&self) -> Result<(), ProviderError> {
        let _refresh_guard = self.token_refresh_lock.lock().await;
        self.refresh_copilot_token_inner().await
    }

    async fn refresh_copilot_token_inner(&self) -> Result<(), ProviderError> {
        let github_token = self
            .github_token
            .read()
            .await
            .clone()
            .ok_or_else(|| ProviderError::Authentication("no GitHub token".to_string()))?;

        if self.oauth_app == "opencode" {
            let expiry = chrono::Utc::now().timestamp() + 3600;
            let mut token = self.copilot_token.write().await;
            *token = Some(CopilotToken {
                token: github_token,
                expires_at: expiry,
                refresh_in: 1800,
            });
            return Ok(());
        }

        let client = &self.http_client;
        let resp = client
            .get(COPILOT_TOKEN_URL)
            .header("Authorization", format!("token {github_token}"))
            .header("Accept", "application/json")
            .header("User-Agent", "GitHubCopilotChat/0.46.0")
            .header("editor-version", "vscode/1.118.0")
            .send()
            .await
            .map_err(|e| {
                ProviderError::Network(format!(
                    "copilot token request failed: {}",
                    fmt_reqwest_err(&e)
                ))
            })?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = read_upstream_response_text(resp, self.max_response_body_bytes)
                .await
                .unwrap_or_default();

            if status == 401 {
                let mut token = self.github_token.write().await;
                *token = None;
                let path = Self::github_token_path(&self.token_dir);
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(self.token_dir.join(IDENTITY_FILE));
                return Err(ProviderError::Authentication(
                    "GitHub token expired, please re-authenticate".to_string(),
                ));
            }

            return Err(ProviderError::UpstreamError { status, body });
        }

        let data: Value = read_upstream_response_json(
            resp,
            self.max_response_body_bytes,
            "invalid copilot token response",
        )
        .await?;

        let token_str = data["token"]
            .as_str()
            .ok_or_else(|| {
                ProviderError::Network("copilot token missing 'token' field".to_string())
            })?
            .to_string();
        let expires_at = data["expires_at"].as_i64().unwrap_or(0);
        let refresh_in = data["refresh_in"].as_i64().unwrap_or(1500);

        let mut token = self.copilot_token.write().await;
        *token = Some(CopilotToken {
            token: token_str,
            expires_at,
            refresh_in,
        });

        info!(
            "Copilot token refreshed (expires in {}s, refresh in {}s)",
            expires_at - chrono::Utc::now().timestamp(),
            refresh_in
        );

        Ok(())
    }

    /// Get a valid Copilot token, refreshing if needed.
    pub async fn get_token(&self) -> Result<String, ProviderError> {
        if !self.has_github_token().await {
            self.reload_github_token_from_disk().await;
        }

        if self.has_github_token().await && !self.copilot_token_needs_refresh().await {
            return self.current_copilot_token().await;
        }

        let _refresh_guard = self.token_refresh_lock.lock().await;

        if !self.has_github_token().await {
            self.reload_github_token_from_disk().await;
        }

        if !self.has_github_token().await {
            let _token = self.run_device_flow().await?;
            self.refresh_copilot_token_inner().await?;
            return self.current_copilot_token().await;
        }

        if self.copilot_token_needs_refresh().await
            && let Err(e) = self.refresh_copilot_token_inner().await
        {
            warn!("Failed to refresh Copilot token: {e}");
            if let Some(token) = self.current_unexpired_copilot_token().await {
                return Ok(token);
            }
            return Err(e);
        }

        self.current_copilot_token().await
    }

    async fn copilot_token_needs_refresh(&self) -> bool {
        let ct = self.copilot_token.read().await;
        ct.as_ref().is_none_or(|t| {
            let now = chrono::Utc::now().timestamp();
            now + t.refresh_in >= t.expires_at
        })
    }

    async fn current_unexpired_copilot_token(&self) -> Option<String> {
        let ct = self.copilot_token.read().await;
        ct.as_ref().and_then(|t| {
            let now = chrono::Utc::now().timestamp();
            (now < t.expires_at).then(|| t.token.clone())
        })
    }

    async fn current_copilot_token(&self) -> Result<String, ProviderError> {
        self.copilot_token
            .read()
            .await
            .as_ref()
            .map(|t| t.token.clone())
            .ok_or_else(|| ProviderError::Authentication("no copilot token".to_string()))
    }
}

fn slow_down_poll_interval(current: Duration, server_interval: Option<u64>) -> Duration {
    server_interval
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| current + Duration::from_secs(5))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth_with_token(token: Option<CopilotToken>) -> CopilotAuth {
        CopilotAuth {
            github_token: RwLock::new(Some("github-token".to_string())),
            copilot_token: RwLock::new(token),
            token_refresh_lock: Mutex::new(()),
            token_dir: PathBuf::new(),
            http_client: Client::new(),
            oauth_app: "vscode".to_string(),
            max_response_body_bytes: 1024 * 1024,
        }
    }

    #[tokio::test]
    async fn copilot_token_refresh_state_uses_refresh_window() {
        let now = chrono::Utc::now().timestamp();
        let fresh = auth_with_token(Some(CopilotToken {
            token: "fresh".to_string(),
            expires_at: now + 3600,
            refresh_in: 1500,
        }));
        let stale = auth_with_token(Some(CopilotToken {
            token: "stale".to_string(),
            expires_at: now + 1200,
            refresh_in: 1500,
        }));
        let missing = auth_with_token(None);

        assert!(!fresh.copilot_token_needs_refresh().await);
        assert!(stale.copilot_token_needs_refresh().await);
        assert!(missing.copilot_token_needs_refresh().await);
    }

    #[tokio::test]
    async fn current_unexpired_copilot_token_rejects_expired_token() {
        let now = chrono::Utc::now().timestamp();
        let valid = auth_with_token(Some(CopilotToken {
            token: "valid".to_string(),
            expires_at: now + 60,
            refresh_in: 1500,
        }));
        let expired = auth_with_token(Some(CopilotToken {
            token: "expired".to_string(),
            expires_at: now - 1,
            refresh_in: 1500,
        }));

        assert_eq!(
            valid.current_unexpired_copilot_token().await.as_deref(),
            Some("valid")
        );
        assert_eq!(expired.current_unexpired_copilot_token().await, None);
    }

    #[tokio::test]
    async fn login_profile_is_optional_and_bound_to_the_persisted_github_grant() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/user", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (status, body) in [
                (
                    "200 OK",
                    r#"{"login":"octo-user","email":"private@example.com"}"#,
                ),
                ("403 Forbidden", r#"{"message":"not available"}"#),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0; 2048];
                let count = stream.read(&mut buf).await.unwrap();
                assert!(buf[..count].starts_with(b"GET /user "));
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let mut auth = auth_with_token(None);
        auth.token_dir = dir.clone();
        auth.http_client = Client::builder().no_proxy().build().unwrap();
        auth.store_github_grant("first-fake-secret", &url).await;
        assert_eq!(
            CopilotAuth::cached_account_in(&dir).unwrap().as_deref(),
            Some("@octo-user")
        );
        let path = dir.join(IDENTITY_FILE);
        let metadata = fs::read_to_string(&path).unwrap();
        assert!(!metadata.contains("first-fake-secret"));
        assert!(!metadata.contains("private@example.com"));
        let token_path = CopilotAuth::github_token_path(&dir);
        assert_eq!(
            fs::read_to_string(&token_path).unwrap(),
            "first-fake-secret"
        );
        fs::write(&token_path, "legacy-writer-switched-owner").unwrap();
        assert_eq!(CopilotAuth::cached_account_in(&dir).unwrap(), None);

        auth.store_github_grant("next-grant", &url).await;
        assert_eq!(
            auth.github_token.read().await.as_deref(),
            Some("next-grant")
        );
        assert_eq!(fs::read_to_string(&token_path).unwrap(), "next-grant");
        assert_eq!(CopilotAuth::cached_account_in(&dir).unwrap(), None);
        assert!(!path.exists());
        server.await.unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn github_identity_accepts_enterprise_managed_user_shortcodes() {
        let login = "octo-engineer_acme42";
        assert_eq!(
            github_identity("synthetic-grant", login.into())
                .unwrap()
                .login,
            login
        );
        for invalid in [
            "_acme",
            "octo_ab",
            "octo_abcdefghi",
            "octo_a_b",
            "octo_a-b",
            "gho_acme",
            "sk-test_acme",
        ] {
            assert!(github_identity("synthetic-grant", invalid.into()).is_none());
        }
    }

    #[test]
    fn github_identity_rejects_token_echo_and_unsafe_labels() {
        for login in [
            "",
            "fake-token",
            "ghp_bad",
            "a\u{1b}[2J",
            "a\nuser",
            "octo\u{202e}pwd",
            "host/path",
            "-bad",
        ] {
            assert!(github_identity("fake-token", login.to_string()).is_none());
        }
        assert!(github_identity("fake-token", "x".repeat(40)).is_none());
    }

    #[test]
    fn slow_down_poll_interval_uses_server_interval_or_rfc_increment() {
        assert_eq!(
            slow_down_poll_interval(Duration::from_secs(5), Some(9)),
            Duration::from_secs(9)
        );
        assert_eq!(
            slow_down_poll_interval(Duration::from_secs(5), None),
            Duration::from_secs(10)
        );
        assert_eq!(
            slow_down_poll_interval(Duration::from_secs(5), Some(0)),
            Duration::from_secs(10)
        );
    }
}
