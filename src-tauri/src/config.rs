use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const SCHEMA_VERSION: u32 = 4;
pub const PROVIDER_GOOGLE_DRIVE: &str = "google-drive";
pub const DEFAULT_STEAM_REMOTE_ROOT: &str = "Steam Screenshots";
pub const DEFAULT_NVIDIA_REMOTE_ROOT: &str = "NVIDIA Screenshots";

pub fn default_extensions() -> Vec<String> {
    crate::formats::default_extensions()
}

fn now() -> DateTime<Utc> {
    Utc::now()
}

fn default_version() -> u32 {
    SCHEMA_VERSION
}

fn default_steam_remote_root() -> String {
    DEFAULT_STEAM_REMOTE_ROOT.to_owned()
}

fn default_include_existing() -> bool {
    true
}

fn default_auto_update_check() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SteamSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default = "default_steam_remote_root")]
    pub remote_root: String,
}

impl Default for SteamSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            user_id: None,
            account_id: None,
            remote_root: default_steam_remote_root(),
        }
    }
}

fn default_nvidia_remote_root() -> String {
    DEFAULT_NVIDIA_REMOTE_ROOT.to_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NvidiaSettings {
    #[serde(default)]
    pub enabled: bool,
    /// Optional manual override for the NVIDIA gallery root. Null means auto-detect.
    #[serde(default)]
    pub gallery_root: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default = "default_nvidia_remote_root")]
    pub remote_root: String,
}

impl Default for NvidiaSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            gallery_root: None,
            account_id: None,
            remote_root: default_nvidia_remote_root(),
        }
    }
}

/// Synthetic in-memory configurations used by built-in integrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrationKind {
    Steam,
    Nvidia,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GoogleOAuth {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub id: String,
    pub name: String,
    pub local_root: String,
    #[serde(default = "default_provider")]
    pub provider: String,
    pub remote_root: String,
    pub enabled: bool,
    #[serde(default = "default_extensions")]
    pub include_extensions: Vec<String>,
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
    /// Google account (permission ID) this folder uploads with.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Whether files already present when the folder was added should be uploaded.
    /// Existing configurations default to true to preserve their prior behavior.
    #[serde(default = "default_include_existing")]
    pub include_existing: bool,
    #[serde(default = "now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "now")]
    pub updated_at: DateTime<Utc>,
    /// Set only on in-memory synthetic configurations used by built-in integrations.
    #[serde(skip)]
    pub integration: Option<IntegrationKind>,
}

fn default_provider() -> String {
    PROVIDER_GOOGLE_DRIVE.to_owned()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigInput {
    pub name: String,
    pub local_root: String,
    pub remote_root: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub include_extensions: Option<Vec<String>>,
    #[serde(default)]
    pub exclude_patterns: Option<Vec<String>>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub include_existing: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default = "default_version")]
    pub version: u32,
    /// Legacy fields from the Go implementation. New installations do not use them.
    #[serde(default)]
    pub google: GoogleOAuth,
    #[serde(default)]
    pub configurations: Vec<Config>,
    #[serde(default)]
    pub steam: SteamSettings,
    #[serde(default)]
    pub nvidia: NvidiaSettings,
    /// Background GitHub release checks; enabled by default for existing and
    /// new installations unless explicitly turned off.
    #[serde(default = "default_auto_update_check")]
    pub auto_update_check: bool,
    /// Opt-in Steam Store game-name lookups. Off by default so AppIDs are
    /// never sent to Valve unless the user enables online lookup.
    #[serde(default)]
    pub steam_lookup_online: bool,
    #[serde(default = "now")]
    pub updated_at: DateTime<Utc>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            google: GoogleOAuth::default(),
            configurations: Vec::new(),
            steam: SteamSettings::default(),
            nvidia: NvidiaSettings::default(),
            auto_update_check: true,
            steam_lookup_online: false,
            updated_at: now(),
        }
    }
}

