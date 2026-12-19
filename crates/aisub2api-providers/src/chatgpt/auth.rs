use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock};
use tokio::time::sleep;
use tracing::{info, warn};

use crate::account::{contains_credential, read_record, write_private_file};
use crate::http::{fmt_reqwest_err, map_upstream_response, read_upstream_response_json};
use crate::provider::ProviderError;

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const ISSUER: &str = "https://auth.openai.com";
const DEVICE_AUTHORIZE_URL: &str = "https://auth.openai.com/codex/device";
const DEVICE_USER_CODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
const DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const DEFAULT_EXPIRES_IN: i64 = 3600;
const TOKEN_REFRESH_MARGIN_SECS: i64 = 60;
const MAX_DEVICE_POLL_ATTEMPTS: u32 = 60;
const CHATGPT_AUTH_NEEDED_MESSAGE: &str = "ChatGPT authentication required; run `aisub2api provider login chatgpt` in an interactive terminal";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatGptToken {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Display metadata only. Legacy `masked_email` fields are intentionally ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DeviceCodeInfo {
    pub device_auth_id: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
}

#[derive(Debug, Deserialize)]
struct DeviceCodeResponse {
    device_auth_id: String,
    user_code: String,
    interval: Value,
}

#[derive(Debug, Deserialize)]
struct DeviceTokenResponse {
    authorization_code: String,
    code_verifier: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(default)]
    id_token: Option<String>,
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

struct Grant {
    token: RwLock<Option<ChatGptToken>>,
    revision: AtomicU64,
    disk: bool,
    refresh: Mutex<()>,
}

impl Grant {
    fn new(token: Option<ChatGptToken>, disk: bool) -> Arc<Self> {
        Arc::new(Self {
            token: RwLock::new(token),
            revision: AtomicU64::new(0),
            disk,
            refresh: Mutex::new(()),
        })
    }
    /// Reloaded providers can have different HTTP settings while still sharing
    /// a refresh token. Retire this state when its last provider is dropped.
    fn for_dir(dir: &Path) -> Arc<Self> {
        use std::{
            collections::HashMap,
            sync::{LazyLock, Weak},
        };
        static GRANTS: LazyLock<std::sync::Mutex<HashMap<PathBuf, Weak<Grant>>>> =
            LazyLock::new(Default::default);
        let mut grants = GRANTS.lock().expect("grant registry");
        grants.retain(|_, g| g.strong_count() > 0);
        if let Some(grant) = grants.get(dir).and_then(Weak::upgrade) {
            return grant;
        }
        let grant = Self::new(None, true);
        grants.insert(dir.into(), Arc::downgrade(&grant));
        grant
    }
}

pub struct ChatGptAuth {
    grant: Arc<Grant>,
    token_dir: PathBuf,
    http_client: Client,
    max_response_body_bytes: u64,
}

impl ChatGptAuth {
    #[cfg(test)]
    pub(super) fn for_test() -> Arc<Self> {
        Self::for_test_with_token(None)
    }

    #[cfg(test)]
    pub(super) fn for_test_with_token(token: Option<ChatGptToken>) -> Arc<Self> {
        Arc::new(Self {
            grant: Grant::new(token, false),
            token_dir: std::env::temp_dir()
                .join(format!("aisub2api-auth-{}", uuid::Uuid::new_v4())),
            http_client: Client::new(),
            max_response_body_bytes: 1024 * 1024,
        })
    }

    pub async fn new(
        http_client: Client,
        max_response_body_bytes: u64,
    ) -> Result<Arc<Self>, ProviderError> {
        let token_dir = Self::token_dir();
        fs::create_dir_all(&token_dir)
            .map_err(|e| ProviderError::Network(format!("failed to create token dir: {e}")))?;

        let auth = Arc::new(Self {
            grant: Grant::for_dir(&token_dir),
            token_dir,
            http_client,
            max_response_body_bytes,
        });

        auth.sync_revision().await;
        if auth.grant.token.read().await.is_some() {
            info!("Loaded existing ChatGPT token from disk");
        }

        Ok(auth)
    }

    pub(crate) fn cached_account_in(dir: &Path) -> io::Result<Option<String>> {
        let body = read_record(&Self::token_path(dir), 256 * 1024)?;
        let token: ChatGptToken = serde_json::from_str(&body)?;
        let claims = decode_claims(&token.access_token);
        let credentials = [token.access_token.as_str(), token.refresh_token.as_str()];
        let claim_id = claims.as_ref().and_then(extract_account_id_from_claims);
        Ok(token.display_email(claims.as_ref()).or_else(|| {
            [token.account_id.as_deref(), claim_id.as_deref()]
                .into_iter()
                .flatten()
                .find(|id| valid_account_id(id) && !contains_credential(id, &credentials))
                .map(str::to_owned)
        }))
    }

    pub(crate) fn token_dir() -> PathBuf {
        aisub2api_config::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("chatgpt")
    }

    fn token_path(dir: &Path) -> PathBuf {
        dir.join("token.json")
    }

    fn load_token(dir: &Path) -> Option<ChatGptToken> {
        let body = read_record(&Self::token_path(dir), 256 * 1024).ok()?;
        serde_json::from_str::<ChatGptToken>(&body)
            .ok()
            .filter(|t| !t.access_token.is_empty())
    }
    fn save_token(&self, token: &ChatGptToken) -> Result<(), ProviderError> {
        let body = serde_json::to_string_pretty(token).map_err(|_| chatgpt_auth_needed_error())?;
        write_private_file(&Self::token_path(&self.token_dir), &body)
            .map_err(|e| ProviderError::Network(format!("cannot persist ChatGPT credentials: {e}")))
    }

    /// Serialize refresh, login and invalidation across local processes.
    /// Read-only dispatch only needs an atomic snapshot of token.json.
    async fn writer(&self) -> Result<Option<fs::File>, ProviderError> {
        if !self.grant.disk {
            return Ok(None);
        }
        let path = self.token_dir.join("token.lock");
        tokio::task::spawn_blocking(move || -> io::Result<_> {
            let file = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)?;
            file.lock()?;
            Ok(Some(file))
        })
        .await
        .map_err(|_| ProviderError::Network("credential lock task failed".into()))?
        .map_err(|e| ProviderError::Network(format!("cannot lock ChatGPT credentials: {e}")))
    }

    // Caller holds the shared per-directory mutex. A missing or malformed
    // replacement is a revocation, never a reason to keep using the old copy.
    async fn sync_record(&self) {
        if !self.grant.disk {
            return;
        }
        let record = Self::load_token(&self.token_dir);
        if *self.grant.token.read().await != record {
            self.install(record).await;
        }
    }

    async fn install(&self, next: Option<ChatGptToken>) {
        let mut token = self.grant.token.write().await;
        *token = next;
        self.grant.revision.fetch_add(1, Ordering::Release);
    }

    pub(super) async fn sync_revision(&self) -> u64 {
        let _guard = self.grant.refresh.lock().await;
        self.sync_record().await;
        self.grant.revision.load(Ordering::Acquire)
    }

    pub async fn start_device_code(&self) -> Result<DeviceCodeInfo, ProviderError> {
        let response = self
            .http_client
            .post(DEVICE_USER_CODE_URL)
            .header("Content-Type", "application/json")
            .header("User-Agent", "opencode/aisub2api")
            .json(&json!({ "client_id": CLIENT_ID }))
            .send()
            .await
            .map_err(|e| {
                ProviderError::Network(format!(
                    "ChatGPT device code request failed: {}",
                    fmt_reqwest_err(&e)
                ))
            })?;

        if !response.status().is_success() {
            return Err(map_upstream_response(response).await);
        }

        let data: DeviceCodeResponse = read_upstream_response_json(
            response,
            self.max_response_body_bytes,
            "invalid ChatGPT device code response",
        )
        .await?;

        Ok(DeviceCodeInfo {
            device_auth_id: data.device_auth_id,
            user_code: data.user_code,
            verification_uri: DEVICE_AUTHORIZE_URL.to_string(),
            interval: parse_interval(&data.interval).max(1),
        })
    }

    pub async fn complete_device_code(
        &self,
        info: &DeviceCodeInfo,
    ) -> Result<String, ProviderError> {
        for _ in 0..MAX_DEVICE_POLL_ATTEMPTS {
            let response = self
                .http_client
                .post(DEVICE_TOKEN_URL)
                .header("Content-Type", "application/json")
                .header("User-Agent", "opencode/aisub2api")
                .json(&json!({
                    "device_auth_id": info.device_auth_id,
                    "user_code": info.user_code,
                }))
                .send()
                .await
                .map_err(|e| {
                    ProviderError::Network(format!(
                        "ChatGPT device token poll failed: {}",
                        fmt_reqwest_err(&e)
                    ))
                })?;

            if response.status().is_success() {
                let data: DeviceTokenResponse = read_upstream_response_json(
                    response,
                    self.max_response_body_bytes,
                    "invalid ChatGPT device token response",
                )
                .await?;
                let token = self
                    .exchange_authorization_code(
                        &data.authorization_code,
                        &data.code_verifier,
                        &format!("{ISSUER}/deviceauth/callback"),
                    )
                    .await?;
                let access = token.access_token.clone();
                self.store_token(token).await?;
                return Ok(access);
            }

            let status = response.status().as_u16();
            if status != 403 && status != 404 {
                return Err(map_upstream_response(response).await);
            }

            sleep(Duration::from_secs(info.interval + 3)).await;
        }

        Err(ProviderError::Authentication(
            "ChatGPT authorization timed out, please try again".to_string(),
        ))
    }

    pub async fn run_device_flow(&self) -> Result<String, ProviderError> {
        let info = self.start_device_code().await?;

        eprintln!();
        eprintln!("+----------------------------------------------------------+");
        eprintln!("|  ChatGPT Authentication Required                         |");
        eprintln!("+----------------------------------------------------------+");
        eprintln!("|  Please visit: {}       |", info.verification_uri);
        eprintln!(
            "|  Enter code:   {}                                   |",
            info.user_code
        );
        eprintln!("+----------------------------------------------------------+");
        eprintln!();

        self.complete_device_code(&info).await
    }

    pub async fn get_existing_token(&self) -> Result<ChatGptToken, ProviderError> {
        self.token_for_revision(None).await
    }

    pub(super) async fn token_for_revision(
        &self,
        revision: Option<u64>,
    ) -> Result<ChatGptToken, ProviderError> {
        let _guard = self.grant.refresh.lock().await;
        self.sync_record().await;
        if revision.is_some_and(|v| v != self.grant.revision.load(Ordering::Acquire)) {
            return Err(ProviderError::ServiceUnavailable(
                "ChatGPT credentials changed during request binding".into(),
            ));
        }
        let previous = self.current_token().await?;
        if !self.token_needs_refresh().await {
            return Ok(previous);
        }
        self.refresh_access_token(&previous).await?;
        self.current_token().await
    }

    pub(super) fn model_cache_identity(&self) -> Option<String> {
        let token = self.grant.token.try_read().ok()?;
        Some(token.as_ref().map_or_else(
            || "unauthenticated".to_string(),
            ChatGptToken::model_cache_identity,
        ))
    }

    pub(super) async fn refresh_rejected(
        &self,
        rejected: &ChatGptToken,
    ) -> Result<ChatGptToken, ProviderError> {
        let _guard = self.grant.refresh.lock().await;
        self.sync_record().await;
        let current = self.current_token().await?;
        if current.account_id != rejected.account_id
            || (self.grant.disk
                && current.model_cache_identity() != rejected.model_cache_identity())
        {
            return Err(chatgpt_auth_needed_error());
        }
        if current.access_token != rejected.access_token
            || current.refresh_token != rejected.refresh_token
        {
            return Ok(current);
        }
        self.refresh_access_token(&current).await?;
        self.current_token().await
    }

    pub(super) async fn clear_rejected(&self, rejected: &ChatGptToken) {
        let _guard = self.grant.refresh.lock().await;
        let Ok(_file) = self.writer().await else {
            return;
        };
        self.sync_record().await;
        if self.grant.token.read().await.as_ref() != Some(rejected) {
            return;
        }
        if self.grant.disk
            && let Err(e) = fs::remove_file(Self::token_path(&self.token_dir))
            && e.kind() != io::ErrorKind::NotFound
        {
            warn!("Failed to remove ChatGPT token: {e}");
        }
        self.install(None).await;
    }

    async fn token_needs_refresh(&self) -> bool {
        let token = self.grant.token.read().await;
        token.as_ref().is_none_or(|token| {
            chrono::Utc::now().timestamp() + TOKEN_REFRESH_MARGIN_SECS >= token.expires_at
        })
    }

    async fn current_token(&self) -> Result<ChatGptToken, ProviderError> {
        self.grant
            .token
            .read()
            .await
            .clone()
            .ok_or_else(chatgpt_auth_needed_error)
    }

    async fn refresh_access_token(&self, current: &ChatGptToken) -> Result<(), ProviderError> {
        let _file = self.writer().await?;
        self.sync_record().await;
        if self.grant.token.read().await.as_ref() != Some(current)
            || current.refresh_token.is_empty()
        {
            return Err(chatgpt_auth_needed_error());
        }

        let response = self
            .http_client
            .post(TOKEN_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", current.refresh_token.as_str()),
                ("client_id", CLIENT_ID),
            ])
            .send()
            .await
            .map_err(|e| {
                ProviderError::Network(format!(
                    "ChatGPT token refresh failed: {}",
                    fmt_reqwest_err(&e)
                ))
            })?;

        if !response.status().is_success() {
            return Err(map_upstream_response(response).await);
        }

        let data: TokenResponse = read_upstream_response_json(
            response,
            self.max_response_body_bytes,
            "invalid ChatGPT token refresh response",
        )
        .await?;
        let token = token_from_response(data, Some(current));
        if token.account_id != current.account_id {
            return Err(chatgpt_auth_needed_error());
        }
        self.sync_record().await;
        if self.grant.token.read().await.as_ref() != Some(current) {
            return Err(chatgpt_auth_needed_error());
        }
        self.save_token(&token)?;
        self.install(Some(token)).await;
        Ok(())
    }

    async fn exchange_authorization_code(
        &self,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
    ) -> Result<ChatGptToken, ProviderError> {
        let response = self
            .http_client
            .post(TOKEN_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("client_id", CLIENT_ID),
                ("code_verifier", code_verifier),
            ])
            .send()
            .await
            .map_err(|e| {
                ProviderError::Network(format!(
                    "ChatGPT token exchange failed: {}",
                    fmt_reqwest_err(&e)
                ))
            })?;

        if !response.status().is_success() {
            return Err(map_upstream_response(response).await);
        }

        let data: TokenResponse = read_upstream_response_json(
            response,
            self.max_response_body_bytes,
            "invalid ChatGPT token exchange response",
        )
        .await?;
        Ok(token_from_response(data, None))
    }

    async fn store_token(&self, token: ChatGptToken) -> Result<(), ProviderError> {
        let _guard = self.grant.refresh.lock().await;
        let _file = self.writer().await?;
        self.save_token(&token)?;
        self.install(Some(token)).await;
        Ok(())
    }
}

