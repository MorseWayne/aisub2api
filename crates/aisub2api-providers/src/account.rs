//! Read-only, local descriptions of cached OAuth grants (not a validity check).

use std::{fs, io, io::Read, path::Path};

use aisub2api_config::settings::ProviderType;

use crate::chatgpt::ChatGptAuth;

/// Returns a display-safe account label, `not signed in`, or `identity unknown`.
/// Non-OAuth providers return `None`. Does not initialize a provider, create
/// files, refresh credentials, or contact an identity service.
pub fn cached_account(provider_type: ProviderType) -> Option<String> {
    let account = match provider_type {
        ProviderType::ChatGPT => ChatGptAuth::cached_account_in(&ChatGptAuth::token_dir()),
        _ => return None,
    };
    Some(account_label(account))
}

fn account_label(account: io::Result<Option<String>>) -> String {
    match account {
        Ok(Some(label)) => label,
        Err(e) if e.kind() == io::ErrorKind::NotFound => "not signed in".to_string(),
        _ => "identity unknown".to_string(),
    }
}

// Identity hints are untrusted, even if an upstream profile or cache labels
// them as an ID. Do not echo current credentials or recognizable key formats.
pub(crate) fn contains_credential(value: &str, credentials: &[&str]) -> bool {
    credentials
        .iter()
        .any(|s| !s.is_empty() && value.contains(s))
        || value.split(['@', '+', '.']).any(|part| {
            [
                "sk-",
                "sk_",
                "rt_",
                "sess-",
                "ghp_",
                "gho_",
                "ghu_",
                "ghs_",
                "ghr_",
                "github_pat_",
                "AIza",
                "AKIA",
                "ASIA",
                "xoxb-",
                "xoxp-",
            ]
            .iter()
            .any(|prefix| part.starts_with(prefix))
        })
}

// Never let a malformed local cache drive unbounded work in a UI read.
pub(crate) fn read_record(path: &Path, limit: u64) -> io::Result<String> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() || meta.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = String::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut body)?;
    if body.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(body)
}

/// Restrictive by default, including when creating a new file.
pub(crate) fn write_private_file(path: &Path, body: &str) -> io::Result<()> {
    use io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let staging = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = options.open(&staging)?;
    let result = (|| {
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&staging, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(staging);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_distinguish_no_grant_from_no_identity_without_creating_state() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        assert_eq!(cached_account(ProviderType::OpenAI), None);
        assert_eq!(cached_account(ProviderType::Custom("chatgpt".into())), None);
        assert_eq!(
            account_label(ChatGptAuth::cached_account_in(&dir)),
            "not signed in"
        );
        assert!(!dir.exists());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("token.json"), "corrupt record").unwrap();
        assert_eq!(
            account_label(ChatGptAuth::cached_account_in(&dir)),
            "identity unknown"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