pub struct ConfigStore {
    path: PathBuf,
    settings: Settings,
}

impl ConfigStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if !path.exists() {
            let store = Self {
                path,
                settings: Settings::default(),
            };
            store.save()?;
            return Ok(store);
        }
        let bytes =
            fs::read(&path).with_context(|| format!("read configuration {}", path.display()))?;
        let mut settings: Settings = serde_json::from_slice(&bytes)
            .with_context(|| format!("decode configuration {}", path.display()))?;
        if settings.version > SCHEMA_VERSION {
            bail!(
                "configuration version {} is newer than this application supports ({SCHEMA_VERSION})",
                settings.version
            );
        }
        if settings.version < SCHEMA_VERSION {
            settings.version = SCHEMA_VERSION;
        }
        for cfg in &mut settings.configurations {
            cfg.include_extensions = normalize_extensions(&cfg.include_extensions);
            cfg.include_extensions
                .retain(|extension| crate::formats::is_supported_extension(extension));
            if cfg.include_extensions.is_empty() {
                cfg.include_extensions = default_extensions();
            }
            normalize_config(cfg).with_context(|| format!("invalid configuration {}", cfg.id))?;
        }
        if settings.steam.remote_root.trim().is_empty() {
            settings.steam.remote_root = default_steam_remote_root();
        } else {
            settings.steam.remote_root = normalize_remote_root(&settings.steam.remote_root)
                .context("invalid Steam remote folder")?;
        }
        if settings.nvidia.remote_root.trim().is_empty() {
            settings.nvidia.remote_root = default_nvidia_remote_root();
        } else {
            settings.nvidia.remote_root = normalize_remote_root(&settings.nvidia.remote_root)
                .context("invalid NVIDIA remote folder")?;
        }
        settings.nvidia.gallery_root = settings
            .nvidia
            .gallery_root
            .map(|root| root.trim().to_owned())
            .filter(|root| !root.is_empty());
        Ok(Self { path, settings })
    }

    pub fn configs(&self) -> Vec<Config> {
        self.settings.configurations.clone()
    }

    pub fn google_oauth(&self) -> GoogleOAuth {
        self.settings.google.clone()
    }

    pub fn steam_settings(&self) -> SteamSettings {
        self.settings.steam.clone()
    }

    pub fn set_steam(&mut self, mut steam: SteamSettings) -> Result<()> {
        steam.user_id = steam
            .user_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        steam.remote_root = if steam.remote_root.trim().is_empty() {
            default_steam_remote_root()
        } else {
            normalize_remote_root(&steam.remote_root)?
        };
        let old = self.settings.steam.clone();
        self.settings.steam = steam;
        if let Err(err) = self.persist() {
            self.settings.steam = old;
            return Err(err);
        }
        Ok(())
    }

    pub fn nvidia_settings(&self) -> NvidiaSettings {
        self.settings.nvidia.clone()
    }

    pub fn set_nvidia(&mut self, mut nvidia: NvidiaSettings) -> Result<()> {
        nvidia.gallery_root = nvidia
            .gallery_root
            .map(|root| root.trim().to_owned())
            .filter(|root| !root.is_empty());
        if let Some(root) = &nvidia.gallery_root
            && !Path::new(root).is_absolute()
        {
            bail!("NVIDIA gallery folder must be an absolute path");
        }
        nvidia.remote_root = if nvidia.remote_root.trim().is_empty() {
            default_nvidia_remote_root()
        } else {
            normalize_remote_root(&nvidia.remote_root)?
        };
        let old = self.settings.nvidia.clone();
        self.settings.nvidia = nvidia;
        if let Err(err) = self.persist() {
            self.settings.nvidia = old;
            return Err(err);
        }
        Ok(())
    }

    pub fn auto_update_check(&self) -> bool {
        self.settings.auto_update_check
    }

    pub fn set_auto_update_check(&mut self, enabled: bool) -> Result<()> {
        if self.settings.auto_update_check == enabled {
            return Ok(());
        }
        let previous = self.settings.auto_update_check;
        self.settings.auto_update_check = enabled;
        if let Err(err) = self.persist() {
            self.settings.auto_update_check = previous;
            return Err(err);
        }
        Ok(())
    }

    pub fn steam_lookup_online(&self) -> bool {
        self.settings.steam_lookup_online
    }

    pub fn set_steam_lookup_online(&mut self, enabled: bool) -> Result<()> {
        if self.settings.steam_lookup_online == enabled {
            return Ok(());
        }
        let previous = self.settings.steam_lookup_online;
        self.settings.steam_lookup_online = enabled;
        if let Err(err) = self.persist() {
            self.settings.steam_lookup_online = previous;
            return Err(err);
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<Config> {
        self.settings
            .configurations
            .iter()
            .find(|c| c.id == id)
            .cloned()
    }

    pub fn add(&mut self, input: ConfigInput) -> Result<Config> {
        let created = now();
        let mut cfg = Config {
            id: Uuid::new_v4().simple().to_string(),
            name: input.name,
            local_root: input.local_root,
            provider: PROVIDER_GOOGLE_DRIVE.to_owned(),
            remote_root: input.remote_root,
            enabled: input.enabled.unwrap_or(true),
            include_extensions: input.include_extensions.unwrap_or_default(),
            exclude_patterns: input.exclude_patterns.unwrap_or_default(),
            account_id: normalize_account_id(input.account_id),
            include_existing: input.include_existing.unwrap_or(true),
            created_at: created,
            updated_at: created,
            integration: None,
        };
        normalize_config(&mut cfg)?;
        validate_config(&cfg, true)?;
        self.settings.configurations.push(cfg.clone());
        if let Err(err) = self.persist() {
            self.settings.configurations.pop();
            return Err(err);
        }
        Ok(cfg)
    }

    pub fn update(&mut self, id: &str, input: ConfigInput) -> Result<Config> {
        let index = self
            .settings
            .configurations
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| anyhow!("configuration not found"))?;
        let existing = self.settings.configurations[index].clone();
        let mut cfg = Config {
            id: existing.id.clone(),
            name: input.name,
            local_root: input.local_root,
            provider: PROVIDER_GOOGLE_DRIVE.to_owned(),
            remote_root: input.remote_root,
            enabled: input.enabled.unwrap_or(existing.enabled),
            include_extensions: input
                .include_extensions
                .unwrap_or_else(|| existing.include_extensions.clone()),
            exclude_patterns: input
                .exclude_patterns
                .unwrap_or_else(|| existing.exclude_patterns.clone()),
            account_id: normalize_account_id(input.account_id),
            include_existing: existing.include_existing,
            created_at: existing.created_at,
            updated_at: now(),
            integration: None,
        };
        normalize_config(&mut cfg)?;
        validate_config(&cfg, true)?;
        self.settings.configurations[index] = cfg.clone();
        if let Err(err) = self.persist() {
            self.settings.configurations[index] = existing;
            return Err(err);
        }
        Ok(cfg)
    }

    pub fn set_account(&mut self, id: &str, account_id: Option<String>) -> Result<()> {
        let index = self
            .settings
            .configurations
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| anyhow!("configuration not found"))?;
        let old = self.settings.configurations[index].clone();
        self.settings.configurations[index].account_id = normalize_account_id(account_id);
        self.settings.configurations[index].updated_at = now();
        if let Err(err) = self.persist() {
            self.settings.configurations[index] = old;
            return Err(err);
        }
        Ok(())
    }

    pub fn set_steam_account(&mut self, account_id: Option<String>) -> Result<()> {
        let mut settings = self.settings.steam.clone();
        settings.account_id = normalize_account_id(account_id);
        self.set_steam(settings)
    }

    pub fn set_nvidia_account(&mut self, account_id: Option<String>) -> Result<()> {
        let mut settings = self.settings.nvidia.clone();
        settings.account_id = normalize_account_id(account_id);
        self.set_nvidia(settings)
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<()> {
        let index = self
            .settings
            .configurations
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| anyhow!("configuration not found"))?;
        let old = self.settings.configurations[index].clone();
        self.settings.configurations[index].enabled = enabled;
        self.settings.configurations[index].updated_at = now();
        if let Err(err) = self.persist() {
            self.settings.configurations[index] = old;
            return Err(err);
        }
        Ok(())
    }

    pub fn delete(&mut self, id: &str) -> Result<()> {
        let index = self
            .settings
            .configurations
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| anyhow!("configuration not found"))?;
        let old = self.settings.configurations.clone();
        self.settings.configurations.remove(index);
        if let Err(err) = self.persist() {
            self.settings.configurations = old;
            return Err(err);
        }
        Ok(())
    }

    fn persist(&mut self) -> Result<()> {
        self.settings.version = SCHEMA_VERSION;
        self.settings.updated_at = now();
        self.save()
    }

    fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let mut body = serde_json::to_vec_pretty(&self.settings).context("encode configuration")?;
        body.push(b'\n');
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, &body).with_context(|| format!("write {}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, &self.path).with_context(|| format!("replace {}", self.path.display()))?;
        Ok(())
    }
}

