use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

const KEYRING_SERVICE: &str = "screenshot-uploader";

pub fn account_credential_key(permission_id: &str) -> String {
    format!("account:{permission_id}")
}

pub fn credential_key_for_config(config: &crate::config::Config) -> String {
    config
        .account_id
        .as_deref()
        .map(account_credential_key)
        .unwrap_or_else(|| config.id.clone())
}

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
    cache: Mutex<HashMap<String, Option<OAuthToken>>>,
}

impl CredentialStore {
    pub fn new(token_dir: impl AsRef<Path>) -> Result<Self> {
        let token_dir = token_dir.as_ref().to_path_buf();
        fs::create_dir_all(&token_dir)
            .with_context(|| format!("create {}", token_dir.display()))?;
        Ok(Self {
            token_dir,
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// Returns true when the owner-restricted file fallback was used.
    #[allow(dead_code)]
    pub fn save(&self, account_key: &str, token: &OAuthToken) -> Result<bool> {
        let used_fallback = save_token(&self.token_dir, account_key, token)?;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), Some(token.clone()));
        Ok(used_fallback)
    }

    pub async fn save_async(&self, account_key: &str, token: &OAuthToken) -> Result<bool> {
        let token_dir = self.token_dir.clone();
        let key = account_key.to_owned();
        let task_token = token.clone();
        let used_fallback =
            tokio::task::spawn_blocking(move || save_token(&token_dir, &key, &task_token))
                .await
                .map_err(|err| anyhow!("save credentials task failed: {err}"))??;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), Some(token.clone()));
        Ok(used_fallback)
    }

    #[allow(dead_code)]
    pub fn load(&self, account_key: &str) -> Result<Option<OAuthToken>> {
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(account_key)
            .cloned()
        {
            return Ok(cached);
        }
        let token = load_token(&self.token_dir, account_key)?;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), token.clone());
        Ok(token)
    }

    pub async fn load_async(&self, account_key: &str) -> Result<Option<OAuthToken>> {
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(account_key)
            .cloned()
        {
            return Ok(cached);
        }
        let token_dir = self.token_dir.clone();
        let key = account_key.to_owned();
        let token = tokio::task::spawn_blocking(move || load_token(&token_dir, &key))
            .await
            .map_err(|err| anyhow!("load credentials task failed: {err}"))??;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), token.clone());
        Ok(token)
    }

    #[allow(dead_code)]
    pub fn delete(&self, account_key: &str) -> Result<()> {
        delete_token(&self.token_dir, account_key)?;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), None);
        Ok(())
    }

    pub async fn delete_async(&self, account_key: &str) -> Result<()> {
        let token_dir = self.token_dir.clone();
        let key = account_key.to_owned();
        tokio::task::spawn_blocking(move || delete_token(&token_dir, &key))
            .await
            .map_err(|err| anyhow!("delete credentials task failed: {err}"))??;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), None);
        Ok(())
    }
}

fn entry_for(account_key: &str) -> Option<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, account_key).ok()
}

fn load_token(token_dir: &Path, account_key: &str) -> Result<Option<OAuthToken>> {
    if let Some(entry) = entry_for(account_key)
        && let Ok(secret) = entry.get_password()
        && !secret.is_empty()
    {
        return serde_json::from_str(&secret)
            .context("decode OAuth token from OS keychain")
            .map(Some);
    }
    let path = token_path(token_dir, account_key);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("decode OAuth token from {}", path.display()))
            .map(Some),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

fn save_token(token_dir: &Path, account_key: &str, token: &OAuthToken) -> Result<bool> {
    let encoded = serde_json::to_string(token).context("encode OAuth token")?;
    if let Some(entry) = entry_for(account_key)
        && entry.set_password(&encoded).is_ok()
    {
        let _ = fs::remove_file(token_path(token_dir, account_key));
        return Ok(false);
    }
    write_fallback_file(token_dir, account_key, encoded.as_bytes())?;
    Ok(true)
}

fn delete_token(token_dir: &Path, account_key: &str) -> Result<()> {
    let mut errors: Vec<String> = Vec::new();
    if let Some(entry) = entry_for(account_key)
        && let Err(err) = entry.delete_credential()
        && !is_keyring_not_found(&err)
    {
        errors.push(format!("OS keychain: {err}"));
    }
    if let Err(err) = fs::remove_file(token_path(token_dir, account_key))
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

fn write_fallback_file(token_dir: &Path, account_key: &str, data: &[u8]) -> Result<()> {
    let path = token_path(token_dir, account_key);
    let tmp = path.with_extension("json.tmp");
    let _ = fs::remove_file(&tmp);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    file.write_all(data)
        .with_context(|| format!("write {}", tmp.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", tmp.display()))?;
    drop(file);
    #[cfg(windows)]
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

fn token_path(token_dir: &Path, account_key: &str) -> PathBuf {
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
    token_dir.join(format!("{safe}.json"))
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

    #[test]
    fn account_credentials_use_account_key_namespace() {
        assert_eq!(account_credential_key("perm-1"), "account:perm-1");
        let dir = tempdir().unwrap();
        let store = CredentialStore::new(dir.path()).unwrap();
        let token = OAuthToken {
            access_token: "access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: Utc::now() + Duration::hours(1),
        };
        let key = account_credential_key("unique-permission-id");
        store.save(&key, &token).unwrap();
        assert_eq!(store.load(&key).unwrap(), Some(token));
        store.delete(&key).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fallback_file_is_created_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        write_fallback_file(dir.path(), "restricted-key", b"{}").unwrap();
        let path = token_path(dir.path(), "restricted-key");
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
