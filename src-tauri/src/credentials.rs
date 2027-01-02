use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const KEYRING_SERVICE: &str = "screenshot-uploader";
#[cfg(windows)]
const DPAPI_PREFIX: &[u8] = b"SDPAPI1\0";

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

trait Keychain: Send + Sync {
    fn get(&self, account_key: &str) -> Result<Option<String>, keyring::Error>;
    fn set(&self, account_key: &str, secret: &str) -> Result<(), keyring::Error>;
    fn delete(&self, account_key: &str) -> Result<(), keyring::Error>;
}

struct SystemKeychain;

impl Keychain for SystemKeychain {
    fn get(&self, account_key: &str) -> Result<Option<String>, keyring::Error> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, account_key)?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn set(&self, account_key: &str, secret: &str) -> Result<(), keyring::Error> {
        keyring::Entry::new(KEYRING_SERVICE, account_key)?.set_password(secret)
    }

    fn delete(&self, account_key: &str) -> Result<(), keyring::Error> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, account_key)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Tokens live in the OS keychain. When no keychain service is available, they
/// are written to a fallback file inside the local data directory: encrypted
/// with current-user DPAPI on Windows, or owner-only permissions on Unix.
pub struct CredentialStore {
    token_dir: PathBuf,
    legacy_token_dir: Option<PathBuf>,
    keychain: Arc<dyn Keychain>,
    cache: Mutex<HashMap<String, Option<OAuthToken>>>,
    fallback_keys: Mutex<HashSet<String>>,
}

impl CredentialStore {
    #[allow(dead_code)]
    pub fn new(token_dir: impl AsRef<Path>) -> Result<Self> {
        Self::new_with_legacy(token_dir, None)
    }

    pub fn new_with_legacy(
        token_dir: impl AsRef<Path>,
        legacy_token_dir: Option<&Path>,
    ) -> Result<Self> {
        Self::new_inner(
            token_dir.as_ref(),
            legacy_token_dir,
            Arc::new(SystemKeychain),
        )
    }

    fn new_inner(
        token_dir: &Path,
        legacy_token_dir: Option<&Path>,
        keychain: Arc<dyn Keychain>,
    ) -> Result<Self> {
        let token_dir = token_dir.to_path_buf();
        fs::create_dir_all(&token_dir)
            .with_context(|| format!("create {}", token_dir.display()))?;
        let legacy_token_dir = match legacy_token_dir {
            Some(dir) if !same_directory(dir, &token_dir) => {
                if dir.is_dir() {
                    migrate_legacy_token_files(dir, &token_dir)?;
                }
                Some(dir.to_path_buf())
            }
            _ => None,
        };
        Ok(Self {
            token_dir,
            legacy_token_dir,
            keychain,
            cache: Mutex::new(HashMap::new()),
            fallback_keys: Mutex::new(HashSet::new()),
        })
    }