fn normalize_account_id(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn normalize_remote_root(input: &str) -> Result<String> {
    let raw = input.trim().replace('\\', "/");
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => bail!("remote folder must not contain parent segments"),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        bail!("remote folder is required");
    }
    Ok(parts.join("/"))
}

pub fn normalize_extensions(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        let mut ext = value.trim().to_lowercase();
        if ext.is_empty() {
            continue;
        }
        if !ext.starts_with('.') {
            ext.insert(0, '.');
        }
        if !out.contains(&ext) {
            out.push(ext);
        }
    }
    if out.is_empty() {
        out = default_extensions();
    }
    out
}

pub fn normalize_patterns(values: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        for line in value.replace('\\', "/").split(['\n', '\r']) {
            let pattern = line.trim();
            if pattern.is_empty() {
                continue;
            }
            glob::Pattern::new(pattern)
                .with_context(|| format!("invalid exclusion pattern {pattern:?}"))?;
            if !out.iter().any(|existing| existing == pattern) {
                out.push(pattern.to_owned());
            }
        }
    }
    Ok(out)
}

pub fn normalize_config(cfg: &mut Config) -> Result<()> {
    cfg.name = cfg.name.trim().to_owned();
    cfg.local_root = cfg.local_root.trim().to_owned();
    if !cfg.local_root.is_empty() {
        cfg.local_root = std::path::absolute(Path::new(&cfg.local_root))
            .with_context(|| format!("resolve local folder {}", cfg.local_root))?
            .to_string_lossy()
            .into_owned();
    }
    if cfg.provider.is_empty() {
        cfg.provider = PROVIDER_GOOGLE_DRIVE.to_owned();
    }
    cfg.remote_root = normalize_remote_root(&cfg.remote_root)?;
    cfg.include_extensions = normalize_extensions(&cfg.include_extensions);
    cfg.exclude_patterns = normalize_patterns(&cfg.exclude_patterns)?;
    Ok(())
}

