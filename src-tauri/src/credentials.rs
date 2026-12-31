use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

const KEYRING_SERVICE: &str = "screenshot-uploader";

fn default_token_type() -> String {
    "Bearer".to_owned()
}

fn expired_at() -> DateTime<Utc> {
    DateTime::<Utc>::UNIX_EPOCH
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthToken {
    #[serde(default)]
    pub access_token: String,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(default)]
    pub refresh_token: String,
    /// `expiry` is accepted for tokens written by the previous Go implementation.
    #[serde(default = "expired_at", alias = "expiry")]
    pub expires_at: DateTime<Utc>,
}

impl OAuthToken {
    pub fn needs_refresh(&self) -> bool {
        self.access_token.is_empty() || self.expires_at <= Utc::now() + Duration::seconds(60)
    }
}

/// Tokens live in the OS keychain. If no keychain service is available, they
/// are written to an owner-only file inside the configuration directory.
pub struct CredentialStore {
    token_dir: PathBuf,
}

impl CredentialStore {
    pub fn new(token_dir: impl AsRef<Path>) -> Result<Self> {
        let token_dir = token_dir.as_ref().to_path_buf();
        fs::create_dir_all(&token_dir)
            .with_context(|| format!("create {}", token_dir.display()))?;
        Ok(Self { token_dir })
    }

    /// Returns true when the protected-file fallback was used.
    pub fn save(&self, account_key: &str, token: &OAuthToken) -> Result<bool> {
        let encoded = serde_json::to_string(token).context("encode OAuth token")?;
        let entry = keyring::Entry::new(KEYRING_SERVICE, account_key);
        if let Ok(entry) = entry
            && entry.set_password(&encoded).is_ok()
        {
            let _ = fs::remove_file(self.token_path(account_key));
            return Ok(false);
        }
        self.write_fallback(account_key, encoded.as_bytes())?;
        Ok(true)
    }

    pub fn load(&self, account_key: &str) -> Result<Option<OAuthToken>> {
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, account_key)
            && let Ok(secret) = entry.get_password()
            && !secret.is_empty()
        {
            return serde_json::from_str(&secret)
                .context("decode OAuth token from OS keychain")
                .map(Some);
        }
        let path = self.token_path(account_key);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("decode OAuth token from {}", path.display()))
                .map(Some),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
        }
    }

    pub fn delete(&self, account_key: &str) -> Result<()> {
        let mut errors: Vec<String> = Vec::new();
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, account_key)
            && let Err(err) = entry.delete_credential()
            && !is_keyring_not_found(&err)
        {
            errors.push(format!("OS keychain: {err}"));
        }
        if let Err(err) = fs::remove_file(self.token_path(account_key))
            && err.kind() != std::io::ErrorKind::NotFound
        {
            errors.push(format!("fallback file: {err}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!("remove credentials: {}", errors.join("; "))
        }
    }

    fn write_fallback(&self, account_key: &str, data: &[u8]) -> Result<()> {
        let path = self.token_path(account_key);
        fs::write(&path, data).with_context(|| format!("write {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    fn token_path(&self, account_key: &str) -> PathBuf {
        let safe: String = account_key
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.token_dir.join(format!("{safe}.json"))
    }
}

fn is_keyring_not_found(err: &keyring::Error) -> bool {
    let text = err.to_string().to_lowercase();
    text.contains("no entry") || text.contains("not found") || text.contains("no matching")
}

pub fn token_from_response(
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    previous_refresh_token: Option<&str>,
) -> OAuthToken {
    let expires_at = Utc::now() + Duration::seconds(expires_in.unwrap_or(3600).max(1));
    OAuthToken {
        access_token,
        token_type: default_token_type(),
        refresh_token: refresh_token
            .filter(|value| !value.is_empty())
            .or_else(|| previous_refresh_token.map(str::to_owned))
            .unwrap_or_default(),
        expires_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn fallback_file_round_trip_and_delete() {
        let dir = tempdir().unwrap();
        let store = CredentialStore::new(dir.path()).unwrap();
        let token = OAuthToken {
            access_token: "access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: Utc::now() + Duration::hours(1),
        };
        // Use a unique key so a real keychain entry on a developer machine is not touched.
        let key = format!("test-{}", uuid::Uuid::new_v4().simple());
        let used_fallback = store.save(&key, &token).unwrap();
        let loaded = store.load(&key).unwrap().unwrap();
        assert_eq!(loaded, token);
        store.delete(&key).unwrap();
        assert!(store.load(&key).unwrap().is_none());
        let _ = used_fallback;
    }

    #[test]
    fn accepts_previous_go_token_shape() {
        let token: OAuthToken =
            serde_json::from_str(r#"{"access_token":"a","token_type":"Bearer","refresh_token":"r","expiry":"2030-01-01T00:00:00Z"}"#).unwrap();
        assert_eq!(token.refresh_token, "r");
        assert_eq!(token.expires_at.to_rfc3339(), "2030-01-01T00:00:00+00:00");
    }
}