    /// Returns true when the owner-restricted file fallback was used.
    #[allow(dead_code)]
    pub fn save(&self, account_key: &str, token: &OAuthToken) -> Result<bool> {
        let used_fallback = save_token(
            &self.token_dir,
            self.legacy_token_dir.as_deref(),
            self.keychain.as_ref(),
            account_key,
            token,
        )?;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), Some(token.clone()));
        self.set_fallback_state(account_key, used_fallback);
        Ok(used_fallback)
    }

    pub async fn save_async(&self, account_key: &str, token: &OAuthToken) -> Result<bool> {
        let token_dir = self.token_dir.clone();
        let legacy_token_dir = self.legacy_token_dir.clone();
        let keychain = Arc::clone(&self.keychain);
        let key = account_key.to_owned();
        let task_token = token.clone();
        let used_fallback = tokio::task::spawn_blocking(move || {
            save_token(
                &token_dir,
                legacy_token_dir.as_deref(),
                keychain.as_ref(),
                &key,
                &task_token,
            )
        })
        .await
        .map_err(|err| anyhow!("save credentials task failed: {err}"))??;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), Some(token.clone()));
        self.set_fallback_state(account_key, used_fallback);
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
        let loaded = load_token(
            &self.token_dir,
            self.legacy_token_dir.as_deref(),
            self.keychain.as_ref(),
            account_key,
        )?;
        let token = loaded.as_ref().map(|value| value.token.clone());
        let used_fallback = loaded.as_ref().is_some_and(|value| value.used_fallback);
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), token.clone());
        self.set_fallback_state(account_key, used_fallback);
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
        let legacy_token_dir = self.legacy_token_dir.clone();
        let keychain = Arc::clone(&self.keychain);
        let key = account_key.to_owned();
        let loaded = tokio::task::spawn_blocking(move || {
            load_token(
                &token_dir,
                legacy_token_dir.as_deref(),
                keychain.as_ref(),
                &key,
            )
        })
        .await
        .map_err(|err| anyhow!("load credentials task failed: {err}"))??;
        let token = loaded.as_ref().map(|value| value.token.clone());
        let used_fallback = loaded.as_ref().is_some_and(|value| value.used_fallback);
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), token.clone());
        self.set_fallback_state(account_key, used_fallback);
        Ok(token)
    }

    #[allow(dead_code)]
    pub fn delete(&self, account_key: &str) -> Result<()> {
        delete_token(
            &self.token_dir,
            self.legacy_token_dir.as_deref(),
            self.keychain.as_ref(),
            account_key,
        )?;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), None);
        self.set_fallback_state(account_key, false);
        Ok(())
    }

    pub async fn delete_async(&self, account_key: &str) -> Result<()> {
        let token_dir = self.token_dir.clone();
        let legacy_token_dir = self.legacy_token_dir.clone();
        let keychain = Arc::clone(&self.keychain);
        let key = account_key.to_owned();
        tokio::task::spawn_blocking(move || {
            delete_token(
                &token_dir,
                legacy_token_dir.as_deref(),
                keychain.as_ref(),
                &key,
            )
        })
        .await
        .map_err(|err| anyhow!("delete credentials task failed: {err}"))??;
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(account_key.to_owned(), None);
        self.set_fallback_state(account_key, false);
        Ok(())
    }

    /// Returns whether any loaded or saved account is currently using the
    /// file fallback instead of the OS keychain.
    pub fn fallback_in_use(&self) -> bool {
        !self
            .fallback_keys
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_empty()
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn using_fallback(&self, account_key: &str) -> bool {
        self.fallback_keys
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains(account_key)
    }

    fn set_fallback_state(&self, account_key: &str, using_fallback: bool) {
        let mut keys = self
            .fallback_keys
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if using_fallback {
            keys.insert(account_key.to_owned());
        } else {
            keys.remove(account_key);
        }
    }
}