pub fn validate_config(cfg: &Config, check_local_root: bool) -> Result<()> {
    if cfg.name.is_empty() {
        bail!("name is required");
    }
    if cfg.provider != PROVIDER_GOOGLE_DRIVE {
        bail!("unsupported provider {:?}", cfg.provider);
    }
    if cfg.local_root.is_empty() {
        bail!("local folder is required");
    }
    if !Path::new(&cfg.local_root).is_absolute() {
        bail!("local folder must be an absolute path");
    }
    if check_local_root {
        let meta = fs::metadata(&cfg.local_root)
            .with_context(|| format!("local folder is not accessible: {}", cfg.local_root))?;
        if !meta.is_dir() {
            bail!("local folder is not a directory");
        }
    }
    normalize_remote_root(&cfg.remote_root)?;
    if cfg.include_extensions.is_empty() {
        bail!("at least one file extension is required");
    }
    validate_extensions(&cfg.include_extensions)?;
    normalize_patterns(&cfg.exclude_patterns)?;
    Ok(())
}

pub fn validate_extensions(extensions: &[String]) -> Result<()> {
    let unsupported: Vec<&str> = extensions
        .iter()
        .filter(|extension| !crate::formats::is_supported_extension(extension))
        .map(String::as_str)
        .collect();
    if !unsupported.is_empty() {
        bail!(
            "unsupported image extension{}: {}; supported formats: {}",
            if unsupported.len() == 1 { "" } else { "s" },
            unsupported.join(", "),
            crate::formats::supported_format_labels()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn input(root: &Path) -> ConfigInput {
        ConfigInput {
            name: " Screenshots ".into(),
            local_root: root.to_string_lossy().into_owned(),
            remote_root: "/My Screenshots/Work/".into(),
            enabled: Some(true),
            include_extensions: Some(vec!["PNG".into(), ".jpg".into(), "png".into()]),
            exclude_patterns: Some(vec![" temp/* ".into(), "temp/*".into()]),
            account_id: None,
            include_existing: None,
        }
    }

    #[test]
    fn persists_and_normalizes_configuration() {
        let root = tempdir().unwrap();
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut store = ConfigStore::open(&path).unwrap();
        let added = store.add(input(root.path())).unwrap();
        assert_eq!(added.name, "Screenshots");
        assert_eq!(added.remote_root, "My Screenshots/Work");
        assert_eq!(added.include_extensions, vec![".png", ".jpg"]);
        assert_eq!(added.exclude_patterns, vec!["temp/*"]);

        let reopened = ConfigStore::open(&path).unwrap();
        assert_eq!(reopened.configs().len(), 1);
        assert_eq!(reopened.configs()[0].id, added.id);
    }

    #[test]
    fn updates_enabled_state_and_deletes() {
        let root = tempdir().unwrap();
        let dir = tempdir().unwrap();
        let mut store = ConfigStore::open(dir.path().join("config.json")).unwrap();
        let added = store.add(input(root.path())).unwrap();
        store.set_enabled(&added.id, false).unwrap();
        assert!(!store.get(&added.id).unwrap().enabled);
        store.delete(&added.id).unwrap();
        assert!(store.configs().is_empty());
    }

    #[test]
    fn update_preserves_explicit_account_choice_and_allows_clearing() {
        let root = tempdir().unwrap();
        let dir = tempdir().unwrap();
        let mut store = ConfigStore::open(dir.path().join("config.json")).unwrap();
        let mut add_input = input(root.path());
        add_input.account_id = Some("acct-1".into());
        let added = store.add(add_input).unwrap();
        assert_eq!(added.account_id.as_deref(), Some("acct-1"));

        let mut same = input(root.path());
        same.account_id = Some("acct-1".into());
        let kept = store.update(&added.id, same).unwrap();
        assert_eq!(kept.account_id.as_deref(), Some("acct-1"));

        let cleared = store.update(&added.id, input(root.path())).unwrap();
        assert!(cleared.account_id.is_none());
    }

    #[test]
    fn rejects_invalid_input() {
        let root = tempdir().unwrap();
        let dir = tempdir().unwrap();
        let mut store = ConfigStore::open(dir.path().join("config.json")).unwrap();

        let mut bad = input(root.path());
        bad.name = " ".into();
        assert!(store.add(bad).is_err());

        let mut bad = input(root.path());
        bad.remote_root = "../escape".into();
        assert!(store.add(bad).is_err());

        let mut bad = input(root.path());
        bad.local_root = root.path().join("missing").to_string_lossy().into_owned();
        assert!(store.add(bad).is_err());

        let mut bad = input(root.path());
        bad.exclude_patterns = Some(vec!["[".into()]);
        assert!(store.add(bad).is_err());
    }

    #[test]
    fn default_extensions_exclude_heic_and_reject_unsupported_formats() {
        let defaults = default_extensions();
        assert!(defaults.contains(&".png".to_owned()));
        assert!(defaults.contains(&".webp".to_owned()));
        assert!(defaults.contains(&".tiff".to_owned()));
        assert!(!defaults.contains(&".heic".to_owned()));

        let root = tempdir().unwrap();
        let dir = tempdir().unwrap();
        let mut store = ConfigStore::open(dir.path().join("config.json")).unwrap();

        let mut with_heic = input(root.path());
        with_heic.include_extensions = Some(vec![".png".into(), ".heic".into()]);
        let err = store.add(with_heic).unwrap_err().to_string();
        assert!(err.contains("unsupported image extension"), "{err}");
        assert!(err.contains(".heic"), "{err}");

        let mut with_heic = input(root.path());
        with_heic.include_extensions = Some(vec![".heic".into()]);
        assert!(store.add(with_heic).is_err());
    }

    #[test]
    fn loading_configs_migrates_legacy_heic_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let root_a = dir.path().join("a");
        let root_b = dir.path().join("b");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();
        let body = serde_json::json!({
            "version": 4,
            "google": {"clientId": "", "clientSecret": ""},
            "configurations": [
                {
                    "id": "mixed",
                    "name": "Mixed",
                    "localRoot": root_a.to_string_lossy(),
                    "provider": "google-drive",
                    "remoteRoot": "Screenshots",
                    "enabled": true,
                    "includeExtensions": [".png", ".heic"],
                    "excludePatterns": [],
                    "createdAt": "2026-01-01T00:00:00Z",
                    "updatedAt": "2026-01-01T00:00:00Z"
                },
                {
                    "id": "heic-only",
                    "name": "HEIC only",
                    "localRoot": root_b.to_string_lossy(),
                    "provider": "google-drive",
                    "remoteRoot": "Screenshots",
                    "enabled": true,
                    "includeExtensions": [".heic"],
                    "excludePatterns": [],
                    "createdAt": "2026-01-01T00:00:00Z",
                    "updatedAt": "2026-01-01T00:00:00Z"
                }
            ],
            "updatedAt": "2026-01-01T00:00:00Z"
        });
        fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();

        let store = ConfigStore::open(&path).unwrap();
        let configs = store.configs();
        assert_eq!(configs[0].include_extensions, vec![".png"]);
        assert_eq!(
            configs[1].include_extensions,
            crate::formats::default_extensions()
        );
    }

    #[test]
    fn migrates_version_one_settings_to_integration_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{"version":1,"google":{"clientId":"","clientSecret":""},"configurations":[],"updatedAt":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        let mut store = ConfigStore::open(&path).unwrap();
        assert_eq!(store.settings.version, SCHEMA_VERSION);
        assert!(!store.steam_settings().enabled);
        assert_eq!(store.steam_settings().user_id, None);
        assert_eq!(store.steam_settings().remote_root, "Steam Screenshots");
        assert!(!store.nvidia_settings().enabled);
        assert_eq!(store.nvidia_settings().gallery_root, None);
        assert_eq!(store.nvidia_settings().remote_root, "NVIDIA Screenshots");

        store
            .set_steam(SteamSettings {
                enabled: true,
                user_id: Some("181608701".into()),
                account_id: None,
                remote_root: "Steam Screenshots".into(),
            })
            .unwrap();
        let gallery = dir.path().join("Nvidia Recordings");
        store
            .set_nvidia(NvidiaSettings {
                enabled: true,
                gallery_root: Some(gallery.to_string_lossy().into_owned()),
                account_id: None,
                remote_root: "NVIDIA Screenshots".into(),
            })
            .unwrap();
        let persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted["version"], 4);
        assert_eq!(persisted["steam"]["enabled"], true);
        assert_eq!(persisted["steam"]["userId"], "181608701");
        assert_eq!(persisted["nvidia"]["enabled"], true);
        assert_eq!(
            persisted["nvidia"]["galleryRoot"],
            gallery.to_string_lossy().as_ref()
        );

        let reloaded = ConfigStore::open(&path).unwrap();
        assert_eq!(
            reloaded.nvidia_settings().gallery_root.as_deref(),
            Some(gallery.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn migrates_version_two_settings_without_losing_folders_or_steam() {
        let root = tempdir().unwrap();
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let body = serde_json::json!({
            "version": 2,
            "google": {"clientId": "", "clientSecret": ""},
            "configurations": [{
                "id": "folder-1",
                "name": "Screenshots",
                "localRoot": root.path().to_string_lossy(),
                "provider": "google-drive",
                "remoteRoot": "Screenshots",
                "enabled": true,
                "includeExtensions": [".png"],
                "excludePatterns": [],
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:00:00Z"
            }],
            "steam": {
                "enabled": true,
                "userId": "181608701",
                "remoteRoot": "My Steam Shots"
            },
            "updatedAt": "2026-01-01T00:00:00Z"
        });
        fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
        let store = ConfigStore::open(&path).unwrap();
        assert_eq!(store.settings.version, 4);
        assert_eq!(store.configs().len(), 1);
        assert_eq!(store.configs()[0].id, "folder-1");
        assert!(store.steam_settings().enabled);
        assert_eq!(store.steam_settings().user_id.as_deref(), Some("181608701"));
        assert_eq!(store.steam_settings().remote_root, "My Steam Shots");
        assert!(!store.nvidia_settings().enabled);
        assert_eq!(store.nvidia_settings().gallery_root, None);
        assert_eq!(store.nvidia_settings().remote_root, "NVIDIA Screenshots");
        assert!(store.auto_update_check());
        assert!(!store.steam_lookup_online());
    }

    #[test]
    fn persists_privacy_settings_with_migration_safe_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{"version":4,"google":{"clientId":"","clientSecret":""},"configurations":[],"updatedAt":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        let mut store = ConfigStore::open(&path).unwrap();
        assert!(store.auto_update_check());
        assert!(!store.steam_lookup_online());

        store.set_auto_update_check(false).unwrap();
        store.set_steam_lookup_online(true).unwrap();
        let persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted["autoUpdateCheck"], false);
        assert_eq!(persisted["steamLookupOnline"], true);

        let reopened = ConfigStore::open(&path).unwrap();
        assert!(!reopened.auto_update_check());
        assert!(reopened.steam_lookup_online());
    }

    #[test]
    fn loads_legacy_go_settings_shape() {
        let root = tempdir().unwrap();
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let body = serde_json::json!({
            "version": 1,
            "google": {"clientId": "legacy-id", "clientSecret": "legacy-secret"},
            "configurations": [{
                "id": "legacy",
                "name": "Legacy",
                "localRoot": root.path().to_string_lossy(),
                "provider": "google-drive",
                "remoteRoot": "Screenshots",
                "enabled": true,
                "includeExtensions": [".png"],
                "excludePatterns": [],
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:00:00Z"
            }],
            "updatedAt": "2026-01-01T00:00:00Z"
        });
        fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
        let store = ConfigStore::open(&path).unwrap();
        assert_eq!(store.google_oauth().client_id, "legacy-id");
        assert_eq!(store.configs().len(), 1);
        assert_eq!(store.configs()[0].id, "legacy");
    }
}