fn chatgpt_auth_needed_error() -> ProviderError {
    ProviderError::Authentication(CHATGPT_AUTH_NEEDED_MESSAGE.to_string())
}

impl ChatGptToken {
    fn display_email(&self, access: Option<&Value>) -> Option<String> {
        let credentials = [self.access_token.as_str(), self.refresh_token.as_str()];
        self.email
            .as_deref()
            .filter(|e| valid_email(e) && !contains_credential(e, &credentials))
            .or_else(|| email_from_claims(access?, &credentials))
            .map(str::to_owned)
    }
}

fn token_from_response(data: TokenResponse, previous_grant: Option<&ChatGptToken>) -> ChatGptToken {
    let id = data.id_token.as_deref().and_then(decode_claims);
    let access = decode_claims(&data.access_token);
    let claims = [id.as_ref(), access.as_ref()].into_iter().flatten();
    let account_id = claims.clone().find_map(extract_account_id_from_claims);
    let refresh_token = data
        .refresh_token
        .or_else(|| previous_grant.map(|old| old.refresh_token.clone()))
        .unwrap_or_default();
    let credentials = [
        data.access_token.as_str(),
        refresh_token.as_str(),
        data.id_token.as_deref().unwrap_or_default(),
    ];
    let email = claims
        .clone()
        .find_map(|c| email_from_claims(c, &credentials))
        .map(str::to_owned)
        .or_else(|| {
            // A sparse refresh is for this particular grant; a fresh login never
            // supplies a predecessor. Do not inherit across explicit owner changes,
            // including a different user in the same ChatGPT workspace.
            let old = previous_grant?;
            let prior = decode_claims(&old.access_token);
            let old_id = old
                .account_id
                .clone()
                .or_else(|| prior.as_ref().and_then(extract_account_id_from_claims));
            let changed = |a: Option<&str>, b: Option<&str>| a.zip(b).is_some_and(|(a, b)| a != b);
            for new in claims {
                if changed(
                    old_id.as_deref(),
                    extract_account_id_from_claims(new).as_deref(),
                ) || ["/sub", "/https:~1~1api.openai.com~1auth/chatgpt_user_id"]
                    .iter()
                    .any(|key| {
                        changed(
                            prior.as_ref().and_then(|p| p.pointer(key)?.as_str()),
                            new.pointer(key).and_then(Value::as_str),
                        )
                    })
                {
                    return None;
                }
            }
            old.display_email(prior.as_ref())
                .filter(|e| !contains_credential(e, &credentials))
        });

    ChatGptToken {
        access_token: data.access_token,
        refresh_token,
        expires_at: chrono::Utc::now().timestamp() + data.expires_in.unwrap_or(DEFAULT_EXPIRES_IN),
        account_id,
        email,
    }
}