fn same_directory(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn keychain_unavailable(err: &keyring::Error) -> bool {
    match err {
        keyring::Error::NoDefaultStore | keyring::Error::NotSupportedByStore(_) => true,
        keyring::Error::Invalid(parameter, _) if parameter == "platform" => true,
        _ => false,
    }
}

struct LoadedToken {
    token: OAuthToken,
    used_fallback: bool,
}

fn load_token(
    token_dir: &Path,
    legacy_token_dir: Option<&Path>,
    keychain: &dyn Keychain,
    account_key: &str,
) -> Result<Option<LoadedToken>> {
    match keychain.get(account_key) {
        Ok(Some(secret)) => {
            if secret.is_empty() {
                bail!("OS keychain returned an empty OAuth token");
            }
            let token: OAuthToken =
                serde_json::from_str(&secret).context("decode OAuth token from OS keychain")?;
            if let Err(err) = remove_fallback_files(token_dir, legacy_token_dir, account_key) {
                tracing::warn!(
                    error = %err,
                    "remove stale OAuth token fallback files"
                );
            }
            return Ok(Some(LoadedToken {
                token,
                used_fallback: false,
            }));
        }
        Ok(None) => {}
        Err(err) if keychain_unavailable(&err) => {}
        Err(err) => return Err(anyhow!("read OAuth token from OS keychain: {err}")),
    }
    load_fallback_token(token_dir, legacy_token_dir, account_key).map(|token| {
        token.map(|token| LoadedToken {
            token,
            used_fallback: true,
        })
    })
}

fn load_fallback_token(
    token_dir: &Path,
    legacy_token_dir: Option<&Path>,
    account_key: &str,
) -> Result<Option<OAuthToken>> {
    let hashed_path = token_path(token_dir, account_key);
    let mut candidates = vec![hashed_path.clone()];
    let legacy_in_new = legacy_token_path(token_dir, account_key);
    if !candidates.contains(&legacy_in_new) {
        candidates.push(legacy_in_new);
    }
    if let Some(dir) = legacy_token_dir {
        for path in [
            legacy_token_path(dir, account_key),
            token_path(dir, account_key),
        ] {
            if !candidates.contains(&path) {
                candidates.push(path);
            }
        }
    }
    for path in candidates {
        match fs::read(&path) {
            Ok(stored) => {
                let plaintext = decode_fallback_bytes(&stored)
                    .with_context(|| format!("decrypt OAuth token from {}", path.display()))?;
                let token: OAuthToken = serde_json::from_slice(&plaintext)
                    .with_context(|| format!("decode OAuth token from {}", path.display()))?;
                if path != hashed_path || needs_storage_upgrade(&stored) {
                    write_fallback_file_bytes(token_dir, &hashed_path, &plaintext).with_context(
                        || format!("migrate OAuth token to {}", hashed_path.display()),
                    )?;
                    if path != hashed_path
                        && let Err(err) = fs::remove_file(&path)
                        && err.kind() != std::io::ErrorKind::NotFound
                    {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "remove legacy OAuth token fallback file"
                        );
                    }
                }
                return Ok(Some(token));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
        }
    }
    Ok(None)
}

fn save_token(
    token_dir: &Path,
    legacy_token_dir: Option<&Path>,
    keychain: &dyn Keychain,
    account_key: &str,
    token: &OAuthToken,
) -> Result<bool> {
    let encoded = serde_json::to_string(token).context("encode OAuth token")?;
    match keychain.set(account_key, &encoded) {
        Ok(()) => {
            remove_fallback_files(token_dir, legacy_token_dir, account_key)
                .context("remove stale OAuth token fallback after keychain save")?;
            Ok(false)
        }
        Err(err) if keychain_unavailable(&err) => {
            write_fallback_file(token_dir, account_key, encoded.as_bytes())?;
            Ok(true)
        }
        Err(err) => Err(anyhow!("save OAuth token to OS keychain: {err}")),
    }
}

fn delete_token(
    token_dir: &Path,
    legacy_token_dir: Option<&Path>,
    keychain: &dyn Keychain,
    account_key: &str,
) -> Result<()> {
    let mut errors: Vec<String> = Vec::new();
    match keychain.delete(account_key) {
        Ok(()) => {}
        Err(err) if keychain_unavailable(&err) => {}
        Err(err) => errors.push(format!("OS keychain: {err}")),
    }
    if let Err(err) = remove_fallback_files(token_dir, legacy_token_dir, account_key) {
        errors.push(format!("fallback file: {err}"));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("remove credentials: {}", errors.join("; "))
    }
}

fn migrate_legacy_token_files(legacy_dir: &Path, token_dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(legacy_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("read {}", legacy_dir.display()));
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", legacy_dir.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect {}", entry.path().display()))?;
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        files.push(path);
    }
    files.sort();
    for source in files {
        let Some(file_name) = source.file_name() else {
            continue;
        };
        let destination = token_dir.join(file_name);
        if destination.exists() {
            let source_bytes =
                fs::read(&source).with_context(|| format!("read {}", source.display()))?;
            let destination_bytes = fs::read(&destination)
                .with_context(|| format!("read {}", destination.display()))?;
            let same = source_bytes == destination_bytes
                || match (
                    decode_fallback_bytes(&source_bytes),
                    decode_fallback_bytes(&destination_bytes),
                ) {
                    (Ok(source), Ok(destination)) => source == destination,
                    _ => false,
                };
            if same {
                remove_file_if_exists(&source).with_context(|| {
                    format!("remove migrated legacy OAuth token {}", source.display())
                })?;
            } else {
                let protected = encode_legacy_bytes(&source_bytes).with_context(|| {
                    format!(
                        "protect conflicting legacy OAuth token {}",
                        source.display()
                    )
                })?;
                if protected != source_bytes {
                    write_atomic_file(&source, &protected).with_context(|| {
                        format!(
                            "protect conflicting legacy OAuth token {}",
                            source.display()
                        )
                    })?;
                }
                tracing::warn!(
                    source = %source.display(),
                    destination = %destination.display(),
                    "legacy OAuth token file was not migrated because a different destination file exists"
                );
            }
            continue;
        }
        let source_bytes =
            fs::read(&source).with_context(|| format!("read {}", source.display()))?;
        let stored = encode_legacy_bytes(&source_bytes)
            .with_context(|| format!("protect legacy OAuth token {}", source.display()))?;
        write_atomic_file(&destination, &stored)
            .with_context(|| format!("migrate OAuth token to {}", destination.display()))?;
        remove_file_if_exists(&source)
            .with_context(|| format!("remove legacy OAuth token {}", source.display()))?;
    }
    Ok(())
}

fn fallback_file_paths(
    token_dir: &Path,
    legacy_token_dir: Option<&Path>,
    account_key: &str,
) -> Vec<PathBuf> {
    let mut paths = vec![
        token_path(token_dir, account_key),
        legacy_token_path(token_dir, account_key),
    ];
    if let Some(dir) = legacy_token_dir {
        for path in [
            token_path(dir, account_key),
            legacy_token_path(dir, account_key),
        ] {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

fn remove_fallback_files(
    token_dir: &Path,
    legacy_token_dir: Option<&Path>,
    account_key: &str,
) -> Result<()> {
    let mut errors = Vec::new();
    for path in fallback_file_paths(token_dir, legacy_token_dir, account_key) {
        if let Err(err) = remove_file_if_exists(&path) {
            errors.push(err.to_string());
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("remove {}", path.display())),
    }
}

fn write_fallback_file(token_dir: &Path, account_key: &str, data: &[u8]) -> Result<()> {
    let path = token_path(token_dir, account_key);
    write_fallback_file_bytes(token_dir, &path, data)
}

fn write_fallback_file_bytes(token_dir: &Path, path: &Path, plaintext: &[u8]) -> Result<()> {
    fs::create_dir_all(token_dir).with_context(|| format!("create {}", token_dir.display()))?;
    let stored = encode_fallback_bytes(plaintext)?;
    write_atomic_file(path, &stored)
}

fn write_atomic_file(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("resolve parent directory of {}", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("token.json");
    let tmp = parent.join(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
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
    let write_result = (|| -> Result<()> {
        file.write_all(data)
            .with_context(|| format!("write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

fn token_path(token_dir: &Path, account_key: &str) -> PathBuf {
    let digest = Sha256::digest(account_key.as_bytes());
    token_dir.join(format!("{}.json", hex::encode(digest)))
}

fn legacy_token_path(token_dir: &Path, account_key: &str) -> PathBuf {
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

#[cfg(windows)]
fn protect_with_dpapi(data: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).context("OAuth token is too large for DPAPI")?,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points at `data` for the call; DPAPI allocates `output`
    // with LocalAlloc, which is released with LocalFree below.
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error())
            .context("encrypt OAuth token with Windows DPAPI");
    }
    if output.pbData.is_null() {
        return Err(anyhow!("Windows DPAPI returned an empty encrypted token"));
    }
    let encrypted =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe { LocalFree(output.pbData as _) };
    Ok(encrypted)
}

#[cfg(windows)]
fn unprotect_with_dpapi(data: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).context("encrypted OAuth token is too large")?,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points at `data` for the call; DPAPI allocates `output`
    // with LocalAlloc, which is released with LocalFree below.
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error())
            .context("decrypt OAuth token with Windows DPAPI");
    }
    if output.pbData.is_null() {
        return Err(anyhow!("Windows DPAPI returned an empty decrypted token"));
    }
    let decrypted =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe { LocalFree(output.pbData as _) };
    Ok(decrypted)
}

fn encode_fallback_bytes(plaintext: &[u8]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    {
        let encrypted = protect_with_dpapi(plaintext)?;
        let mut stored = Vec::with_capacity(DPAPI_PREFIX.len() + encrypted.len());
        stored.extend_from_slice(DPAPI_PREFIX);
        stored.extend_from_slice(&encrypted);
        Ok(stored)
    }
    #[cfg(not(windows))]
    {
        Ok(plaintext.to_vec())
    }
}

fn encode_legacy_bytes(stored: &[u8]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    if stored.starts_with(DPAPI_PREFIX) {
        return Ok(stored.to_vec());
    }
    encode_fallback_bytes(stored)
}

fn decode_fallback_bytes(stored: &[u8]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    {
        if let Some(encrypted) = stored.strip_prefix(DPAPI_PREFIX) {
            return unprotect_with_dpapi(encrypted);
        }
        // Older builds wrote plaintext JSON fallback files. They are accepted
        // for migration and rewritten under the new format once loaded.
        Ok(stored.to_vec())
    }
    #[cfg(not(windows))]
    {
        Ok(stored.to_vec())
    }
}

fn needs_storage_upgrade(stored: &[u8]) -> bool {
    #[cfg(windows)]
    {
        !stored.starts_with(DPAPI_PREFIX)
    }
    #[cfg(not(windows))]
    {
        let _ = stored;
        false
    }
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
pub(crate) struct MockKeychain {
    entries: Mutex<HashMap<String, String>>,
    get_failure: Mutex<Option<KeychainFailure>>,
    set_failure: Mutex<Option<KeychainFailure>>,
    delete_failure: Mutex<Option<KeychainFailure>>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum KeychainFailure {
    Unavailable,
    NoStorageAccess,
    Platform,
    BadFormat,
}

#[cfg(test)]
impl KeychainFailure {
    fn to_error(self) -> keyring::Error {
        match self {
            Self::Unavailable => keyring::Error::NoDefaultStore,
            Self::NoStorageAccess => {
                keyring::Error::NoStorageAccess(Box::new(std::io::Error::other("locked")))
            }
            Self::Platform => {
                keyring::Error::PlatformFailure(Box::new(std::io::Error::other("platform failure")))
            }
            Self::BadFormat => keyring::Error::BadDataFormat(
                Vec::new(),
                Box::new(std::io::Error::other("bad data")),
            ),
        }
    }
}

#[cfg(test)]
impl MockKeychain {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            get_failure: Mutex::new(None),
            set_failure: Mutex::new(None),
            delete_failure: Mutex::new(None),
        }
    }

    pub(crate) fn unavailable() -> Self {
        let keychain = Self::new();
        keychain.fail_all(KeychainFailure::Unavailable);
        keychain
    }

    pub(crate) fn fail_all(&self, failure: KeychainFailure) {
        *self.get_failure.lock().unwrap() = Some(failure);
        *self.set_failure.lock().unwrap() = Some(failure);
        *self.delete_failure.lock().unwrap() = Some(failure);
    }

    pub(crate) fn fail_get(&self, failure: Option<KeychainFailure>) {
        *self.get_failure.lock().unwrap() = failure;
    }

    pub(crate) fn fail_set(&self, failure: Option<KeychainFailure>) {
        *self.set_failure.lock().unwrap() = failure;
    }

    pub(crate) fn fail_delete(&self, failure: Option<KeychainFailure>) {
        *self.delete_failure.lock().unwrap() = failure;
    }

    pub(crate) fn insert(&self, account_key: &str, secret: &str) {
        self.entries
            .lock()
            .unwrap()
            .insert(account_key.to_owned(), secret.to_owned());
    }

    pub(crate) fn stored(&self, account_key: &str) -> Option<String> {
        self.entries.lock().unwrap().get(account_key).cloned()
    }
}

#[cfg(test)]
impl Keychain for MockKeychain {
    fn get(&self, account_key: &str) -> Result<Option<String>, keyring::Error> {
        if let Some(failure) = *self.get_failure.lock().unwrap() {
            return Err(failure.to_error());
        }
        Ok(self.entries.lock().unwrap().get(account_key).cloned())
    }

    fn set(&self, account_key: &str, secret: &str) -> Result<(), keyring::Error> {
        if let Some(failure) = *self.set_failure.lock().unwrap() {
            return Err(failure.to_error());
        }
        self.entries
            .lock()
            .unwrap()
            .insert(account_key.to_owned(), secret.to_owned());
        Ok(())
    }

    fn delete(&self, account_key: &str) -> Result<(), keyring::Error> {
        if let Some(failure) = *self.delete_failure.lock().unwrap() {
            return Err(failure.to_error());
        }
        self.entries.lock().unwrap().remove(account_key);
        Ok(())
    }
}

#[cfg(test)]
impl CredentialStore {
    pub(crate) fn with_test_keychain(
        token_dir: impl AsRef<Path>,
        legacy_token_dir: Option<&Path>,
        keychain: Arc<MockKeychain>,
    ) -> Result<Self> {
        Self::new_inner(token_dir.as_ref(), legacy_token_dir, keychain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn test_token(access: &str, refresh: &str) -> OAuthToken {
        OAuthToken {
            access_token: access.into(),
            token_type: "Bearer".into(),
            refresh_token: refresh.into(),
            expires_at: Utc::now() + Duration::hours(1),
        }
    }

    #[test]
    fn fallback_file_round_trip_and_delete() {
        let dir = tempdir().unwrap();
        let keychain = Arc::new(MockKeychain::unavailable());
        let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        let token = test_token("access", "refresh");
        let used_fallback = store.save("account:test", &token).unwrap();
        assert!(used_fallback);
        assert!(store.using_fallback("account:test"));
        assert!(store.fallback_in_use());
        let loaded = store.load("account:test").unwrap().unwrap();
        assert_eq!(loaded, token);
        store.delete("account:test").unwrap();
        assert!(store.load("account:test").unwrap().is_none());
        assert!(!store.using_fallback("account:test"));
        assert!(!store.fallback_in_use());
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
        let keychain = Arc::new(MockKeychain::new());
        let store =
            CredentialStore::with_test_keychain(dir.path(), None, keychain.clone()).unwrap();
        let token = test_token("access", "refresh");
        let key = account_credential_key("unique-permission-id");
        let used_fallback = store.save(&key, &token).unwrap();
        assert!(!used_fallback);
        assert!(!store.fallback_in_use());
        assert!(keychain.stored(&key).is_some());
        assert_eq!(store.load(&key).unwrap(), Some(token));
        assert!(!token_path(dir.path(), &key).exists());
        store.delete(&key).unwrap();
    }

    #[test]
    fn fallback_filenames_hash_account_key() {
        let dir = tempdir().unwrap();
        let key = "account:perm_123/sensitive";
        let path = token_path(dir.path(), key);
        let expected = format!("{}.json", hex::encode(Sha256::digest(key.as_bytes())));
        assert_eq!(path.file_name().unwrap().to_str(), Some(expected.as_str()));
        assert!(!expected.contains("perm_123"));
        assert!(
            legacy_token_path(dir.path(), key)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("account_perm_123_sensitive")
        );
    }

    #[test]
    fn missing_keychain_entry_uses_existing_fallback() {
        let dir = tempdir().unwrap();
        let token = test_token("fallback-access", "fallback-refresh");
        write_fallback_file(
            dir.path(),
            "account:fallback",
            serde_json::to_string(&token).unwrap().as_bytes(),
        )
        .unwrap();
        let keychain = Arc::new(MockKeychain::new());
        let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        assert_eq!(store.load("account:fallback").unwrap(), Some(token));
        assert!(store.using_fallback("account:fallback"));
    }

    #[test]
    fn keychain_access_failure_does_not_use_stale_fallback() {
        for failure in [
            KeychainFailure::Platform,
            KeychainFailure::BadFormat,
            KeychainFailure::NoStorageAccess,
        ] {
            let dir = tempdir().unwrap();
            let token = test_token("stale-access", "stale-refresh");
            write_fallback_file(
                dir.path(),
                "account:stale",
                serde_json::to_string(&token).unwrap().as_bytes(),
            )
            .unwrap();
            let keychain = Arc::new(MockKeychain::new());
            keychain.fail_get(Some(failure));
            let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
            let err = store.load("account:stale").unwrap_err().to_string();
            assert!(err.contains("OS keychain"), "{failure:?}: {err}");
            assert!(token_path(dir.path(), "account:stale").exists());
        }
    }

    #[test]
    fn keychain_success_prefers_keychain_and_removes_stale_fallback() {
        let dir = tempdir().unwrap();
        let keychain = Arc::new(MockKeychain::new());
        let keychain_token = test_token("keychain-access", "keychain-refresh");
        keychain.insert(
            "account:both",
            &serde_json::to_string(&keychain_token).unwrap(),
        );
        write_fallback_file(
            dir.path(),
            "account:both",
            serde_json::to_string(&test_token("stale", "stale"))
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        assert_eq!(store.load("account:both").unwrap(), Some(keychain_token));
        assert!(!store.using_fallback("account:both"));
        assert!(!token_path(dir.path(), "account:both").exists());
    }

    #[test]
    fn keychain_save_removes_stale_fallback() {
        let dir = tempdir().unwrap();
        let keychain = Arc::new(MockKeychain::new());
        write_fallback_file(
            dir.path(),
            "account:clean",
            serde_json::to_string(&test_token("stale", "stale"))
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        let token = test_token("fresh-access", "fresh-refresh");
        let used_fallback = store.save("account:clean", &token).unwrap();
        assert!(!used_fallback);
        assert!(!token_path(dir.path(), "account:clean").exists());
    }

    #[test]
    fn keychain_save_access_failure_does_not_write_fallback() {
        let dir = tempdir().unwrap();
        let keychain = Arc::new(MockKeychain::new());
        keychain.fail_set(Some(KeychainFailure::Platform));
        let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        let err = store
            .save("account:failed", &test_token("a", "r"))
            .unwrap_err();
        assert!(err.to_string().contains("OS keychain"));
        assert!(!token_path(dir.path(), "account:failed").exists());
        assert!(!store.fallback_in_use());
    }

    #[test]
    fn keychain_save_propagates_stale_fallback_delete_errors() {
        let dir = tempdir().unwrap();
        let keychain = Arc::new(MockKeychain::new());
        let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        fs::create_dir_all(token_path(dir.path(), "account:blocked")).unwrap();
        let err = store
            .save("account:blocked", &test_token("a", "r"))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("remove stale OAuth token fallback"),
            "{err:#}"
        );
    }

    #[test]
    fn migrations_move_legacy_old_filename_and_hash_on_load() {
        let dir = tempdir().unwrap();
        let legacy_dir = dir.path().join("config/tokens");
        let token_dir = dir.path().join("data/tokens");
        fs::create_dir_all(&legacy_dir).unwrap();
        let key = "account:legacy-perm";
        let token = test_token("legacy-access", "legacy-refresh");
        let legacy_file = legacy_token_path(&legacy_dir, key);
        fs::write(&legacy_file, serde_json::to_string(&token).unwrap()).unwrap();

        let keychain = Arc::new(MockKeychain::unavailable());
        let store =
            CredentialStore::with_test_keychain(&token_dir, Some(&legacy_dir), keychain).unwrap();
        assert!(!legacy_dir.join(legacy_file.file_name().unwrap()).exists());
        let migrated_old_name = legacy_token_path(&token_dir, key);
        assert!(migrated_old_name.exists());
        let stored_bytes = fs::read(&migrated_old_name).unwrap();
        #[cfg(windows)]
        {
            assert!(stored_bytes.starts_with(DPAPI_PREFIX));
            assert!(!String::from_utf8_lossy(&stored_bytes).contains("legacy-refresh"));
        }
        #[cfg(not(windows))]
        assert_eq!(
            String::from_utf8(stored_bytes).unwrap(),
            serde_json::to_string(&token).unwrap()
        );

        assert_eq!(store.load(key).unwrap(), Some(token));
        let hashed = token_path(&token_dir, key);
        assert!(hashed.exists());
        assert!(!migrated_old_name.exists());
        assert!(store.fallback_in_use());
    }

    #[test]
    fn migrations_keep_already_hashed_legacy_filename() {
        let dir = tempdir().unwrap();
        let legacy_dir = dir.path().join("config/tokens");
        let token_dir = dir.path().join("data/tokens");
        fs::create_dir_all(&legacy_dir).unwrap();
        let key = "account:hashed-perm";
        let token = test_token("hashed-access", "hashed-refresh");
        let legacy_file = token_path(&legacy_dir, key);
        fs::write(&legacy_file, serde_json::to_string(&token).unwrap()).unwrap();

        let keychain = Arc::new(MockKeychain::unavailable());
        let store =
            CredentialStore::with_test_keychain(&token_dir, Some(&legacy_dir), keychain).unwrap();
        assert!(!legacy_dir.join(legacy_file.file_name().unwrap()).exists());
        let hashed = token_path(&token_dir, key);
        assert!(hashed.exists());
        assert_eq!(store.load(key).unwrap(), Some(token));
        assert!(hashed.exists());
    }

    #[test]
    fn migrations_do_not_overwrite_different_destination_file() {
        let dir = tempdir().unwrap();
        let legacy_dir = dir.path().join("config/tokens");
        let token_dir = dir.path().join("data/tokens");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::create_dir_all(&token_dir).unwrap();
        let key = "account:conflict";
        let legacy_file = legacy_token_path(&legacy_dir, key);
        let destination = token_dir.join(legacy_file.file_name().unwrap());
        let legacy_token = test_token("legacy-access", "legacy-refresh");
        let destination_token = test_token("newer-access", "newer-refresh");
        fs::write(&legacy_file, serde_json::to_string(&legacy_token).unwrap()).unwrap();
        fs::write(
            &destination,
            serde_json::to_string(&destination_token).unwrap(),
        )
        .unwrap();
        let keychain = Arc::new(MockKeychain::unavailable());
        let store =
            CredentialStore::with_test_keychain(&token_dir, Some(&legacy_dir), keychain).unwrap();
        assert!(legacy_file.exists());
        let legacy_bytes = fs::read(&legacy_file).unwrap();
        #[cfg(windows)]
        {
            assert!(legacy_bytes.starts_with(DPAPI_PREFIX));
            assert!(!String::from_utf8_lossy(&legacy_bytes).contains("legacy-refresh"));
        }
        #[cfg(not(windows))]
        assert_eq!(
            String::from_utf8(legacy_bytes).unwrap(),
            serde_json::to_string(&legacy_token).unwrap()
        );
        assert_eq!(store.load(key).unwrap(), Some(destination_token));
        assert!(legacy_file.exists());
    }

    #[test]
    fn delete_propagates_keychain_failure_but_removes_fallback() {
        let dir = tempdir().unwrap();
        let keychain = Arc::new(MockKeychain::new());
        keychain.fail_delete(Some(KeychainFailure::Platform));
        let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        let key = "account:delete-error";
        write_fallback_file(dir.path(), key, b"{}").unwrap();
        let err = store.delete(key).unwrap_err().to_string();
        assert!(err.contains("OS keychain"), "{err}");
        assert!(err.contains("remove credentials"), "{err}");
        assert!(!token_path(dir.path(), key).exists());
    }

    #[test]
    fn same_legacy_and_current_token_directory_is_left_untouched() {
        let dir = tempdir().unwrap();
        let token_dir = dir.path().join("tokens");
        fs::create_dir_all(&token_dir).unwrap();
        let key = "account:same-dir";
        let token = test_token("same-access", "same-refresh");
        let path = token_path(&token_dir, key);
        fs::write(&path, serde_json::to_string(&token).unwrap()).unwrap();
        let keychain = Arc::new(MockKeychain::unavailable());
        let store =
            CredentialStore::with_test_keychain(&token_dir, Some(&token_dir), keychain).unwrap();
        assert!(path.exists());
        assert_eq!(store.load(key).unwrap(), Some(token));
        assert!(path.exists());
    }

    #[test]
    fn delete_removes_hashed_and_legacy_fallback_files() {
        let dir = tempdir().unwrap();
        let keychain = Arc::new(MockKeychain::unavailable());
        let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        let key = "account:delete-both";
        let hashed = token_path(dir.path(), key);
        let legacy = legacy_token_path(dir.path(), key);
        fs::write(&hashed, b"{}").unwrap();
        fs::write(&legacy, b"{}").unwrap();
        store.delete(key).unwrap();
        assert!(!hashed.exists());
        assert!(!legacy.exists());
    }

    #[cfg(windows)]
    #[test]
    fn fallback_file_is_dpapi_encrypted_at_rest() {
        let dir = tempdir().unwrap();
        let key = "account:dpapi";
        let token = test_token("dpapi-access", "dpapi-refresh");
        let keychain = Arc::new(MockKeychain::unavailable());
        let store = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        assert!(store.save(key, &token).unwrap());
        let path = token_path(dir.path(), key);
        let stored = fs::read(&path).unwrap();
        assert!(stored.starts_with(DPAPI_PREFIX));
        let text = String::from_utf8_lossy(&stored);
        assert!(!text.contains("dpapi-access"));
        assert!(!text.contains("dpapi-refresh"));

        let keychain = Arc::new(MockKeychain::unavailable());
        let reopened = CredentialStore::with_test_keychain(dir.path(), None, keychain).unwrap();
        assert_eq!(reopened.load(key).unwrap(), Some(token));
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

    #[test]
    fn write_fallback_file_replaces_existing_without_leaving_temp_files() {
        let dir = tempdir().unwrap();
        let key = "account:replace";
        write_fallback_file(dir.path(), key, br#"{"access_token":"one"}"#).unwrap();
        write_fallback_file(dir.path(), key, br#"{"access_token":"two"}"#).unwrap();
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].to_str().unwrap(),
            token_path(dir.path(), key)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
        );
    }
}