fn parse_interval(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(5)
}

pub(super) fn decode_claims(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _signature = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn email_from_claims<'a>(claims: &'a Value, credentials: &[&str]) -> Option<&'a str> {
    [
        &claims["email"],
        &claims["https://api.openai.com/profile"]["email"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|e| valid_email(e) && !contains_credential(e, credentials))
}

fn valid_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    email.len() <= 254
        && (1..=64).contains(&local.len())
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".'+_%-".contains(&c))
        && domain.contains('.')
        && domain.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

fn valid_account_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn extract_account_id_from_claims(claims: &Value) -> Option<String> {
    claims["chatgpt_account_id"]
        .as_str()
        .or_else(|| {
            claims
                .get("https://api.openai.com/auth")
                .and_then(|auth| auth["chatgpt_account_id"].as_str())
        })
        .or_else(|| {
            claims["organizations"]
                .as_array()
                .and_then(|orgs| orgs.first())
                .and_then(|org| org["id"].as_str())
        })
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth_with_token(token: Option<ChatGptToken>) -> ChatGptAuth {
        auth_with_token_dir(token, PathBuf::new())
    }

    fn auth_with_token_dir(token: Option<ChatGptToken>, token_dir: PathBuf) -> ChatGptAuth {
        ChatGptAuth {
            grant: Grant::new(token, false),
            token_dir,
            http_client: Client::new(),
            max_response_body_bytes: 1024 * 1024,
        }
    }

    fn jwt(payload: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let body = URL_SAFE_NO_PAD.encode(payload.to_string());
        format!("{header}.{body}.sig")
    }

    #[tokio::test]
    async fn reload_shares_the_grant_without_sharing_http_clients() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let before = ChatGptToken {
            access_token: "old".into(),
            refresh_token: "one".into(),
            account_id: Some("owner".into()),
            expires_at: i64::MAX,
            email: None,
        };
        let mut old = auth_with_token_dir(None, dir.clone());
        old.grant = Grant::for_dir(&dir);
        let mut new = auth_with_token_dir(None, dir.clone());
        new.grant = Grant::for_dir(&dir);
        fs::create_dir(&dir).unwrap();
        old.save_token(&before).unwrap();
        let stamp = old.sync_revision().await;
        let after = ChatGptToken {
            access_token: "new".into(),
            refresh_token: "two".into(),
            account_id: Some("other".into()),
            ..before.clone()
        };
        new.save_token(&after).unwrap();
        assert!(old.token_for_revision(Some(stamp)).await.is_err());
        old.clear_rejected(&before).await;
        assert!(old.refresh_rejected(&before).await.is_err());
        assert_eq!(new.get_existing_token().await.unwrap().access_token, "new");
        fs::remove_file(ChatGptAuth::token_path(&dir)).unwrap();
        assert!(new.get_existing_token().await.is_err());
        assert!(old.get_existing_token().await.is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn queued_unauthorized_requests_cannot_refresh_or_clear_new_credentials() {
        let before = ChatGptToken {
            access_token: "old".into(),
            refresh_token: "one".into(),
            expires_at: 0,
            account_id: Some("owner".into()),
            email: None,
        };
        let after = ChatGptToken {
            access_token: "new".into(),
            refresh_token: "two".into(),
            ..before.clone()
        };
        let auth = auth_with_token(Some(after));
        let (a, ()) = tokio::join!(auth.refresh_rejected(&before), auth.clear_rejected(&before));
        assert_eq!(a.unwrap().access_token, "new");
        assert_eq!(auth.current_token().await.unwrap().refresh_token, "two");
    }
    #[tokio::test]
    async fn token_refresh_state_uses_margin() {
        let now = chrono::Utc::now().timestamp();
        let fresh = auth_with_token(Some(ChatGptToken {
            access_token: "fresh".to_string(),
            refresh_token: "refresh".to_string(),
            expires_at: now + TOKEN_REFRESH_MARGIN_SECS + 30,
            account_id: None,
            email: None,
        }));
        let stale = auth_with_token(Some(ChatGptToken {
            access_token: "stale".to_string(),
            refresh_token: "refresh".to_string(),
            expires_at: now + TOKEN_REFRESH_MARGIN_SECS - 1,
            account_id: None,
            email: None,
        }));
        let missing = auth_with_token(None);

        assert!(!fresh.token_needs_refresh().await);
        assert!(stale.token_needs_refresh().await);
        assert!(missing.token_needs_refresh().await);
    }

    #[tokio::test]
    async fn model_catalog_rejects_response_after_auth_identity_changes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 2048];
            let mut request = Vec::new();
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let length = socket.read(&mut buffer).await.unwrap();
                assert_ne!(length, 0);
                request.extend_from_slice(&buffer[..length]);
            }
            ready_tx.send(()).unwrap();
            release_rx.await.unwrap();
            let body = r#"{"models":[{"slug":"old-account-model","context_window":100000}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let mut provider =
            crate::chatgpt::tests::test_chatgpt_provider(format!("http://{address}/responses"))
                .await;
        provider.models_endpoint = format!("http://{address}/models");
        let token = ChatGptToken {
            access_token: "test-a".to_string(),
            refresh_token: "unused".to_string(),
            expires_at: i64::MAX,
            account_id: Some("account-a".to_string()),
            email: None,
        };
        let auth = Arc::new(auth_with_token(Some(token)));
        provider.auth = auth.clone();
        let provider = Arc::new(provider);
        let fetching = provider.clone();
        let task = tokio::spawn(async move { fetching.fetch_remote_models().await });
        tokio::time::timeout(Duration::from_secs(2), ready_rx)
            .await
            .unwrap()
            .unwrap();
        auth.grant.token.write().await.as_mut().unwrap().account_id = Some("account-b".to_string());
        release_tx.send(()).unwrap();
        let error = task.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("identity changed"));
        assert!(provider.remote_model("old-account-model").is_none());
        assert!(provider.remote_models.read().unwrap().models.is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn existing_token_reports_actionable_auth_needed_without_device_flow() {
        let auth = auth_with_token(None);

        let error = auth.get_existing_token().await.unwrap_err();

        match error {
            ProviderError::Authentication(message) => {
                assert_eq!(message, CHATGPT_AUTH_NEEDED_MESSAGE);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn extracts_account_id_from_nested_claims() {
        let token = jwt(json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acc-nested"
            }
        }));

        assert_eq!(
            decode_claims(&token)
                .as_ref()
                .and_then(extract_account_id_from_claims)
                .as_deref(),
            Some("acc-nested")
        );
    }

    #[test]
    fn extracts_account_id_from_organizations_fallback() {
        let token = jwt(json!({
            "organizations": [{"id": "org-123"}]
        }));

        assert_eq!(
            decode_claims(&token)
                .as_ref()
                .and_then(extract_account_id_from_claims)
                .as_deref(),
            Some("org-123")
        );
    }

    #[test]
    fn email_survives_same_grant_refresh_but_not_explicit_owner_changes_or_new_login() {
        let response = |id, access| TokenResponse {
            id_token: id,
            access_token: access,
            expires_in: None,
            refresh_token: None,
        };
        let id = jwt(json!({"email":"alice+work@example.com"}));
        let owner = jwt(json!({"sub":"user-A", "chatgpt_account_id":"account-shared"}));
        let mut login = token_from_response(response(Some(id.clone()), owner.clone()), None);
        assert_eq!(login.email.as_deref(), Some("alice+work@example.com"));
        assert!(!serde_json::to_string(&login).unwrap().contains(&id));
        login.refresh_token = "existing-refresh".into();
        let refreshed = token_from_response(response(None, owner.clone()), Some(&login));
        assert_eq!(refreshed.email, login.email);
        assert_eq!(refreshed.refresh_token, "existing-refresh");
        for changed in [
            json!({"sub":"user-B", "chatgpt_account_id":"account-shared"}),
            json!({"sub":"user-A", "chatgpt_account_id":"account-other"}),
        ] {
            assert!(
                token_from_response(response(None, jwt(changed)), Some(&login))
                    .email
                    .is_none()
            );
        }
        assert!(
            token_from_response(response(None, owner), None)
                .email
                .is_none()
        );
        let updated = jwt(json!({"https://api.openai.com/profile": {"email":"new@example.org"}}));
        assert_eq!(
            token_from_response(response(None, updated), Some(&login))
                .email
                .as_deref(),
            Some("new@example.org")
        );
    }

    #[test]
    fn local_summary_accepts_legacy_grants_and_revalidates_untrusted_hints() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let path = ChatGptAuth::token_path(&dir);
        let summary = |value: &Value| {
            let body = value.to_string();
            fs::write(&path, &body).unwrap();
            let label = ChatGptAuth::cached_account_in(&dir).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), body);
            label
        };
        let mut grant = json!({"access_token":"opaque-secret", "refresh_token":"do-not-show",
            "expires_at":0, "account_id":"acct-private-1294"});
        assert_eq!(summary(&grant).as_deref(), Some("acct-private-1294"));
        grant["masked_email"] = json!("a***@e***");
        assert_eq!(summary(&grant).as_deref(), Some("acct-private-1294"));
        grant["email"] = json!("new@example.com");
        assert_eq!(summary(&grant).as_deref(), Some("new@example.com"));
        grant["email"] = json!("do-not-show\u{1b}[31m");
        for rejected_id in [
            "fake\nidentity",
            "opaque-secret",
            "do-not-show",
            "sk-sensitive",
            "ghp_secret",
            "rt_secret",
            "jwt.payload.sig",
        ] {
            grant["account_id"] = json!(rejected_id);
            assert_eq!(summary(&grant), None);
        }
        for rejected_email in [
            "sk-sensitive@example.com",
            "opaque-secret@example.com",
            "a***@e***",
        ] {
            grant["email"] = json!(rejected_email);
            assert_eq!(summary(&grant), None);
        }
        grant.as_object_mut().unwrap().remove("email");
        grant["access_token"] = json!(jwt(json!({"email":"other@example.com"})));
        assert_eq!(summary(&grant).as_deref(), Some("other@example.com"));
        grant["access_token"] = json!(jwt(json!({"chatgpt_account_id":"acct-full-from-claim"})));
        assert_eq!(summary(&grant).as_deref(), Some("acct-full-from-claim"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_claims_never_become_display_text() {
        for input in [
            "",
            "not-an-email",
            "a@@test.com",
            "x\n@test.com",
            "me@evil\u{1b}.com",
            "a@domain.\u{202e}com",
            "<div>@example.com",
            "a@-evil.com",
        ] {
            assert!(!valid_email(input));
        }
        assert!(!valid_email(&format!("{}@test.com", "x".repeat(300))));
        for id in ["", "abcdef\r", "bad😀account", "jwt.payload.sig"] {
            assert!(!valid_account_id(id));
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_token_restricts_existing_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let token_dir = std::env::temp_dir().join(format!(
            "aisub2api-chatgpt-auth-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&token_dir).unwrap();
        let path = ChatGptAuth::token_path(&token_dir);
        fs::write(&path, "old token").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let auth = auth_with_token_dir(None, token_dir.clone());
        auth.save_token(&ChatGptToken {
            access_token: "access".to_string(),
            refresh_token: "refresh".to_string(),
            expires_at: 123,
            account_id: Some("account".to_string()),
            email: None,
        })
        .unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(fs::read_to_string(&path).unwrap().contains("access"));

        fs::remove_dir_all(token_dir).unwrap();
    }
}
