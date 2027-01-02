use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use reqwest::Client;
use serde::Serialize;

use crate::config::{
    Config, ConfigInput, ConfigStore, GoogleOAuth, IntegrationKind, NvidiaSettings,
    PROVIDER_GOOGLE_DRIVE, SteamSettings,
};
use crate::credentials::{
    CredentialStore, OAuthToken, account_credential_key, credential_key_for_config,
};
use crate::drive::{AboutInfo, DriveClient, DriveError};
use crate::engine::Engine;
use crate::files;
use crate::gallery;
use crate::nvidia::{self, GalleryInfo};
use crate::oauth::{self, AuthorizeOptions};
use crate::oauth_config;
use crate::paths::AppPaths;
use crate::steam::{self, AccountSelection, SteamAccount, SteamInstallation};
use crate::store::{AccountRecord, ActivityCounts, GalleryMetadataUpdate, QueueStats, UploadStore};
use crate::updates::{self, DownloadedUpdate, UpdateDownloadProgress, UpdateStatus};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    pub permission_id: String,
    pub email: String,
    pub display_name: String,
    pub auth_status: String,
    pub storage_limit: Option<u64>,
    pub storage_usage: Option<u64>,
}

impl From<AccountRecord> for AccountView {
    fn from(value: AccountRecord) -> Self {
        Self {
            permission_id: value.permission_id,
            email: value.email,
            display_name: value.display_name,
            auth_status: value.auth_status,
            storage_limit: value.storage_limit,
            storage_usage: value.storage_usage,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigView {
    pub config: Config,
    pub connected: bool,
    pub auth_ready: bool,
    pub watcher_active: bool,
    pub runtime_error: Option<String>,
    pub queue: QueueStats,
    pub account: Option<AccountView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadActivity {
    pub job_id: i64,
    pub config_id: String,
    pub config_name: String,
    pub file_name: String,
    pub relative_path: String,
    pub is_steam: bool,
    pub is_nvidia: bool,
    pub state: String,
    pub bytes_uploaded: u64,
    pub bytes_total: u64,
    pub attempts: i64,
    pub error: Option<String>,
    pub updated_at: chrono::DateTime<Utc>,
    pub source_missing: bool,
    pub can_retry: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GalleryItem {
    pub job_id: i64,
    pub config_id: String,
    pub config_name: String,
    pub title: String,
    pub file_name: String,
    pub relative_path: String,
    pub is_steam: bool,
    pub is_nvidia: bool,
    pub state: String,
    pub bytes_total: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub image_created_at: chrono::DateTime<Utc>,
    pub image_modified_at: Option<chrono::DateTime<Utc>>,
    pub uploaded_at: chrono::DateTime<Utc>,
    pub destination: String,
    pub remote_file_id: Option<String>,
    pub error: Option<String>,
}

pub const DEFAULT_GALLERY_PAGE_LIMIT: usize = 500;
pub const MAX_GALLERY_PAGE_LIMIT: usize = 5000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GalleryPage {
    pub items: Vec<GalleryItem>,
    pub total: u64,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamView {
    pub enabled: bool,
    pub available: bool,
    pub needs_account: bool,
    pub installation_path: Option<String>,
    pub screenshots_path: Option<String>,
    pub accounts: Vec<SteamAccount>,
    pub selected_user_id: Option<String>,
    pub selected_account_name: Option<String>,
    pub remote_root: String,
    pub config_id: Option<String>,
    pub connected: bool,
    pub auth_ready: bool,
    pub watcher_active: bool,
    pub runtime_error: Option<String>,
    pub discovery_error: Option<String>,
    pub queue: QueueStats,
    pub account: Option<AccountView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NvidiaView {
    pub enabled: bool,
    pub available: bool,
    pub gallery_root: Option<String>,
    pub gallery_source: Option<String>,
    pub manual_root: Option<String>,
    pub remote_root: String,
    pub config_id: Option<String>,
    pub connected: bool,
    pub auth_ready: bool,
    pub watcher_active: bool,
    pub runtime_error: Option<String>,
    pub discovery_error: Option<String>,
    pub queue: QueueStats,
    pub account: Option<AccountView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    pub running: bool,
    pub oauth_configured: bool,
    pub credential_fallback: bool,
    pub auto_update_check: bool,
    pub steam_lookup_online: bool,
    pub update_status: Option<UpdateStatus>,
    pub configs: Vec<ConfigView>,
    pub steam: SteamView,
    pub nvidia: NvidiaView,
    pub activity: Vec<UploadActivity>,
    pub activity_counts: ActivityCounts,
    pub accounts: Vec<AccountView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectOutcome {
    pub used_fallback: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RevokeOutcome {
    pub remote_revoked: bool,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FolderPreview {
    pub file_count: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClearThumbnailsOutcome {
    pub removed_files: u64,
    pub freed_bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClearHistoryOutcome {
    pub removed_jobs: u64,
    pub removed_thumbnails: u64,
}

#[derive(Debug, Clone, Default)]
struct SteamRuntimeInfo {
    settings: SteamSettings,
    installation: Option<SteamInstallation>,
    accounts: Vec<SteamAccount>,
    selected: Option<SteamAccount>,
    synthetic: Option<Config>,
    needs_account: bool,
    discovery_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct NvidiaRuntimeInfo {
    settings: NvidiaSettings,
    gallery: Option<GalleryInfo>,
    synthetic: Option<Config>,
    discovery_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct UpdateCache {
    status: Option<UpdateStatus>,
    etag: Option<String>,
}

pub struct Service {
    pub paths: AppPaths,
    pub configs: Mutex<ConfigStore>,
    pub uploads: Arc<UploadStore>,
    pub credentials: Arc<CredentialStore>,
    pub http: Client,
    pub engine: Engine,
    connecting: Arc<Mutex<HashSet<String>>>,
    connected: Mutex<HashSet<String>>,
    steam: Mutex<SteamRuntimeInfo>,
    nvidia: Mutex<NvidiaRuntimeInfo>,
    update_cache: Mutex<UpdateCache>,
    update_check_lock: tokio::sync::Mutex<()>,
    update_download_lock: tokio::sync::Mutex<()>,
    update_wake: Arc<tokio::sync::Notify>,
    update_scheduler_started: AtomicBool,
    revoke_endpoint: String,
}

impl Service {
    pub fn new(paths: AppPaths) -> Result<Arc<Self>> {
        let credentials = Arc::new(CredentialStore::new_with_legacy(
            &paths.token_dir,
            Some(&paths.legacy_token_dir),
        )?);
        Self::new_with_credentials(paths, credentials, oauth::REVOKE_ENDPOINT.to_owned())
    }

    fn new_with_credentials(
        paths: AppPaths,
        credentials: Arc<CredentialStore>,
        revoke_endpoint: String,
    ) -> Result<Arc<Self>> {
        let config_store = ConfigStore::open(&paths.config_file)?;
        let uploads = Arc::new(UploadStore::open(&paths.database)?);
        uploads
            .recover_interrupted()
            .context("recover interrupted uploads at startup")?;
        if let Ok(valid_job_ids) = uploads.all_job_ids() {
            let pruned =
                gallery::prune_thumbnail_cache(&paths.data_dir, &valid_job_ids, SystemTime::now());
            if pruned.removed > 0 {
                tracing::debug!(
                    removed = pruned.removed,
                    freed_bytes = pruned.freed_bytes,
                    "pruned gallery thumbnail cache"
                );
            }
        }
        let http = Client::builder()
            .user_agent(format!("ScreenshotUploader/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(600))
            .build()
            .context("create HTTP client")?;
        let steam_cache_path = paths.data_dir.join("steam_games.json");
        let engine = Engine::new(
            uploads.clone(),
            credentials.clone(),
            http.clone(),
            steam_cache_path,
        );
        engine.set_steam_lookup_online(config_store.steam_lookup_online());
        Ok(Arc::new(Self {
            paths,
            configs: Mutex::new(config_store),
            uploads,
            credentials,
            http,
            engine,
            connecting: Arc::new(Mutex::new(HashSet::new())),
            connected: Mutex::new(HashSet::new()),
            steam: Mutex::new(SteamRuntimeInfo::default()),
            nvidia: Mutex::new(NvidiaRuntimeInfo::default()),
            update_cache: Mutex::new(UpdateCache::default()),
            update_check_lock: tokio::sync::Mutex::new(()),
            update_download_lock: tokio::sync::Mutex::new(()),
            update_wake: Arc::new(tokio::sync::Notify::new()),
            update_scheduler_started: AtomicBool::new(false),
            revoke_endpoint,
        }))
    }

    pub async fn reload(&self) -> Result<()> {
        let (configs, legacy, steam_settings, nvidia_settings, steam_lookup_online) = {
            let store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            (
                store.configs(),
                store.google_oauth(),
                store.steam_settings(),
                store.nvidia_settings(),
                store.steam_lookup_online(),
            )
        };
        self.engine.set_steam_lookup_online(steam_lookup_online);
        let (steam_info, nvidia_info) = tokio::try_join!(
            Self::discover_steam_runtime(steam_settings),
            Self::discover_nvidia_runtime(nvidia_settings),
        )?;
        let mut engine_configs = configs.clone();
        if let Some(steam_config) = &steam_info.synthetic {
            engine_configs.push(steam_config.clone());
        }
        if let Some(nvidia_config) = &nvidia_info.synthetic {
            engine_configs.push(nvidia_config.clone());
        }

        // Cache token presence so status polling never touches the OS keychain
        // repeatedly.
        let mut connected = HashSet::new();
        for config in &engine_configs {
            let key = credential_key_for_config(config);
            if self
                .credentials
                .load_async(&key)
                .await
                .ok()
                .flatten()
                .is_some()
            {
                connected.insert(config.id.clone());
            }
        }
        for account in self.uploads.list_accounts()? {
            let key = account_credential_key(&account.permission_id);
            let _ = self.credentials.load_async(&key).await;
        }
        if let Ok(mut cache) = self.connected.lock() {
            *cache = connected;
        }
        if let Ok(mut current) = self.steam.lock() {
            *current = steam_info;
        }
        if let Ok(mut current) = self.nvidia.lock() {
            *current = nvidia_info;
        }
        self.engine.reload(&engine_configs, &legacy).await
    }

    async fn discover_steam_runtime(settings: SteamSettings) -> Result<SteamRuntimeInfo> {
        tokio::task::spawn_blocking(move || Self::build_steam_runtime(&settings))
            .await
            .context("Steam discovery task failed")
    }

    async fn discover_nvidia_runtime(settings: NvidiaSettings) -> Result<NvidiaRuntimeInfo> {
        tokio::task::spawn_blocking(move || Self::build_nvidia_runtime(&settings))
            .await
            .context("NVIDIA discovery task failed")
    }

    fn build_steam_runtime(settings: &SteamSettings) -> SteamRuntimeInfo {
        let mut info = SteamRuntimeInfo {
            settings: settings.clone(),
            ..Default::default()
        };
        let installation = match steam::discover_installation() {
            Ok(installation) => installation,
            Err(err) => {
                info.discovery_error = Some(err.to_string());
                return info;
            }
        };
        let accounts = steam::discover_accounts(&installation.root);
        info.accounts = accounts.clone();
        info.installation = Some(installation.clone());
        match steam::select_account(&accounts, settings.user_id.as_deref()) {
            AccountSelection::Selected(account) => info.selected = Some(account),
            AccountSelection::NeedsSelection => info.needs_account = true,
            AccountSelection::NoAccounts => {
                info.discovery_error =
                    Some("No Steam account with a screenshots folder was found.".into());
            }
        }
        if settings.enabled
            && let Some(selected) = &info.selected
        {
            match Self::make_steam_config(settings, &installation, selected) {
                Ok(config) => info.synthetic = Some(config),
                Err(err) => info.discovery_error = Some(err.to_string()),
            }
        }
        info
    }

    fn make_steam_config(
        settings: &SteamSettings,
        installation: &SteamInstallation,
        selected: &SteamAccount,
    ) -> Result<Config> {
        let local_root = steam::screenshots_remote_dir(&installation.root, &selected.id);
        if !local_root.is_dir() {
            bail!(
                "Steam screenshots folder was not found at {}",
                local_root.display()
            );
        }
        let now = Utc::now();
        Ok(Config {
            id: steam::config_id(&selected.id),
            name: "Steam Screenshots".into(),
            local_root: local_root.to_string_lossy().into_owned(),
            provider: PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: settings.remote_root.clone(),
            enabled: true,
            include_extensions: vec![".jpg".into(), ".jpeg".into(), ".png".into()],
            exclude_patterns: Vec::new(),
            account_id: settings.account_id.clone(),
            include_existing: true,
            created_at: now,
            updated_at: now,
            integration: Some(IntegrationKind::Steam),
        })
    }

    fn build_nvidia_runtime(settings: &NvidiaSettings) -> NvidiaRuntimeInfo {
        let mut info = NvidiaRuntimeInfo {
            settings: settings.clone(),
            ..Default::default()
        };
        let gallery = match nvidia::discover_gallery(settings.gallery_root.as_deref()) {
            Ok(gallery) => gallery,
            Err(err) => {
                info.discovery_error = Some(err.to_string());
                return info;
            }
        };
        tracing::debug!(
            root = %gallery.root.display(),
            source = gallery.source,
            images = gallery.image_count,
            "NVIDIA gallery resolved"
        );
        info.gallery = Some(gallery.clone());
        if settings.enabled {
            match Self::make_nvidia_config(settings, &gallery) {
                Ok(config) => info.synthetic = Some(config),
                Err(err) => info.discovery_error = Some(err.to_string()),
            }
        }
        info
    }

    fn make_nvidia_config(settings: &NvidiaSettings, gallery: &GalleryInfo) -> Result<Config> {
        if !gallery.root.is_dir() {
            bail!(
                "NVIDIA gallery folder was not found at {}",
                gallery.root.display()
            );
        }
        let now = Utc::now();
        Ok(Config {
            id: nvidia::CONFIG_ID.into(),
            name: nvidia::CONFIG_NAME.into(),
            local_root: gallery.root.to_string_lossy().into_owned(),
            provider: PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: settings.remote_root.clone(),
            enabled: true,
            include_extensions: vec![".png".into(), ".jpg".into(), ".jpeg".into()],
            exclude_patterns: Vec::new(),
            account_id: settings.account_id.clone(),
            include_existing: true,
            created_at: now,
            updated_at: now,
            integration: Some(IntegrationKind::Nvidia),
        })
    }

    fn account_for_config(&self, config: &Config) -> Option<String> {
        config.account_id.clone().or_else(|| {
            if config.integration == Some(IntegrationKind::Steam) {
                self.configs
                    .lock()
                    .ok()
                    .and_then(|store| store.steam_settings().account_id)
            } else if config.integration == Some(IntegrationKind::Nvidia) {
                self.configs
                    .lock()
                    .ok()
                    .and_then(|store| store.nvidia_settings().account_id)
            } else {
                None
            }
        })
    }

    async fn save_account_connection(
        &self,
        account_id: &str,
        token: &OAuthToken,
        about: &AboutInfo,
    ) -> Result<bool> {
        let used_fallback = self
            .credentials
            .save_async(&account_credential_key(account_id), token)
            .await?;
        self.uploads.upsert_account(&AccountRecord {
            permission_id: account_id.to_owned(),
            email: about.email_address.clone().unwrap_or_default(),
            display_name: about.display_name.clone().unwrap_or_default(),
            auth_status: "connected".into(),
            storage_limit: about.storage_limit,
            storage_usage: about.storage_usage,
        })?;
        Ok(used_fallback)
    }

    async fn bind_config_account(&self, config: &Config, account_id: &str) -> Result<()> {
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            match config.integration {
                Some(IntegrationKind::Steam) => {
                    store.set_steam_account(Some(account_id.to_owned()))?;
                }
                Some(IntegrationKind::Nvidia) => {
                    store.set_nvidia_account(Some(account_id.to_owned()))?;
                }
                None => {
                    store.set_account(&config.id, Some(account_id.to_owned()))?;
                }
            }
        }
        self.uploads
            .bind_config_account(&config.id, account_id, &config.remote_root)?;
        let account_key = account_credential_key(account_id);
        if account_key != config.id {
            let _ = self.credentials.delete_async(&config.id).await;
        }
        Ok(())
    }

    async fn connect_with_existing_token(
        &self,
        config: &Config,
        account_id: &str,
        token: &OAuthToken,
        oauth_client: &oauth_config::ResolvedClient,
    ) -> Result<Option<ConnectOutcome>> {
        let credential_key = account_credential_key(account_id);
        let drive = DriveClient::new(
            self.http.clone(),
            oauth_client.clone(),
            token.clone(),
            credential_key,
            self.credentials.clone(),
        )
        .with_store(self.uploads.clone());
        let about = match drive.test().await {
            Ok(about) => about,
            Err(DriveError::AuthRequired(_)) => return Ok(None),
            Err(err) => return Err(anyhow!("verify Google Drive access: {err}")),
        };
        let used_fallback = self
            .save_account_connection(account_id, token, &about)
            .await?;
        self.bind_config_account(config, account_id).await?;
        self.uploads.retry_config(&config.id)?;
        self.reload().await?;
        self.engine.mark_connected(&config.id);
        Ok(Some(ConnectOutcome { used_fallback }))
    }

    fn target_config(&self, id: &str) -> Result<Config> {
        if let Some(config) = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .get(id)
        {
            return Ok(config);
        }
        if let Ok(info) = self.steam.lock()
            && let Some(config) = &info.synthetic
            && config.id == id
        {
            return Ok(config.clone());
        }
        if let Ok(info) = self.nvidia.lock()
            && let Some(config) = &info.synthetic
            && config.id == id
        {
            return Ok(config.clone());
        }
        bail!("configuration not found")
    }

    pub fn status(&self) -> Result<AppStatus> {
        let (configs, legacy, auto_update_check, steam_lookup_online) = {
            let store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            (
                store.configs(),
                store.google_oauth(),
                store.auto_update_check(),
                store.steam_lookup_online(),
            )
        };
        let update_status = self.cached_update_status();
        let snapshot = self.engine.snapshot();
        let oauth_configured =
            oauth_config::is_configured(&legacy.client_id, &legacy.client_secret);
        let connected_cache = self
            .connected
            .lock()
            .map(|cache| cache.clone())
            .unwrap_or_default();
        let accounts: Vec<AccountView> = self
            .uploads
            .list_accounts()?
            .into_iter()
            .map(AccountView::from)
            .collect();
        let account_lookup: HashMap<String, AccountView> = accounts
            .iter()
            .map(|account| (account.permission_id.clone(), account.clone()))
            .collect();
        let queue_stats = self.uploads.stats_by_config()?;
        let mut config_lookup: HashMap<String, (String, bool, bool)> = configs
            .iter()
            .map(|config| {
                (
                    config.id.clone(),
                    (
                        config.name.clone(),
                        config.integration == Some(IntegrationKind::Steam),
                        config.integration == Some(IntegrationKind::Nvidia),
                    ),
                )
            })
            .collect();
        let mut views = Vec::with_capacity(configs.len());
        for config in &configs {
            let auth_ready = snapshot.auth_ready.contains(&config.id);
            let connected = auth_ready || connected_cache.contains(&config.id);
            let watcher_active = snapshot.watchers.contains(&config.id);
            let runtime_error = snapshot.errors.get(&config.id).cloned();
            let queue = queue_stats.get(&config.id).cloned().unwrap_or_default();
            let account = config
                .account_id
                .as_ref()
                .and_then(|id| account_lookup.get(id).cloned());
            views.push(ConfigView {
                config: config.clone(),
                connected,
                auth_ready,
                watcher_active,
                runtime_error,
                queue,
                account,
            });
        }

        let steam_info = self
            .steam
            .lock()
            .map(|info| info.clone())
            .unwrap_or_default();
        let synthetic = steam_info.synthetic.as_ref();
        let synthetic_id = synthetic.map(|config| config.id.clone());
        let auth_ready = synthetic_id
            .as_ref()
            .is_some_and(|id| snapshot.auth_ready.contains(id));
        let connected = synthetic_id
            .as_ref()
            .is_some_and(|id| auth_ready || connected_cache.contains(id));
        let watcher_active = synthetic_id
            .as_ref()
            .is_some_and(|id| snapshot.watchers.contains(id));
        let runtime_error = synthetic_id
            .as_ref()
            .and_then(|id| snapshot.errors.get(id).cloned());
        let queue = match &synthetic_id {
            Some(id) => queue_stats.get(id).cloned().unwrap_or_default(),
            None => QueueStats::default(),
        };
        let screenshots_path = synthetic
            .map(|config| config.local_root.clone())
            .or_else(|| {
                steam_info
                    .installation
                    .as_ref()
                    .zip(steam_info.selected.as_ref())
                    .map(|(installation, selected)| {
                        steam::screenshots_remote_dir(&installation.root, &selected.id)
                            .to_string_lossy()
                            .into_owned()
                    })
            });
        let steam_view = SteamView {
            enabled: steam_info.settings.enabled,
            available: steam_info.installation.is_some(),
            needs_account: steam_info.needs_account,
            installation_path: steam_info
                .installation
                .as_ref()
                .map(|installation| installation.root.to_string_lossy().into_owned()),
            screenshots_path,
            selected_account_name: steam_info.selected.as_ref().map(SteamAccount::display_name),
            selected_user_id: steam_info
                .selected
                .as_ref()
                .map(|account| account.id.clone()),
            accounts: steam_info.accounts.clone(),
            remote_root: steam_info.settings.remote_root.clone(),
            config_id: synthetic_id,
            connected,
            auth_ready,
            watcher_active,
            runtime_error,
            discovery_error: steam_info.discovery_error.clone(),
            queue,
            account: steam_info
                .settings
                .account_id
                .as_ref()
                .and_then(|id| account_lookup.get(id).cloned()),
        };

        if let Some(config) = synthetic {
            config_lookup.insert(
                config.id.clone(),
                (
                    config.name.clone(),
                    config.integration == Some(IntegrationKind::Steam),
                    false,
                ),
            );
        }

        let nvidia_info = self
            .nvidia
            .lock()
            .map(|info| info.clone())
            .unwrap_or_default();
        let nvidia_synthetic = nvidia_info.synthetic.as_ref();
        let nvidia_id = nvidia_synthetic.map(|config| config.id.clone());
        let nvidia_auth_ready = nvidia_id
            .as_ref()
            .is_some_and(|id| snapshot.auth_ready.contains(id));
        let nvidia_connected = nvidia_id
            .as_ref()
            .is_some_and(|id| nvidia_auth_ready || connected_cache.contains(id));
        let nvidia_watcher_active = nvidia_id
            .as_ref()
            .is_some_and(|id| snapshot.watchers.contains(id));
        let nvidia_runtime_error = nvidia_id
            .as_ref()
            .and_then(|id| snapshot.errors.get(id).cloned());
        let nvidia_queue = match &nvidia_id {
            Some(id) => queue_stats.get(id).cloned().unwrap_or_default(),
            None => QueueStats::default(),
        };
        let nvidia_view = NvidiaView {
            enabled: nvidia_info.settings.enabled,
            available: nvidia_info.gallery.is_some(),
            gallery_root: nvidia_info
                .gallery
                .as_ref()
                .map(|gallery| gallery.root.to_string_lossy().into_owned())
                .or_else(|| nvidia_synthetic.map(|config| config.local_root.clone())),
            gallery_source: nvidia_info
                .gallery
                .as_ref()
                .map(|gallery| gallery.source.to_owned()),
            manual_root: nvidia_info.settings.gallery_root.clone(),
            remote_root: nvidia_info.settings.remote_root.clone(),
            config_id: nvidia_id,
            connected: nvidia_connected,
            auth_ready: nvidia_auth_ready,
            watcher_active: nvidia_watcher_active,
            runtime_error: nvidia_runtime_error,
            discovery_error: nvidia_info.discovery_error.clone(),
            queue: nvidia_queue,
            account: nvidia_info
                .settings
                .account_id
                .as_ref()
                .and_then(|id| account_lookup.get(id).cloned()),
        };
        if let Some(config) = nvidia_synthetic {
            config_lookup.insert(
                config.id.clone(),
                (
                    config.name.clone(),
                    false,
                    config.integration == Some(IntegrationKind::Nvidia),
                ),
            );
        }

        let activity_counts = self.uploads.activity_counts()?;
        let live_progress = self.engine.upload_progress();
        let records = self.uploads.recent_activity(100)?;
        let mut activity = Vec::with_capacity(records.len());
        for record in records {
            let (config_name, is_steam, is_nvidia) = config_lookup
                .get(&record.config_id)
                .cloned()
                .unwrap_or_else(|| {
                    let is_steam = record.config_id.starts_with("steam-");
                    let is_nvidia = record.config_id.starts_with("nvidia-");
                    (
                        if is_steam {
                            "Steam Screenshots".to_owned()
                        } else if is_nvidia {
                            "NVIDIA Screenshots".to_owned()
                        } else {
                            "Removed folder".to_owned()
                        },
                        is_steam,
                        is_nvidia,
                    )
                });
            let live = live_progress.get(&record.id).copied().unwrap_or_default();
            let mut bytes_uploaded = live.bytes_uploaded;
            let bytes_total = if live.bytes_total > 0 {
                live.bytes_total
            } else {
                record.bytes_total
            };
            if record.state == "uploaded" {
                bytes_uploaded = bytes_total;
            }
            let file_name = record
                .relative_path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&record.relative_path)
                .to_owned();
            let can_retry =
                !record.source_missing && matches!(record.state.as_str(), "failed" | "retry_wait");
            activity.push(UploadActivity {
                job_id: record.id,
                config_id: record.config_id,
                config_name,
                file_name,
                relative_path: record.relative_path,
                is_steam,
                is_nvidia,
                state: record.state,
                bytes_uploaded,
                bytes_total,
                attempts: record.attempts,
                error: record.last_error,
                updated_at: record.updated_at,
                source_missing: record.source_missing,
                can_retry,
            });
        }

        Ok(AppStatus {
            running: snapshot.running,
            oauth_configured,
            credential_fallback: self.credentials.fallback_in_use(),
            auto_update_check,
            steam_lookup_online,
            update_status,
            configs: views,
            steam: steam_view,
            nvidia: nvidia_view,
            activity,
            activity_counts,
            accounts,
        })
    }

    /// Computes and persists media metadata for gallery rows that have not
    /// been read yet. Rows whose local file is missing stay uncached so they
    /// are skipped (and retried cheaply) on the next load.
    fn populate_missing_gallery_metadata(&self) -> Result<()> {
        let candidates = self.uploads.gallery_metadata_candidates()?;
        if candidates.is_empty() {
            return Ok(());
        }
        let mut updates = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let local_path = files::clean_path(Path::new(&candidate.local_path));
            let Ok(metadata) = fs::metadata(&local_path) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let modified = metadata.modified().ok().map(chrono::DateTime::<Utc>::from);
            let image_created_at = metadata
                .created()
                .ok()
                .map(chrono::DateTime::<Utc>::from)
                .or(modified)
                .unwrap_or(candidate.created_at);
            let dimensions = files::image_dimensions(&local_path);
            updates.push(GalleryMetadataUpdate {
                id: candidate.id,
                fingerprint: candidate.fingerprint,
                width: dimensions.map(|(width, _)| width),
                height: dimensions.map(|(_, height)| height),
                image_created_at: image_created_at.timestamp_millis(),
                file_modified_at: modified.map(|time| time.timestamp_millis()),
                file_size: i64::try_from(metadata.len()).unwrap_or(i64::MAX),
            });
        }
        self.uploads.update_gallery_metadata(&updates)
    }

    /// Returns local screenshots for the gallery. Cached media metadata is
    /// reused without touching local files; ordering follows the image file's
    /// persisted capture time (creation time, falling back to modification
    /// time), never the upload/enqueue timestamp.
    #[cfg(test)]
    pub fn gallery(&self) -> Result<Vec<GalleryItem>> {
        Ok(self.gallery_page(0, MAX_GALLERY_PAGE_LIMIT)?.items)
    }

    /// Returns one capture-time-ordered gallery page and the total number of
    /// visible gallery rows. Ordering and pagination happen in SQL across the
    /// full dataset, so old rows or bulk-import row IDs cannot hide newer
    /// captures.
    pub fn gallery_page(&self, offset: usize, limit: usize) -> Result<GalleryPage> {
        let limit = limit.clamp(1, MAX_GALLERY_PAGE_LIMIT);

        self.populate_missing_gallery_metadata()?;
        let (records, total) = self.uploads.gallery_records_page(offset, limit)?;
        if records.is_empty() {
            return Ok(GalleryPage {
                items: Vec::new(),
                total,
                offset,
                limit,
            });
        }

        let mut config_meta: HashMap<String, (String, String, Option<IntegrationKind>)> = {
            let store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store
                .configs()
                .into_iter()
                .map(|config| {
                    (
                        config.id,
                        (config.name, config.remote_root, config.integration),
                    )
                })
                .collect()
        };
        let steam_info = self
            .steam
            .lock()
            .map(|info| info.clone())
            .unwrap_or_default();
        let nvidia_info = self
            .nvidia
            .lock()
            .map(|info| info.clone())
            .unwrap_or_default();
        if let Some(config) = &steam_info.synthetic {
            config_meta.insert(
                config.id.clone(),
                (
                    config.name.clone(),
                    config.remote_root.clone(),
                    config.integration,
                ),
            );
        }
        if let Some(config) = &nvidia_info.synthetic {
            config_meta.insert(
                config.id.clone(),
                (
                    config.name.clone(),
                    config.remote_root.clone(),
                    config.integration,
                ),
            );
        }

        let mut game_name_cache: HashMap<u32, Option<String>> = HashMap::new();
        let mut items = Vec::new();
        for record in records {
            let is_steam = record.config_id.starts_with("steam-");
            let is_nvidia = record.config_id.starts_with("nvidia-");
            let relative = record.relative_path.replace('\\', "/");
            if is_steam
                && (relative.starts_with("thumbnails/") || relative.contains("/thumbnails/"))
            {
                // Steam stores small preview copies alongside full screenshots.
                continue;
            }
            let Some(image_created_at) = record.image_created_at else {
                continue;
            };

            let meta = config_meta.get(&record.config_id).cloned().or_else(|| {
                if is_steam {
                    Some((
                        "Steam Screenshots".to_owned(),
                        steam_info.settings.remote_root.clone(),
                        Some(IntegrationKind::Steam),
                    ))
                } else if is_nvidia {
                    Some((
                        "NVIDIA Screenshots".to_owned(),
                        nvidia_info.settings.remote_root.clone(),
                        Some(IntegrationKind::Nvidia),
                    ))
                } else {
                    None
                }
            });
            let (config_name, remote_root, integration) = meta.unwrap_or_else(|| {
                (
                    "Removed folder".to_owned(),
                    if record.remote_root.is_empty() {
                        "Screenshot Uploader".to_owned()
                    } else {
                        record.remote_root.clone()
                    },
                    None,
                )
            });
            let remote_root = remote_root.trim_end_matches(['/', '\\']).to_owned();
            let root_label = if remote_root.is_empty() {
                "Screenshot Uploader"
            } else {
                remote_root.as_str()
            };

            let (title, destination) = match integration {
                Some(IntegrationKind::Steam) => {
                    if let Some(app_id) = relative
                        .split('/')
                        .next()
                        .and_then(|part| part.parse::<u32>().ok())
                    {
                        let game_name = game_name_cache
                            .entry(app_id)
                            .or_insert_with(|| self.engine.steam_game_name(app_id))
                            .clone();
                        let title = game_name
                            .clone()
                            .unwrap_or_else(|| format!("Steam App {app_id}"));
                        let folder = steam::game_folder_name(game_name.as_deref(), app_id);
                        (title, format!("{root_label} / {folder}"))
                    } else {
                        (config_name.clone(), root_label.to_owned())
                    }
                }
                Some(IntegrationKind::Nvidia) => {
                    let folder = relative.split_once('/').and_then(|(first, rest)| {
                        (!first.is_empty() && !rest.is_empty()).then_some(first)
                    });
                    match folder {
                        Some(folder) => (folder.to_owned(), format!("{root_label} / {folder}")),
                        None => (config_name.clone(), root_label.to_owned()),
                    }
                }
                None => {
                    let parent = relative.rsplit_once('/').map(|(parent, _)| parent);
                    let destination = match parent {
                        Some(parent) if !parent.is_empty() => {
                            format!("{root_label} / {}", parent.replace('\\', "/"))
                        }
                        _ => root_label.to_owned(),
                    };
                    (config_name.clone(), destination)
                }
            };

            let file_name = relative.rsplit('/').next().unwrap_or(&relative).to_owned();
            let remote_file_id = {
                let trimmed = record.remote_file_id.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            };
            items.push(GalleryItem {
                job_id: record.id,
                config_id: record.config_id,
                config_name,
                title,
                file_name,
                relative_path: relative,
                is_steam,
                is_nvidia,
                state: record.state,
                bytes_total: record
                    .file_size
                    .filter(|size| *size > 0)
                    .unwrap_or(record.bytes_total),
                width: record.width,
                height: record.height,
                image_created_at,
                image_modified_at: record.file_modified_at,
                uploaded_at: record.updated_at,
                destination,
                remote_file_id,
                error: record.last_error,
            });
        }

        Ok(GalleryPage {
            items,
            total,
            offset,
            limit,
        })
    }

    pub fn preview_folder(
        local_root: &str,
        include_extensions: Option<Vec<String>>,
        exclude_patterns: Option<Vec<String>>,
    ) -> Result<FolderPreview> {
        let local_root = local_root.trim();
        if local_root.is_empty() {
            bail!("Choose a local folder to watch.");
        }
        let root = Path::new(local_root);
        if !root.is_absolute() {
            bail!("local folder must be an absolute path");
        }
        if !root.is_dir() {
            bail!("local folder is not accessible");
        }
        let defaults = crate::config::default_extensions();
        let extensions =
            crate::config::normalize_extensions(include_extensions.as_deref().unwrap_or(&defaults));
        crate::config::validate_extensions(&extensions)?;
        let excludes =
            crate::config::normalize_patterns(exclude_patterns.as_deref().unwrap_or_default())?;
        let now = Utc::now();
        let preview_config = Config {
            id: "preview".into(),
            name: "Preview".into(),
            local_root: local_root.to_owned(),
            provider: PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: "Screenshot Uploader".into(),
            enabled: false,
            include_extensions: extensions,
            exclude_patterns: excludes,
            account_id: None,
            include_existing: false,
            created_at: now,
            updated_at: now,
            integration: None,
        };
        let filter = files::FileFilter::new(&preview_config);
        let stop = AtomicBool::new(false);
        let mut preview = FolderPreview {
            file_count: 0,
            total_bytes: 0,
        };
        files::walk_files(root, &filter, &stop, |path, _relative| {
            if let Ok(metadata) = fs::metadata(path)
                && metadata.is_file()
            {
                preview.file_count += 1;
                preview.total_bytes = preview.total_bytes.saturating_add(metadata.len());
            }
        })?;
        Ok(preview)
    }

    fn write_baseline(config: &Config, store: &UploadStore) -> Result<usize> {
        let filter = files::FileFilter::new(config);
        let stop = AtomicBool::new(false);
        let mut entries = Vec::new();
        files::walk_files(
            Path::new(&config.local_root),
            &filter,
            &stop,
            |path, relative| {
                if let Ok(metadata) = fs::metadata(&path)
                    && metadata.is_file()
                    && let Some(modified_ms) = files::modified_ms(&metadata)
                {
                    entries.push((relative, metadata.len() as i64, modified_ms));
                }
            },
        )?;
        store.replace_baseline(&config.id, &entries)?;
        Ok(entries.len())
    }

    async fn record_baseline(&self, config: &Config) -> Result<usize> {
        let config = config.clone();
        let store = self.uploads.clone();
        tokio::task::spawn_blocking(move || Self::write_baseline(&config, &store))
            .await
            .context("snapshot existing files task failed")?
    }

    pub async fn add_config(&self, input: ConfigInput) -> Result<Config> {
        self.validate_account_choice(input.account_id.as_deref())?;
        let config = {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.add(input)?
        };
        if !config.include_existing {
            if let Err(err) = self.record_baseline(&config).await {
                let mut store = self
                    .configs
                    .lock()
                    .map_err(|_| anyhow!("configuration lock poisoned"))?;
                let _ = store.delete(&config.id);
                let _ = self.uploads.delete_config(&config.id);
                return Err(err.context("snapshot existing files for new folder"));
            }
        } else {
            self.uploads.clear_baseline(&config.id)?;
        }
        if let Some(account_id) = config.account_id.as_deref() {
            self.uploads
                .bind_config_account(&config.id, account_id, &config.remote_root)?;
        }
        self.reload().await?;
        Ok(config)
    }

    pub async fn update_config(&self, id: &str, input: ConfigInput) -> Result<Config> {
        self.validate_account_choice(input.account_id.as_deref())?;
        let previous = self.target_config(id)?;
        let config = {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.update(id, input)?
        };
        if previous.local_root != config.local_root {
            if config.include_existing {
                self.uploads.clear_baseline(&config.id)?;
            } else {
                self.record_baseline(&config)
                    .await
                    .context("snapshot existing files after changing local folder")?;
            }
        }
        if previous.remote_root != config.remote_root {
            self.uploads.reset_destination(
                &config.id,
                config.account_id.as_deref().unwrap_or(""),
                &config.remote_root,
            )?;
        } else if previous.account_id != config.account_id {
            match config.account_id.as_deref() {
                Some(account_id) => {
                    self.uploads.bind_config_account(
                        &config.id,
                        account_id,
                        &config.remote_root,
                    )?;
                    let _ = self.credentials.delete_async(&config.id).await;
                }
                None => {
                    self.uploads
                        .reset_destination(&config.id, "", &config.remote_root)?;
                    let _ = self.credentials.delete_async(&config.id).await;
                }
            }
        }
        self.reload().await?;
        Ok(config)
    }

    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_enabled(id, enabled)?;
        }
        self.reload().await
    }

    pub async fn delete_config(&self, id: &str) -> Result<()> {
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.delete(id)?;
        }
        let job_ids: HashSet<i64> = self.uploads.job_ids_for_config(id)?.into_iter().collect();
        self.uploads.delete_config(id)?;
        let data_dir = self.paths.data_dir.clone();
        let removed = tokio::task::spawn_blocking(move || {
            gallery::remove_thumbnails_for_jobs(&data_dir, &job_ids)
        })
        .await
        .context("remove cached thumbnails task failed")?;
        if removed > 0 {
            tracing::debug!(config = %id, removed, "removed cached thumbnails for deleted configuration");
        }
        // Only legacy per-folder credentials use the config ID as key. Account
        // credentials remain available for other folders until explicitly revoked.
        if let Err(err) = self.credentials.delete_async(id).await {
            tracing::warn!(config = %id, error = %err, "remove legacy per-folder Google credentials");
        }
        self.reload().await
    }

    pub fn clear_thumbnail_cache(&self) -> Result<ClearThumbnailsOutcome> {
        let (removed_files, freed_bytes) = gallery::clear_thumbnail_cache(&self.paths.data_dir)?;
        Ok(ClearThumbnailsOutcome {
            removed_files,
            freed_bytes,
        })
    }

    pub fn clear_upload_history(&self) -> Result<ClearHistoryOutcome> {
        let removed_ids = self.uploads.clear_completed_history()?;
        let job_ids: HashSet<i64> = removed_ids.iter().copied().collect();
        let removed_thumbnails =
            gallery::remove_thumbnails_for_jobs(&self.paths.data_dir, &job_ids);
        Ok(ClearHistoryOutcome {
            removed_jobs: removed_ids.len() as u64,
            removed_thumbnails,
        })
    }

    pub async fn retry_config(&self, id: &str) -> Result<()> {
        self.uploads.retry_config(id)?;
        self.engine.clear_cooldown(id);
        Ok(())
    }

    pub async fn retry_job(&self, job_id: i64) -> Result<()> {
        let config_id = self
            .uploads
            .retry_job(job_id)?
            .ok_or_else(|| anyhow!("This upload cannot be retried."))?;
        self.engine.clear_cooldown(&config_id);
        Ok(())
    }

    fn single_connected_account(&self) -> Result<Option<String>> {
        let accounts = self.uploads.list_accounts()?;
        if accounts.len() == 1 {
            Ok(Some(accounts[0].permission_id.clone()))
        } else {
            Ok(None)
        }
    }

    fn validate_account_choice(&self, account_id: Option<&str>) -> Result<()> {
        if let Some(account_id) = account_id
            && !self
                .uploads
                .list_accounts()?
                .iter()
                .any(|account| account.permission_id == account_id)
        {
            bail!("Google account was not found");
        }
        Ok(())
    }

    async fn bind_integration_queue(
        &self,
        config_id: &str,
        account_id: Option<&str>,
        remote_root: &str,
    ) -> Result<()> {
        if let Some(account_id) = account_id {
            self.uploads
                .bind_config_account(config_id, account_id, remote_root)?;
            let _ = self.credentials.delete_async(config_id).await;
        }
        Ok(())
    }

    pub async fn set_steam_account(&self, account_id: Option<String>) -> Result<()> {
        let normalized = account_id
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        self.validate_account_choice(normalized.as_deref())?;
        let settings = {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_steam_account(normalized)?;
            store.steam_settings()
        };
        if let Some(user_id) = &settings.user_id {
            self.bind_integration_queue(
                &steam::config_id(user_id),
                settings.account_id.as_deref(),
                &settings.remote_root,
            )
            .await?;
        }
        self.reload().await
    }

    pub async fn set_nvidia_account(&self, account_id: Option<String>) -> Result<()> {
        let normalized = account_id
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        self.validate_account_choice(normalized.as_deref())?;
        let settings = {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_nvidia_account(normalized)?;
            store.nvidia_settings()
        };
        self.bind_integration_queue(
            nvidia::CONFIG_ID,
            settings.account_id.as_deref(),
            &settings.remote_root,
        )
        .await?;
        self.reload().await
    }

    pub async fn set_steam_enabled(&self, enabled: bool) -> Result<()> {
        let mut settings = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .steam_settings();
        settings.enabled = enabled;
        let mut config_id: Option<String> = None;
        if enabled {
            if settings.account_id.is_none() {
                settings.account_id = self.single_connected_account()?;
            }
            let runtime = Self::discover_steam_runtime(settings.clone()).await?;
            if let Some(account) = &runtime.selected
                && settings.user_id.is_none()
            {
                settings.user_id = Some(account.id.clone());
            }
            config_id = settings.user_id.as_deref().map(steam::config_id);
        }
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_steam(settings.clone())?;
        }
        if let Some(config_id) = config_id {
            self.bind_integration_queue(
                &config_id,
                settings.account_id.as_deref(),
                &settings.remote_root,
            )
            .await?;
        }
        self.reload().await
    }

    pub async fn set_nvidia_enabled(&self, enabled: bool) -> Result<()> {
        let mut settings = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .nvidia_settings();
        settings.enabled = enabled;
        if enabled && settings.account_id.is_none() {
            settings.account_id = self.single_connected_account()?;
        }
        let enabled_config = if enabled {
            Self::discover_nvidia_runtime(settings.clone())
                .await?
                .synthetic
                .is_some()
        } else {
            false
        };
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_nvidia(settings.clone())?;
        }
        if enabled_config {
            self.bind_integration_queue(
                nvidia::CONFIG_ID,
                settings.account_id.as_deref(),
                &settings.remote_root,
            )
            .await?;
        }
        self.reload().await
    }

    /// Selects a manual NVIDIA gallery folder, or clears the override when
    /// `gallery_root` is `None` so the gallery is detected from NVIDIA's
    /// tracker again.
    pub async fn set_nvidia_gallery_root(&self, gallery_root: Option<String>) -> Result<()> {
        let mut settings = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .nvidia_settings();
        settings.gallery_root = gallery_root;
        let enabled_config = if settings.enabled {
            Self::discover_nvidia_runtime(settings.clone())
                .await?
                .synthetic
                .is_some()
        } else {
            false
        };
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_nvidia(settings.clone())?;
        }
        if enabled_config {
            self.bind_integration_queue(
                nvidia::CONFIG_ID,
                settings.account_id.as_deref(),
                &settings.remote_root,
            )
            .await?;
        }
        self.reload().await
    }

    pub async fn set_steam_user(&self, user_id: &str) -> Result<()> {
        let accounts = tokio::task::spawn_blocking(move || -> Result<Vec<SteamAccount>> {
            let installation = steam::discover_installation()?;
            Ok(steam::discover_accounts(&installation.root))
        })
        .await
        .context("Steam account discovery task failed")??;
        if !accounts.iter().any(|account| account.id == user_id) {
            bail!("Steam account {user_id} was not found");
        }
        let mut settings = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .steam_settings();
        settings.user_id = Some(user_id.to_owned());
        let enabled_config = if settings.enabled {
            Self::discover_steam_runtime(settings.clone())
                .await?
                .synthetic
                .is_some()
        } else {
            false
        };
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_steam(settings.clone())?;
        }
        if enabled_config {
            self.bind_integration_queue(
                &steam::config_id(user_id),
                settings.account_id.as_deref(),
                &settings.remote_root,
            )
            .await?;
        }
        self.reload().await
    }

    /// Opens the configuration's Google Drive destination folder in the
    /// default web browser. The folder hierarchy is created if it does not
    /// exist yet.
    pub async fn open_drive_folder(&self, id: &str) -> Result<()> {
        let config = self.target_config(id)?;
        let credential_key = credential_key_for_config(&config);
        let token = self
            .credentials
            .load_async(&credential_key)
            .await?
            .ok_or_else(|| {
                anyhow!(
                    "Google Drive is not connected for “{}”. Connect it first.",
                    config.name
                )
            })?;
        let legacy: GoogleOAuth = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .google_oauth();
        let oauth_client = oauth_config::resolve(&legacy.client_id, &legacy.client_secret)
            .map_err(|err| anyhow!("{err}"))?;
        let drive = DriveClient::new(
            self.http.clone(),
            oauth_client,
            token,
            credential_key,
            self.credentials.clone(),
        )
        .with_store(self.uploads.clone());
        let link = drive
            .folder_link(&config.remote_root)
            .await
            .map_err(|err| anyhow!("{err}"))?;
        open::that(&link).with_context(|| format!("open {link} in default browser"))?;
        Ok(())
    }

    fn gallery_local_file(&self, job_id: i64) -> Result<PathBuf> {
        let (local_path, _) = self
            .uploads
            .gallery_target(job_id)?
            .ok_or_else(|| anyhow!("Screenshot was not found."))?;
        let path = files::clean_path(Path::new(&local_path));
        if !path.is_file() {
            bail!("The local screenshot file is no longer available.");
        }
        Ok(path)
    }

    /// Opens the local screenshot in the operating system's default image
    /// viewer.
    pub fn open_gallery_file(&self, job_id: i64) -> Result<()> {
        let path = self.gallery_local_file(job_id)?;
        open::that(&path).with_context(|| format!("open {}", path.display()))?;
        Ok(())
    }

    /// Reveals the local screenshot selected in the operating system's file
    /// manager instead of opening it in an image viewer.
    pub fn reveal_gallery_file(&self, job_id: i64) -> Result<()> {
        let path = self.gallery_local_file(job_id)?;
        let canonical =
            fs::canonicalize(&path).with_context(|| format!("resolve {}", path.display()))?;
        let canonical = files::clean_path(&canonical);
        if !canonical.is_file() {
            bail!("The local screenshot file is no longer available.");
        }
        reveal_in_file_manager(&canonical)
    }

    pub fn open_gallery_in_drive(&self, job_id: i64) -> Result<()> {
        let (_, remote_file_id) = self
            .uploads
            .gallery_target(job_id)?
            .ok_or_else(|| anyhow!("Screenshot was not found."))?;
        let link = gallery_drive_url(&remote_file_id)?;
        open::that(&link).with_context(|| format!("open {link} in default browser"))?;
        Ok(())
    }

    pub fn copy_gallery_link(&self, job_id: i64) -> Result<()> {
        let (_, remote_file_id) = self
            .uploads
            .gallery_target(job_id)?
            .ok_or_else(|| anyhow!("Screenshot was not found."))?;
        let link = gallery_drive_url(&remote_file_id)?;
        let mut clipboard = arboard::Clipboard::new().context("open the system clipboard")?;
        clipboard
            .set_text(link)
            .context("copy the Google Drive link")?;
        Ok(())
    }

    pub fn auto_update_check_enabled(&self) -> bool {
        self.configs
            .lock()
            .map(|store| store.auto_update_check())
            .unwrap_or(true)
    }

    pub async fn set_auto_update_check(&self, enabled: bool) -> Result<()> {
        let changed = {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            let previous = store.auto_update_check();
            store.set_auto_update_check(enabled)?;
            previous != enabled
        };
        if changed {
            self.update_wake.notify_one();
        }
        Ok(())
    }

    pub async fn set_steam_lookup_online(&self, enabled: bool) -> Result<()> {
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_steam_lookup_online(enabled)?;
        }
        self.engine.set_steam_lookup_online(enabled);
        Ok(())
    }

    pub fn start_update_scheduler(self: &Arc<Self>) {
        if self
            .update_scheduler_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let enabled_service = Arc::downgrade(self);
        let check_service = Arc::downgrade(self);
        tokio::spawn(updates::run_update_scheduler(
            Arc::clone(&self.update_wake),
            updates::UPDATE_STARTUP_DELAY,
            updates::UPDATE_TOGGLE_DELAY,
            move || {
                enabled_service
                    .upgrade()
                    .is_some_and(|service| service.auto_update_check_enabled())
            },
            || updates::jittered_update_interval(updates::scheduler_jitter_seed()),
            move || {
                let service = check_service.clone();
                async move {
                    if let Some(service) = service.upgrade()
                        && let Err(err) = service.check_for_updates().await
                    {
                        tracing::debug!(error = %err, "automatic GitHub update check failed");
                    }
                }
            },
        ));
    }

    pub fn cached_update_status(&self) -> Option<UpdateStatus> {
        self.update_cache
            .lock()
            .ok()
            .and_then(|cache| cache.status.clone())
    }

    pub async fn check_for_updates(&self) -> Result<UpdateStatus> {
        let _guard = self.update_check_lock.lock().await;
        let (etag, cached_status) = {
            let cache = self
                .update_cache
                .lock()
                .map_err(|_| anyhow!("update cache lock poisoned"))?;
            (cache.etag.clone(), cache.status.clone())
        };
        let updates::UpdateCheckResponse {
            status: fresh_status,
            etag: response_etag,
            not_modified,
        } = updates::check_for_updates(&self.http, env!("CARGO_PKG_VERSION"), etag.as_deref())
            .await?;
        let status = if not_modified {
            cached_status.ok_or_else(|| {
                anyhow!(
                    "GitHub reported the cached release was unchanged, but no cached update status is available."
                )
            })?
        } else {
            fresh_status.clone().ok_or_else(|| {
                anyhow!("GitHub release response did not include an update status.")
            })?
        };
        {
            let mut cache = self
                .update_cache
                .lock()
                .map_err(|_| anyhow!("update cache lock poisoned"))?;
            if not_modified {
                if let Some(etag) = response_etag {
                    cache.etag = Some(etag);
                }
            } else {
                cache.status = fresh_status;
                cache.etag = response_etag;
            }
        }
        tracing::debug!(
            current = %status.current_version,
            latest = %status.latest_version,
            available = status.update_available,
            url = %status.release_url,
            not_modified,
            "GitHub release update check completed"
        );
        Ok(status)
    }

    pub async fn download_update<P>(&self, progress: P) -> Result<DownloadedUpdate>
    where
        P: FnMut(UpdateDownloadProgress) + Send,
    {
        let _guard = self
            .update_download_lock
            .try_lock()
            .map_err(|_| anyhow!("An update download is already in progress."))?;
        let status = self
            .cached_update_status()
            .ok_or_else(|| anyhow!("Check for updates before downloading an update."))?;
        if !status.update_available {
            bail!("Screenshot Uploader is already up to date.");
        }
        updates::download_update(&self.http, &status, &self.paths.download_dir, progress).await
    }

    pub fn open_update_folder(&self) -> Result<()> {
        updates::open_update_folder(&self.paths.download_dir)
    }

    pub fn open_release_page(&self, url: &str) -> Result<()> {
        updates::open_release_page(url)
    }

    pub fn open_privacy_policy(&self) -> Result<()> {
        updates::open_privacy_policy()
    }

    pub async fn disconnect(&self, id: &str) -> Result<()> {
        let config = self.target_config(id)?;
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            match config.integration {
                Some(IntegrationKind::Steam) => store.set_steam_account(None)?,
                Some(IntegrationKind::Nvidia) => store.set_nvidia_account(None)?,
                None => store.set_account(id, None)?,
            }
        }
        // Only legacy per-folder credentials use the config ID as key; account
        // credentials remain until the user explicitly revokes the account.
        let _ = self.credentials.delete_async(&config.id).await;
        self.reload().await
    }

    pub async fn revoke_account(&self, account_id: &str) -> Result<RevokeOutcome> {
        let accounts = self.uploads.list_accounts()?;
        if !accounts
            .iter()
            .any(|account| account.permission_id == account_id)
        {
            bail!("Google account not found");
        }
        let key = account_credential_key(account_id);
        let token_to_revoke = match self.credentials.load_async(&key).await {
            Ok(Some(token)) => {
                let value = if !token.refresh_token.is_empty() {
                    token.refresh_token
                } else {
                    token.access_token
                };
                (!value.is_empty()).then_some(value)
            }
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(error = %err, "read stored Google token before revoke");
                None
            }
        };
        // Local-first: remove the stored credential, account, bindings, and
        // destinations before contacting Google so offline revokes always
        // complete locally.
        let local_result = self.clear_local_account_state(account_id, &key).await;
        let mut remote_revoked = false;
        let warning = match token_to_revoke {
            Some(token) => {
                match oauth::revoke_token_at(&self.http, &token, &self.revoke_endpoint).await {
                    Ok(()) => {
                        remote_revoked = true;
                        None
                    }
                    Err(err) => Some(revoke_warning(&err.to_string())),
                }
            }
            None => Some(revoke_warning("no stored Google token was available")),
        };
        local_result?;
        Ok(RevokeOutcome {
            remote_revoked,
            warning,
        })
    }

    async fn clear_local_account_state(&self, account_id: &str, key: &str) -> Result<()> {
        let mut errors = Vec::new();
        if let Err(err) = self.credentials.delete_async(key).await {
            errors.push(format!("remove credentials: {err}"));
        }
        if let Err(err) = self.uploads.delete_account(account_id) {
            errors.push(format!("remove account: {err}"));
        }
        let configs_to_clear: Vec<Config> = match self.configs.lock() {
            Ok(mut store) => {
                let configs: Vec<Config> = store
                    .configs()
                    .into_iter()
                    .filter(|config| config.account_id.as_deref() == Some(account_id))
                    .collect();
                for config in &configs {
                    if let Err(err) = store.set_account(&config.id, None) {
                        errors.push(format!("unbind {}: {err}", config.id));
                    }
                }
                if store.steam_settings().account_id.as_deref() == Some(account_id)
                    && let Err(err) = store.set_steam_account(None)
                {
                    errors.push(format!("unbind Steam screenshots: {err}"));
                }
                if store.nvidia_settings().account_id.as_deref() == Some(account_id)
                    && let Err(err) = store.set_nvidia_account(None)
                {
                    errors.push(format!("unbind NVIDIA screenshots: {err}"));
                }
                configs
            }
            Err(_) => {
                errors.push("configuration lock poisoned".into());
                Vec::new()
            }
        };
        for config in configs_to_clear {
            if let Err(err) = self
                .uploads
                .reset_destination(&config.id, "", &config.remote_root)
            {
                errors.push(format!("reset destination {}: {err}", config.id));
            }
        }
        if let Err(err) = self.reload().await {
            errors.push(format!("reload: {err}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!("remove local Google account state: {}", errors.join("; "))
        }
    }

    pub async fn connect(&self, id: &str) -> Result<ConnectOutcome> {
        let config = self.target_config(id)?;
        {
            let mut connecting = self
                .connecting
                .lock()
                .map_err(|_| anyhow!("connection lock poisoned"))?;
            if !connecting.insert(config.id.clone()) {
                bail!("Google Drive connection is already in progress for this folder");
            }
        }
        let _guard = ConnectingGuard {
            connecting: self.connecting.clone(),
            config_id: config.id.clone(),
        };

        let legacy: GoogleOAuth = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .google_oauth();
        let oauth_client = oauth_config::resolve(&legacy.client_id, &legacy.client_secret)
            .map_err(|err| anyhow!("{err}"))?;
        let accounts = self.uploads.list_accounts()?;

        // Migrate legacy per-folder tokens to account-scoped credentials lazily.
        if config.account_id.is_none()
            && let Some(token) = self.credentials.load_async(&config.id).await?
        {
            let drive = DriveClient::new(
                self.http.clone(),
                oauth_client.clone(),
                token.clone(),
                config.id.clone(),
                self.credentials.clone(),
            )
            .with_store(self.uploads.clone());
            match drive.test().await {
                Ok(about) => {
                    if let Some(account_id) = about.permission_id.clone() {
                        tracing::info!(
                            config = %config.id,
                            "migrated legacy per-folder Google credentials"
                        );
                        let used_fallback = self
                            .save_account_connection(&account_id, &token, &about)
                            .await?;
                        self.bind_config_account(&config, &account_id).await?;
                        self.uploads.retry_config(&config.id)?;
                        self.reload().await?;
                        self.engine.mark_connected(&config.id);
                        return Ok(ConnectOutcome { used_fallback });
                    }
                }
                Err(DriveError::AuthRequired(_)) => {}
                Err(err) => return Err(anyhow!("verify Google Drive access: {err}")),
            }
        }

        let candidate_account = config
            .account_id
            .clone()
            .or(self.account_for_config(&config))
            .or(if accounts.len() == 1 {
                Some(accounts[0].permission_id.clone())
            } else {
                None
            });
        let mut login_hint = candidate_account
            .as_ref()
            .and_then(|account_id| {
                accounts
                    .iter()
                    .find(|account| account.permission_id == *account_id)
            })
            .map(|account| account.email.clone())
            .filter(|email| !email.is_empty());
        if let Some(account_id) = candidate_account.as_deref()
            && let Some(token) = self
                .credentials
                .load_async(&account_credential_key(account_id))
                .await?
            && let Some(outcome) = self
                .connect_with_existing_token(&config, account_id, &token, &oauth_client)
                .await?
        {
            return Ok(outcome);
        }

        let token = oauth::authorize_with_options(
            &self.http,
            &oauth_client,
            AuthorizeOptions {
                login_hint: login_hint.take(),
                force_consent: false,
            },
        )
        .await
        .map_err(|err| anyhow!("{err}"))?;
        let pending_key = format!("pending:{}", config.id);
        let drive = DriveClient::new(
            self.http.clone(),
            oauth_client.clone(),
            token.clone(),
            pending_key.clone(),
            self.credentials.clone(),
        )
        .with_store(self.uploads.clone());
        let about = drive
            .test()
            .await
            .map_err(|err| anyhow!("verify Google Drive access: {err}"))?;
        let _ = self.credentials.delete_async(&pending_key).await;
        let account_id = about
            .permission_id
            .clone()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("Google did not return an account identifier"))?;
        tracing::info!("verified Google Drive access");
        let used_fallback = self
            .save_account_connection(&account_id, &token, &about)
            .await?;
        self.bind_config_account(&config, &account_id).await?;
        self.uploads.retry_config(&config.id)?;
        self.reload().await?;
        self.engine.mark_connected(&config.id);
        Ok(ConnectOutcome { used_fallback })
    }
}

fn revoke_warning(reason: &str) -> String {
    format!(
        "Removed this Google account locally, but online access could not be revoked ({reason}). Revoke Screenshot Uploader's access manually at https://myaccount.google.com/permissions."
    )
}

#[cfg(target_os = "windows")]
fn reveal_in_file_manager(path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;

    let mut command = std::process::Command::new("explorer.exe");
    // Windows paths cannot contain double quotes, so quoting the canonical
    // path is unambiguous and avoids shell parsing entirely.
    command.raw_arg(format!("/select,\"{}\"", path.display()));
    command
        .spawn()
        .with_context(|| format!("reveal {} in File Explorer", path.display()))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn reveal_in_file_manager(path: &Path) -> Result<()> {
    std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn()
        .with_context(|| format!("reveal {} in Finder", path.display()))?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn reveal_in_file_manager(path: &Path) -> Result<()> {
    if let Ok(uri) = url::Url::from_file_path(path) {
        let item = format!("array:string:{uri}");
        let status = std::process::Command::new("dbus-send")
            .args([
                "--session",
                "--dest=org.freedesktop.FileManager1",
                "--type=method_call",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
                &item,
                "string:",
            ])
            .status();
        if status.is_ok_and(|status| status.success()) {
            return Ok(());
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("The local screenshot has no parent folder."))?;
    open::that(parent).with_context(|| format!("open {} in file manager", parent.display()))?;
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
fn reveal_in_file_manager(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("The local screenshot has no parent folder."))?;
    open::that(parent).with_context(|| format!("open {} in file manager", parent.display()))?;
    Ok(())
}

fn gallery_drive_url(remote_file_id: &str) -> Result<String> {
    let remote_file_id = remote_file_id.trim();
    if remote_file_id.is_empty() {
        bail!("This screenshot has not been uploaded to Google Drive yet.");
    }
    let mut url =
        url::Url::parse("https://drive.google.com/open").context("build Google Drive file link")?;
    url.query_pairs_mut().append_pair("id", remote_file_id);
    Ok(url.to_string())
}

struct ConnectingGuard {
    connecting: Arc<Mutex<HashSet<String>>>,
    config_id: String,
}

impl Drop for ConnectingGuard {
    fn drop(&mut self) {
        if let Ok(mut connecting) = self.connecting.lock() {
            connecting.remove(&self.config_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigInput;
    use crate::credentials::{MockKeychain, OAuthToken};
    use tempfile::tempdir;
    use uuid::Uuid;

    fn test_service(root: &std::path::Path) -> Arc<Service> {
        let paths = AppPaths::from_roots(root.join("config"), root.join("data")).unwrap();
        Service::new(paths).unwrap()
    }

    fn test_service_with_keychain(
        root: &std::path::Path,
        keychain: Arc<MockKeychain>,
        revoke_endpoint: String,
    ) -> Arc<Service> {
        let paths = AppPaths::from_roots(root.join("config"), root.join("data")).unwrap();
        let credentials = Arc::new(
            CredentialStore::with_test_keychain(
                &paths.token_dir,
                Some(&paths.legacy_token_dir),
                keychain,
            )
            .unwrap(),
        );
        Service::new_with_credentials(paths, credentials, revoke_endpoint).unwrap()
    }

    #[tokio::test]
    async fn privacy_settings_default_persist_and_gate_steam_resolver() {
        let dir = tempdir().unwrap();
        let service = test_service(dir.path());
        let status = service.status().unwrap();
        assert!(status.auto_update_check);
        assert!(!status.steam_lookup_online);
        assert!(status.update_status.is_none());
        assert!(!service.engine.steam_online_lookup_enabled());

        service.set_auto_update_check(false).await.unwrap();
        service.set_steam_lookup_online(true).await.unwrap();
        let status = service.status().unwrap();
        assert!(!status.auto_update_check);
        assert!(status.steam_lookup_online);
        assert!(service.engine.steam_online_lookup_enabled());
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&service.paths.config_file).unwrap()).unwrap();
        assert_eq!(persisted["autoUpdateCheck"], false);
        assert_eq!(persisted["steamLookupOnline"], true);

        service.set_steam_lookup_online(false).await.unwrap();
        assert!(!service.engine.steam_online_lookup_enabled());
        service.reload().await.unwrap();
        let status = service.status().unwrap();
        assert!(!status.auto_update_check);
        assert!(!status.steam_lookup_online);
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn steam_lookup_setting_initializes_engine_resolver_on_startup() {
        let dir = tempdir().unwrap();
        let service = test_service(dir.path());
        service.set_steam_lookup_online(true).await.unwrap();
        service.engine.shutdown().await;
        drop(service);

        let reopened = test_service(dir.path());
        let status = reopened.status().unwrap();
        assert!(status.steam_lookup_online);
        assert!(reopened.engine.steam_online_lookup_enabled());
        reopened.engine.shutdown().await;
    }

    #[tokio::test]
    async fn nvidia_manual_gallery_builds_synthetic_config() {
        let dir = tempdir().unwrap();
        let gallery = dir.path().join("Nvidia Recordings");
        std::fs::create_dir_all(gallery.join("The Witcher 3")).unwrap();
        let service = test_service(dir.path());

        service
            .set_nvidia_gallery_root(Some(gallery.to_string_lossy().into_owned()))
            .await
            .unwrap();
        let status = service.status().unwrap();
        assert!(status.nvidia.available);
        assert_eq!(status.nvidia.gallery_source.as_deref(), Some("manual"));
        assert_eq!(
            std::fs::canonicalize(status.nvidia.gallery_root.as_deref().unwrap()).unwrap(),
            std::fs::canonicalize(&gallery).unwrap()
        );
        assert_eq!(status.nvidia.remote_root, "NVIDIA Screenshots");
        assert_eq!(status.nvidia.config_id, None);

        let settings = NvidiaSettings {
            enabled: true,
            gallery_root: Some(gallery.to_string_lossy().into_owned()),
            account_id: None,
            remote_root: "NVIDIA Screenshots".into(),
        };
        let runtime = Service::build_nvidia_runtime(&settings);
        let config = runtime.synthetic.expect("synthetic NVIDIA config");
        assert_eq!(config.id, nvidia::CONFIG_ID);
        assert_eq!(config.integration, Some(IntegrationKind::Nvidia));
        assert_eq!(
            config.include_extensions,
            vec![".png".to_string(), ".jpg".to_string(), ".jpeg".to_string()]
        );
        assert_eq!(config.remote_root, "NVIDIA Screenshots");
        assert_eq!(
            std::fs::canonicalize(&config.local_root).unwrap(),
            std::fs::canonicalize(&gallery).unwrap()
        );
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn accounts_are_shared_and_disconnect_only_unbinds_folder() {
        let dir = tempdir().unwrap();
        let first_root = dir.path().join("first");
        let second_root = dir.path().join("second");
        std::fs::create_dir_all(&first_root).unwrap();
        std::fs::create_dir_all(&second_root).unwrap();
        let service = test_service(dir.path());
        let account_id = format!("test-account-{}", Uuid::new_v4().simple());
        let account_key = account_credential_key(&account_id);
        let token = OAuthToken {
            access_token: "access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: Utc::now() + chrono::Duration::hours(1),
        };
        service.credentials.save(&account_key, &token).unwrap();
        service
            .uploads
            .upsert_account(&AccountRecord {
                permission_id: account_id.clone(),
                email: "ada@example.com".into(),
                display_name: "Ada".into(),
                auth_status: "connected".into(),
                storage_limit: Some(100),
                storage_usage: Some(25),
            })
            .unwrap();
        let (first, second) = {
            let mut store = service.configs.lock().unwrap();
            let first = store
                .add(ConfigInput {
                    name: "First".into(),
                    local_root: first_root.to_string_lossy().into_owned(),
                    remote_root: "First".into(),
                    enabled: Some(false),
                    include_extensions: None,
                    exclude_patterns: None,
                    account_id: Some(account_id.clone()),
                    include_existing: None,
                })
                .unwrap();
            let second = store
                .add(ConfigInput {
                    name: "Second".into(),
                    local_root: second_root.to_string_lossy().into_owned(),
                    remote_root: "Second".into(),
                    enabled: Some(false),
                    include_extensions: None,
                    exclude_patterns: None,
                    account_id: Some(account_id.clone()),
                    include_existing: None,
                })
                .unwrap();
            (first, second)
        };
        service.reload().await.unwrap();
        let status = service.status().unwrap();
        assert_eq!(status.accounts.len(), 1);
        assert_eq!(status.accounts[0].email, "ada@example.com");
        assert_eq!(
            status
                .configs
                .iter()
                .find(|view| view.config.id == first.id)
                .and_then(|view| view.account.as_ref())
                .map(|account| account.email.as_str()),
            Some("ada@example.com")
        );

        service.disconnect(&second.id).await.unwrap();
        assert!(
            service
                .configs
                .lock()
                .unwrap()
                .get(&second.id)
                .unwrap()
                .account_id
                .is_none()
        );
        assert_eq!(
            service.credentials.load_async(&account_key).await.unwrap(),
            Some(token.clone())
        );
        assert_eq!(
            service
                .configs
                .lock()
                .unwrap()
                .get(&first.id)
                .unwrap()
                .account_id
                .as_deref(),
            Some(account_id.as_str())
        );

        // Revoke uses an empty token so the test never touches the network.
        let empty = OAuthToken {
            access_token: String::new(),
            token_type: "Bearer".into(),
            refresh_token: String::new(),
            expires_at: Utc::now(),
        };
        service.credentials.save(&account_key, &empty).unwrap();
        let outcome = service.revoke_account(&account_id).await.unwrap();
        assert!(!outcome.remote_revoked);
        assert!(
            outcome
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("myaccount.google.com/permissions"))
        );
        assert!(service.uploads.list_accounts().unwrap().is_empty());
        assert!(
            service
                .credentials
                .load_async(&account_key)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            service
                .configs
                .lock()
                .unwrap()
                .get(&first.id)
                .unwrap()
                .account_id
                .is_none()
        );
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn changing_remote_root_requeues_uploaded_rows_without_remote_id() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service(dir.path());
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Folder".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Old".into(),
                enabled: Some(false),
                include_extensions: Some(vec![".png".into()]),
                exclude_patterns: None,
                account_id: None,
                include_existing: None,
            })
            .unwrap();
        service
            .uploads
            .enqueue(&config.id, "/tmp/a.png", "a.png", "fp", "md5", "", "Old")
            .unwrap();
        let job = service
            .uploads
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        service.uploads.mark_success(&job, "drive-id-1").unwrap();
        assert_eq!(service.uploads.stats(&config.id).unwrap().uploaded, 1);

        service
            .update_config(
                &config.id,
                ConfigInput {
                    name: "Folder".into(),
                    local_root: folder.to_string_lossy().into_owned(),
                    remote_root: "New".into(),
                    enabled: Some(false),
                    include_extensions: Some(vec![".png".into()]),
                    exclude_patterns: None,
                    account_id: None,
                    include_existing: None,
                },
            )
            .await
            .unwrap();
        let stats = service.uploads.stats(&config.id).unwrap();
        assert_eq!(stats.uploaded, 0);
        assert_eq!(stats.queued, 1);
        let next = service
            .uploads
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        assert!(next.remote_file_id.is_empty());
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn adding_folder_can_preview_and_baseline_existing_images() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        let nested = folder.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(folder.join("a.png"), b"12345").unwrap();
        std::fs::write(nested.join("b.jpg"), b"1234").unwrap();
        std::fs::write(folder.join("notes.txt"), b"ignored").unwrap();

        let preview = Service::preview_folder(&folder.to_string_lossy(), None, None).unwrap();
        assert_eq!(
            preview,
            FolderPreview {
                file_count: 2,
                total_bytes: 9
            }
        );

        let service = test_service(dir.path());
        let config = service
            .add_config(ConfigInput {
                name: "Folder".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Screenshots".into(),
                enabled: Some(false),
                include_extensions: None,
                exclude_patterns: None,
                account_id: None,
                include_existing: Some(false),
            })
            .await
            .unwrap();
        assert!(!config.include_existing);
        let baseline = service.uploads.load_baseline(&config.id).unwrap();
        assert_eq!(baseline.len(), 2);
        assert!(baseline.contains_key("a.png"));
        assert!(baseline.contains_key("nested/b.jpg"));
        assert!(!baseline.contains_key("notes.txt"));
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn editing_config_clears_account_binding_and_remote_identity() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service(dir.path());
        let account_id = format!("test-account-{}", Uuid::new_v4().simple());
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Folder".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Screenshots".into(),
                enabled: Some(false),
                include_extensions: Some(vec![".png".into()]),
                exclude_patterns: None,
                account_id: Some(account_id.clone()),
                include_existing: None,
            })
            .unwrap();
        service
            .uploads
            .enqueue(
                &config.id,
                "/tmp/a.png",
                "a.png",
                "fp",
                "md5",
                &account_id,
                "Screenshots",
            )
            .unwrap();
        let job = service
            .uploads
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        assert!(service.uploads.mark_success(&job, "drive-old").unwrap());
        assert_eq!(service.uploads.stats(&config.id).unwrap().uploaded, 1);

        let updated = service
            .update_config(
                &config.id,
                ConfigInput {
                    name: "Folder".into(),
                    local_root: folder.to_string_lossy().into_owned(),
                    remote_root: "Screenshots".into(),
                    enabled: Some(false),
                    include_extensions: Some(vec![".png".into()]),
                    exclude_patterns: None,
                    account_id: None,
                    include_existing: None,
                },
            )
            .await
            .unwrap();
        assert!(updated.account_id.is_none());
        let stats = service.uploads.stats(&config.id).unwrap();
        assert_eq!(stats.uploaded, 0);
        assert_eq!(stats.queued, 1);
        let next = service
            .uploads
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        assert!(next.remote_file_id.is_empty());
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn binding_legacy_config_migrates_credential_and_preserves_remote_identity() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service(dir.path());
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Legacy".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Screenshots".into(),
                enabled: Some(false),
                include_extensions: Some(vec![".png".into()]),
                exclude_patterns: None,
                account_id: None,
                include_existing: None,
            })
            .unwrap();
        let token = OAuthToken {
            access_token: "old-access".into(),
            token_type: "Bearer".into(),
            refresh_token: "old-refresh".into(),
            expires_at: Utc::now() + chrono::Duration::hours(1),
        };
        service.credentials.save(&config.id, &token).unwrap();
        service
            .uploads
            .enqueue(
                &config.id,
                "/tmp/a.png",
                "a.png",
                "fp",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let job = service
            .uploads
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        service.uploads.mark_success(&job, "drive-id").unwrap();
        service
            .uploads
            .bind_config_account(&config.id, "acct-legacy", "Screenshots")
            .unwrap();

        service
            .bind_config_account(&config, "acct-legacy")
            .await
            .unwrap();
        assert!(
            service
                .credentials
                .load_async(&config.id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            service
                .configs
                .lock()
                .unwrap()
                .get(&config.id)
                .unwrap()
                .account_id
                .as_deref(),
            Some("acct-legacy")
        );
        assert_eq!(service.uploads.stats(&config.id).unwrap().uploaded, 1);
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn opening_drive_folder_requires_a_connection() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service(dir.path());
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Unconnected".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Screenshots/Test".into(),
                enabled: Some(false),
                include_extensions: None,
                exclude_patterns: None,
                account_id: None,
                include_existing: None,
            })
            .unwrap();
        let err = service.open_drive_folder(&config.id).await.unwrap_err();
        assert!(err.to_string().contains("not connected"));
        service.engine.shutdown().await;
    }

    #[test]
    fn gallery_drive_url_requires_an_uploaded_file_id() {
        assert!(gallery_drive_url(" ").is_err());
        assert_eq!(
            gallery_drive_url("file_123").unwrap(),
            "https://drive.google.com/open?id=file_123"
        );
    }

    #[tokio::test]
    async fn gallery_sorts_by_image_creation_time_and_skips_steam_thumbnails() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service(dir.path());
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Shots".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "GalleryTest".into(),
                enabled: Some(false),
                include_extensions: Some(vec![".png".into(), ".jpg".into()]),
                exclude_patterns: None,
                account_id: None,
                include_existing: None,
            })
            .unwrap();

        let first = folder.join("first.png");
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&640u32.to_be_bytes());
        png[20..24].copy_from_slice(&360u32.to_be_bytes());
        std::fs::write(&first, png).unwrap();
        std::thread::sleep(Duration::from_millis(40));

        let second = folder.join("second.jpg");
        let mut jpeg = vec![0u8; 22];
        jpeg[..2].copy_from_slice(&[0xFF, 0xD8]);
        jpeg[2] = 0xFF;
        jpeg[3] = 0xC0;
        jpeg[4..6].copy_from_slice(&17u16.to_be_bytes());
        jpeg[6] = 8;
        jpeg[7..9].copy_from_slice(&1080u16.to_be_bytes());
        jpeg[9..11].copy_from_slice(&1920u16.to_be_bytes());
        std::fs::write(&second, jpeg).unwrap();

        let steam_dir = dir.path().join("steam");
        std::fs::create_dir_all(steam_dir.join("screenshots/thumbnails")).unwrap();
        let steam_full = steam_dir.join("screenshots/full.jpg");
        let steam_thumb = steam_dir.join("screenshots/thumbnails/full.jpg");
        std::fs::write(&steam_full, b"\xff\xd8\xff\xd9").unwrap();
        std::fs::write(&steam_thumb, b"\xff\xd8\xff\xd9").unwrap();

        service
            .uploads
            .enqueue(
                &config.id,
                first.to_string_lossy().as_ref(),
                "first.png",
                "fp-1",
                "md5-1",
                "",
                "GalleryTest",
            )
            .unwrap();
        service
            .uploads
            .enqueue(
                &config.id,
                second.to_string_lossy().as_ref(),
                "second.jpg",
                "fp-2",
                "md5-2",
                "",
                "GalleryTest",
            )
            .unwrap();
        service
            .uploads
            .enqueue(
                &config.id,
                dir.path().join("missing.png").to_string_lossy().as_ref(),
                "missing.png",
                "fp-3",
                "md5-3",
                "",
                "GalleryTest",
            )
            .unwrap();
        service
            .uploads
            .enqueue(
                "steam-1",
                steam_full.to_string_lossy().as_ref(),
                "3513350/screenshots/full.jpg",
                "fp-4",
                "md5-4",
                "",
                "Steam Screenshots",
            )
            .unwrap();
        service
            .uploads
            .enqueue(
                "steam-1",
                steam_thumb.to_string_lossy().as_ref(),
                "3513350/screenshots/thumbnails/full.jpg",
                "fp-5",
                "md5-5",
                "",
                "Steam Screenshots",
            )
            .unwrap();

        let first_job = service
            .uploads
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        service
            .uploads
            .mark_success(&first_job, "remote-1")
            .unwrap();

        // Make upload time run opposite to capture order so the test catches
        // sorting by updated_at instead of filesystem creation time.
        let conn = rusqlite::Connection::open(&service.paths.database).unwrap();
        conn.execute(
            "UPDATE uploads SET updated_at = ?1 WHERE relative_path = 'first.png'",
            [Utc::now().timestamp() + 600],
        )
        .unwrap();
        drop(conn);

        let items = service.gallery().unwrap();
        let shot_items: Vec<_> = items
            .iter()
            .filter(|item| item.config_id == config.id)
            .collect();
        assert_eq!(shot_items.len(), 2);
        assert_eq!(shot_items[0].file_name, "second.jpg");
        assert_eq!(shot_items[1].file_name, "first.png");
        assert_eq!(
            (shot_items[0].width, shot_items[0].height),
            (Some(1920), Some(1080))
        );
        assert_eq!(
            (shot_items[1].width, shot_items[1].height),
            (Some(640), Some(360))
        );
        assert_eq!(shot_items[1].destination, "GalleryTest");
        assert_eq!(shot_items[1].remote_file_id.as_deref(), Some("remote-1"));
        assert!(
            items
                .iter()
                .all(|item| !item.relative_path.contains("/thumbnails/"))
        );
        assert!(items.iter().all(|item| item.file_name != "missing.png"));
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn gallery_hides_missing_sources_and_restores_them() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service(dir.path());
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Shots".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Screenshots".into(),
                enabled: Some(false),
                include_extensions: Some(vec![".png".into()]),
                exclude_patterns: None,
                account_id: None,
                include_existing: None,
            })
            .unwrap();
        let path = folder.join("shot.png");
        std::fs::write(&path, png_with_dimensions(640, 360)).unwrap();
        service
            .uploads
            .enqueue(
                &config.id,
                path.to_string_lossy().as_ref(),
                "shot.png",
                "fp-1",
                "md5-1",
                "",
                "Screenshots",
            )
            .unwrap();
        let job = service
            .uploads
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        service.uploads.mark_success(&job, "remote-1").unwrap();

        let items = service.gallery().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].remote_file_id.as_deref(), Some("remote-1"));

        // Deleted source: hidden from the Gallery, but the row and its Drive
        // identity are retained.
        std::fs::remove_file(&path).unwrap();
        service
            .uploads
            .mark_sources_missing(&config.id, &["shot.png".into()])
            .unwrap();
        assert!(service.gallery().unwrap().is_empty());
        assert_eq!(
            service.uploads.gallery_target(job.id).unwrap().unwrap().1,
            "remote-1"
        );
        assert_eq!(
            service.uploads.job_ids_for_config(&config.id).unwrap(),
            vec![job.id]
        );

        // Identical content returns: missing clears, Gallery restores the item
        // and the existing Drive link is preserved.
        std::fs::write(&path, png_with_dimensions(640, 360)).unwrap();
        service
            .uploads
            .enqueue(
                &config.id,
                path.to_string_lossy().as_ref(),
                "shot.png",
                "fp-1",
                "md5-1",
                "",
                "Screenshots",
            )
            .unwrap();
        let items = service.gallery().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, "uploaded");
        assert_eq!(items[0].remote_file_id.as_deref(), Some("remote-1"));

        // Different content reusing the path drops the old Drive identity and
        // is queued/displayed as a new upload.
        std::fs::remove_file(&path).unwrap();
        service
            .uploads
            .mark_sources_missing(&config.id, &["shot.png".into()])
            .unwrap();
        std::fs::write(&path, png_with_dimensions(100, 50)).unwrap();
        service
            .uploads
            .enqueue(
                &config.id,
                path.to_string_lossy().as_ref(),
                "shot.png",
                "fp-2",
                "md5-2",
                "",
                "Screenshots",
            )
            .unwrap();
        let items = service.gallery().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, "queued");
        assert_eq!(items[0].remote_file_id, None);
        assert_eq!((items[0].width, items[0].height), (Some(100), Some(50)));
        service.engine.shutdown().await;
    }

    fn png_with_dimensions(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&width.to_be_bytes());
        png[20..24].copy_from_slice(&height.to_be_bytes());
        png
    }

    #[tokio::test]
    async fn gallery_caches_media_metadata_and_resets_on_fingerprint_change() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service(dir.path());
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Shots".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Screenshots".into(),
                enabled: Some(false),
                include_extensions: Some(vec![".png".into()]),
                exclude_patterns: None,
                account_id: None,
                include_existing: None,
            })
            .unwrap();
        let path = folder.join("shot.png");
        std::fs::write(&path, png_with_dimensions(640, 360)).unwrap();
        service
            .uploads
            .enqueue(
                &config.id,
                path.to_string_lossy().as_ref(),
                "shot.png",
                "fp-1",
                "md5-1",
                "",
                "Screenshots",
            )
            .unwrap();

        let items = service.gallery().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].width, items[0].height), (Some(640), Some(360)));
        assert_eq!(items[0].bytes_total, 24);

        let conn = rusqlite::Connection::open(&service.paths.database).unwrap();
        type CachedRow = (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
        );
        let cached: CachedRow = conn
            .query_row(
                "SELECT width, height, image_created_at, file_modified_at, file_size \
                 FROM uploads WHERE relative_path = 'shot.png'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(cached.0, Some(640));
        assert_eq!(cached.1, Some(360));
        assert!(cached.2.is_some());
        assert!(cached.3.is_some());
        assert_eq!(cached.4, Some(24));
        drop(conn);

        // Without a fingerprint change the cached metadata is reused and the
        // local file is not read again.
        let mut rewritten = png_with_dimensions(100, 50);
        rewritten.resize(124, 0);
        std::fs::write(&path, rewritten).unwrap();
        let cached_items = service.gallery().unwrap();
        assert_eq!(
            (cached_items[0].width, cached_items[0].height),
            (Some(640), Some(360))
        );
        assert_eq!(cached_items[0].bytes_total, 24);

        service
            .uploads
            .enqueue(
                &config.id,
                path.to_string_lossy().as_ref(),
                "shot.png",
                "fp-2",
                "md5-2",
                "",
                "Screenshots",
            )
            .unwrap();
        let refreshed = service.gallery().unwrap();
        assert_eq!(
            (refreshed[0].width, refreshed[0].height),
            (Some(100), Some(50))
        );
        assert_eq!(refreshed[0].bytes_total, 124);
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn gallery_orders_by_capture_time_even_when_row_ids_are_reversed() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service(dir.path());
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Shots".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Screenshots".into(),
                enabled: Some(false),
                include_extensions: Some(vec![".png".into()]),
                exclude_patterns: None,
                account_id: None,
                include_existing: None,
            })
            .unwrap();
        let older = folder.join("older.png");
        std::fs::write(&older, png_with_dimensions(320, 200)).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        let newer = folder.join("newer.png");
        std::fs::write(&newer, png_with_dimensions(800, 600)).unwrap();

        // Enqueue the newer capture first so the older capture has the higher ID.
        for (path, name, fp) in [
            (&newer, "newer.png", "fp-new"),
            (&older, "older.png", "fp-old"),
        ] {
            service
                .uploads
                .enqueue(
                    &config.id,
                    path.to_string_lossy().as_ref(),
                    name,
                    fp,
                    "md5",
                    "",
                    "Screenshots",
                )
                .unwrap();
        }
        let items: Vec<_> = service
            .gallery()
            .unwrap()
            .into_iter()
            .filter(|item| item.config_id == config.id)
            .collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].file_name, "newer.png");
        assert_eq!(items[1].file_name, "older.png");
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn gallery_page_orders_by_capture_time_and_reports_total() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service(dir.path());
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Shots".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Screenshots".into(),
                enabled: Some(false),
                include_extensions: Some(vec![".png".into()]),
                exclude_patterns: None,
                account_id: None,
                include_existing: None,
            })
            .unwrap();
        for (index, name) in ["oldest.png", "middle.png", "newest.png"]
            .iter()
            .enumerate()
        {
            let path = folder.join(name);
            std::fs::write(&path, png_with_dimensions(320, 200)).unwrap();
            std::thread::sleep(Duration::from_millis(40));
            service
                .uploads
                .enqueue(
                    &config.id,
                    path.to_string_lossy().as_ref(),
                    name,
                    &format!("fp-{index}"),
                    "md5",
                    "",
                    "Screenshots",
                )
                .unwrap();
        }

        let page = service.gallery_page(0, 2).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].file_name, "newest.png");
        assert_eq!(page.items[1].file_name, "middle.png");

        let page = service.gallery_page(2, 2).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].file_name, "oldest.png");
        assert!(service.gallery_page(10, 2).unwrap().items.is_empty());

        service
            .uploads
            .enqueue(
                "steam-1",
                dir.path()
                    .join("steam-thumb.jpg")
                    .to_string_lossy()
                    .as_ref(),
                "3513350/screenshots/thumbnails/thumb.jpg",
                "fp-steam",
                "md5",
                "",
                "Steam Screenshots",
            )
            .unwrap();
        let page = service.gallery_page(0, 10).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.items.len(), 3);
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn reveal_gallery_file_rejects_missing_rows_and_files() {
        let dir = tempdir().unwrap();
        let service = test_service(dir.path());

        let err = service.reveal_gallery_file(999).unwrap_err();
        assert!(err.to_string().contains("not found"));

        let missing = dir.path().join("deleted.png");
        service
            .uploads
            .enqueue(
                "cfg",
                missing.to_string_lossy().as_ref(),
                "deleted.png",
                "fp",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let job_id = service.uploads.gallery_records(1).unwrap()[0].id;
        let err = service.reveal_gallery_file(job_id).unwrap_err();
        assert!(err.to_string().contains("no longer available"));

        let directory = dir.path().join("folder-not-file");
        std::fs::create_dir_all(&directory).unwrap();
        service
            .uploads
            .enqueue(
                "cfg",
                directory.to_string_lossy().as_ref(),
                "folder-not-file",
                "fp-2",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let job_id = service
            .uploads
            .gallery_records(10)
            .unwrap()
            .into_iter()
            .find(|record| record.relative_path == "folder-not-file")
            .unwrap()
            .id;
        let err = service.reveal_gallery_file(job_id).unwrap_err();
        assert!(err.to_string().contains("no longer available"));
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn status_reports_credential_fallback_and_clears_after_delete() {
        let dir = tempdir().unwrap();
        let service = test_service_with_keychain(
            dir.path(),
            Arc::new(MockKeychain::unavailable()),
            oauth::REVOKE_ENDPOINT.to_owned(),
        );
        let account_id = format!("test-account-{}", Uuid::new_v4().simple());
        let key = account_credential_key(&account_id);
        let token = OAuthToken {
            access_token: "access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: Utc::now() + chrono::Duration::hours(1),
        };
        assert!(service.credentials.save(&key, &token).unwrap());
        service
            .uploads
            .upsert_account(&AccountRecord {
                permission_id: account_id.clone(),
                email: "ada@example.com".into(),
                display_name: "Ada".into(),
                auth_status: "connected".into(),
                storage_limit: Some(100),
                storage_usage: Some(25),
            })
            .unwrap();
        service.reload().await.unwrap();
        assert!(service.status().unwrap().credential_fallback);
        assert!(service.credentials.fallback_in_use());

        service.credentials.delete(&key).unwrap();
        service.reload().await.unwrap();
        assert!(!service.status().unwrap().credential_fallback);
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn revoke_account_removes_local_state_when_remote_revocation_fails() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let dir = tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let service = test_service_with_keychain(
            dir.path(),
            Arc::new(MockKeychain::unavailable()),
            format!("http://{address}/revoke"),
        );
        let account_id = format!("test-account-{}", Uuid::new_v4().simple());
        let key = account_credential_key(&account_id);
        let token = OAuthToken {
            access_token: "offline-access".into(),
            token_type: "Bearer".into(),
            refresh_token: "offline-refresh".into(),
            expires_at: Utc::now() + chrono::Duration::hours(1),
        };
        assert!(service.credentials.save(&key, &token).unwrap());
        service
            .uploads
            .upsert_account(&AccountRecord {
                permission_id: account_id.clone(),
                email: "ada@example.com".into(),
                display_name: "Ada".into(),
                auth_status: "connected".into(),
                storage_limit: Some(100),
                storage_usage: Some(25),
            })
            .unwrap();
        let config = service
            .configs
            .lock()
            .unwrap()
            .add(ConfigInput {
                name: "Folder".into(),
                local_root: folder.to_string_lossy().into_owned(),
                remote_root: "Screenshots".into(),
                enabled: Some(false),
                include_extensions: Some(vec![".png".into()]),
                exclude_patterns: None,
                account_id: Some(account_id.clone()),
                include_existing: None,
            })
            .unwrap();
        service
            .uploads
            .enqueue(
                &config.id,
                "/tmp/a.png",
                "a.png",
                "fp",
                "md5",
                &account_id,
                "Screenshots",
            )
            .unwrap();
        let job = service
            .uploads
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        service.uploads.mark_success(&job, "drive-id").unwrap();
        service.reload().await.unwrap();
        assert!(service.status().unwrap().credential_fallback);

        let outcome = service.revoke_account(&account_id).await.unwrap();
        assert!(!outcome.remote_revoked);
        let warning = outcome.warning.unwrap();
        assert!(
            warning.contains("Removed this Google account locally"),
            "{warning}"
        );
        assert!(
            warning.contains("myaccount.google.com/permissions"),
            "{warning}"
        );
        server.await.unwrap();

        assert!(service.uploads.list_accounts().unwrap().is_empty());
        assert!(
            service
                .credentials
                .load_async(&key)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!service.credentials.fallback_in_use());
        assert!(!service.status().unwrap().credential_fallback);
        let updated = service.configs.lock().unwrap().get(&config.id).unwrap();
        assert!(updated.account_id.is_none());
        let stats = service.uploads.stats(&config.id).unwrap();
        assert_eq!(stats.uploaded, 0);
        assert_eq!(stats.queued, 1);
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn status_activity_counts_and_per_file_retry_match_backend_semantics() {
        let dir = tempdir().unwrap();
        let service = test_service(dir.path());
        let enqueue = |name: &str| {
            service
                .uploads
                .enqueue(
                    "cfg",
                    &format!("/tmp/{name}"),
                    name,
                    &format!("fp-{name}"),
                    "md5",
                    "account",
                    "Screenshots",
                )
                .unwrap();
        };

        enqueue("failed.png");
        let failed = service
            .uploads
            .claim_next(&["cfg".into()], Utc::now())
            .unwrap()
            .unwrap();
        service.uploads.mark_failed(&failed, "boom").unwrap();

        enqueue("retry.png");
        let retry = service
            .uploads
            .claim_next(&["cfg".into()], Utc::now())
            .unwrap()
            .unwrap();
        service
            .uploads
            .mark_retry(&retry, "offline", Utc::now() + chrono::Duration::hours(1))
            .unwrap();

        enqueue("canceled.png");
        let canceled = service
            .uploads
            .claim_next(&["cfg".into()], Utc::now())
            .unwrap()
            .unwrap();
        service.uploads.mark_canceled(&canceled, "missing").unwrap();

        let status = service.status().unwrap();
        assert_eq!(status.activity.len(), 3);
        assert_eq!(status.activity_counts.total, 3);
        assert_eq!(status.activity_counts.failed, 1);
        assert_eq!(status.activity_counts.retry_wait, 1);
        assert_eq!(status.activity_counts.canceled, 1);
        let by_name = |name: &str| {
            status
                .activity
                .iter()
                .find(|item| item.file_name == name)
                .unwrap()
        };
        assert!(by_name("failed.png").can_retry);
        assert!(by_name("retry.png").can_retry);
        assert!(!by_name("canceled.png").can_retry);

        assert!(service.retry_job(canceled.id).await.is_err());
        assert_eq!(
            service
                .uploads
                .recent_activity(10)
                .unwrap()
                .into_iter()
                .find(|record| record.id == canceled.id)
                .unwrap()
                .state,
            "canceled"
        );
        service.retry_job(failed.id).await.unwrap();
        let status = service.status().unwrap();
        assert_eq!(status.activity_counts.queued, 1);
        assert_eq!(status.activity_counts.failed, 0);
        let claimed = service
            .uploads
            .claim_next(&["cfg".into()], Utc::now())
            .unwrap()
            .unwrap();
        assert_eq!(claimed.id, failed.id);

        service.engine.shutdown().await;
    }

    #[test]
    fn clearing_upload_history_and_thumbnails_preserves_active_jobs() {
        let dir = tempdir().unwrap();
        let service = test_service(dir.path());
        service
            .uploads
            .enqueue(
                "cfg",
                "/tmp/done.png",
                "done.png",
                "fp-done",
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
        let done = service
            .uploads
            .claim_next(&["cfg".into()], Utc::now())
            .unwrap()
            .unwrap();
        service.uploads.mark_success(&done, "remote-id").unwrap();
        service
            .uploads
            .enqueue(
                "cfg",
                "/tmp/active.png",
                "active.png",
                "fp-active",
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
        let active = service
            .uploads
            .gallery_records(10)
            .unwrap()
            .into_iter()
            .find(|record| record.state == "queued")
            .unwrap();

        let cache_dir = crate::gallery::thumbnail_cache_dir(&service.paths.data_dir);
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(cache_dir.join(format!("{}-1-1.jpg", done.id)), b"done").unwrap();
        std::fs::write(cache_dir.join(format!("{}-1-1.jpg", active.id)), b"active").unwrap();

        let cleared = service.clear_upload_history().unwrap();
        assert_eq!(cleared.removed_jobs, 1);
        assert_eq!(cleared.removed_thumbnails, 1);
        assert!(!cache_dir.join(format!("{}-1-1.jpg", done.id)).exists());
        assert!(cache_dir.join(format!("{}-1-1.jpg", active.id)).exists());
        let remaining = service.uploads.gallery_records(10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].state, "queued");

        let thumbnails = service.clear_thumbnail_cache().unwrap();
        assert_eq!(thumbnails.removed_files, 1);
        assert_eq!(thumbnails.freed_bytes, 6);
        assert!(!cache_dir.join(format!("{}-1-1.jpg", active.id)).exists());
    }

    #[tokio::test]
    async fn deleting_config_removes_its_thumbnails() {
        let dir = tempdir().unwrap();
        let source_root = dir.path().join("source");
        std::fs::create_dir_all(&source_root).unwrap();
        let service = test_service(dir.path());
        let config = {
            let mut store = service.configs.lock().unwrap();
            store
                .add(ConfigInput {
                    name: "Folder".into(),
                    local_root: source_root.to_string_lossy().into_owned(),
                    remote_root: "Folder".into(),
                    enabled: Some(false),
                    include_extensions: None,
                    exclude_patterns: None,
                    account_id: None,
                    include_existing: Some(true),
                })
                .unwrap()
        };
        service
            .uploads
            .enqueue(
                &config.id,
                "/tmp/shot.png",
                "shot.png",
                "fp",
                "md5",
                "",
                "Folder",
            )
            .unwrap();
        let job_id = service.uploads.gallery_records(10).unwrap()[0].id;
        let cache_dir = crate::gallery::thumbnail_cache_dir(&service.paths.data_dir);
        std::fs::create_dir_all(&cache_dir).unwrap();
        let thumbnail = cache_dir.join(format!("{job_id}-1-1.jpg"));
        std::fs::write(&thumbnail, b"thumb").unwrap();

        service.delete_config(&config.id).await.unwrap();

        assert!(!thumbnail.exists());
        assert!(service.uploads.gallery_records(10).unwrap().is_empty());
        assert!(service.configs.lock().unwrap().get(&config.id).is_none());
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn revoke_account_reports_remote_revocation_success() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let dir = tempdir().unwrap();
        let service = test_service_with_keychain(
            dir.path(),
            Arc::new(MockKeychain::unavailable()),
            format!("http://{address}/revoke"),
        );
        let account_id = format!("test-account-{}", Uuid::new_v4().simple());
        let key = account_credential_key(&account_id);
        let token = OAuthToken {
            access_token: "online-access".into(),
            token_type: "Bearer".into(),
            refresh_token: "online-refresh".into(),
            expires_at: Utc::now() + chrono::Duration::hours(1),
        };
        service.credentials.save(&key, &token).unwrap();
        service
            .uploads
            .upsert_account(&AccountRecord {
                permission_id: account_id.clone(),
                email: "ada@example.com".into(),
                display_name: "Ada".into(),
                auth_status: "connected".into(),
                storage_limit: None,
                storage_usage: None,
            })
            .unwrap();
        let outcome = service.revoke_account(&account_id).await.unwrap();
        assert!(outcome.remote_revoked);
        assert!(outcome.warning.is_none());
        server.await.unwrap();
        assert!(service.uploads.list_accounts().unwrap().is_empty());
        assert!(
            service
                .credentials
                .load_async(&key)
                .await
                .unwrap()
                .is_none()
        );
        service.engine.shutdown().await;
    }

    #[tokio::test]
    async fn status_reports_grouped_stats_consistent_with_per_config_queries() {
        let dir = tempdir().unwrap();
        let first_root = dir.path().join("first");
        let second_root = dir.path().join("second");
        std::fs::create_dir_all(&first_root).unwrap();
        std::fs::create_dir_all(&second_root).unwrap();
        let service = test_service(dir.path());
        let (first, second) = {
            let mut store = service.configs.lock().unwrap();
            let first = store
                .add(ConfigInput {
                    name: "First".into(),
                    local_root: first_root.to_string_lossy().into_owned(),
                    remote_root: "First".into(),
                    enabled: Some(false),
                    include_extensions: Some(vec![".png".into()]),
                    exclude_patterns: None,
                    account_id: None,
                    include_existing: None,
                })
                .unwrap();
            let second = store
                .add(ConfigInput {
                    name: "Second".into(),
                    local_root: second_root.to_string_lossy().into_owned(),
                    remote_root: "Second".into(),
                    enabled: Some(false),
                    include_extensions: Some(vec![".png".into()]),
                    exclude_patterns: None,
                    account_id: None,
                    include_existing: None,
                })
                .unwrap();
            (first, second)
        };

        let enqueue_and_claim = |config_id: &str, name: &str| {
            service
                .uploads
                .enqueue(
                    config_id,
                    &format!("/tmp/{name}"),
                    name,
                    &format!("fp-{name}"),
                    "md5",
                    "",
                    "Screenshots",
                )
                .unwrap();
            service
                .uploads
                .claim_next(&[config_id.to_owned()], Utc::now())
                .unwrap()
                .unwrap()
        };
        let failed = enqueue_and_claim(&first.id, "first-failed.png");
        service.uploads.mark_failed(&failed, "boom").unwrap();
        let uploaded = enqueue_and_claim(&first.id, "first-uploaded.png");
        service.uploads.mark_success(&uploaded, "remote-1").unwrap();
        service
            .uploads
            .enqueue(
                &first.id,
                "/tmp/first-queued.png",
                "first-queued.png",
                "fp-first-queued",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let canceled = enqueue_and_claim(&second.id, "second-canceled.png");
        service.uploads.mark_canceled(&canceled, "missing").unwrap();

        let status = service.status().unwrap();
        assert_eq!(status.configs.len(), 2);
        for view in &status.configs {
            let expected = service.uploads.stats(&view.config.id).unwrap();
            assert_eq!(view.queue.queued, expected.queued);
            assert_eq!(view.queue.uploading, expected.uploading);
            assert_eq!(view.queue.uploaded, expected.uploaded);
            assert_eq!(view.queue.retry_wait, expected.retry_wait);
            assert_eq!(view.queue.failed, expected.failed);
            assert_eq!(view.queue.canceled, expected.canceled);
            assert_eq!(view.queue.last_error, expected.last_error);
            assert_eq!(view.queue.last_success, expected.last_success);
        }
        let first_view = status
            .configs
            .iter()
            .find(|view| view.config.id == first.id)
            .unwrap();
        assert_eq!(first_view.queue.failed, 1);
        assert_eq!(first_view.queue.uploaded, 1);
        assert_eq!(first_view.queue.queued, 1);
        assert_eq!(first_view.queue.last_error.as_deref(), Some("boom"));
        let second_view = status
            .configs
            .iter()
            .find(|view| view.config.id == second.id)
            .unwrap();
        assert_eq!(second_view.queue.canceled, 1);
        assert_eq!(
            status.activity_counts.total,
            service.uploads.activity_counts().unwrap().total
        );
        assert_eq!(status.activity.len(), 4);
        let states: Vec<&str> = status
            .activity
            .iter()
            .map(|item| item.state.as_str())
            .collect();
        assert_eq!(states, vec!["failed", "queued", "canceled", "uploaded"]);

        // A mutation after a status poll is reflected immediately; reads are
        // not served from a stale cache.
        service.retry_job(failed.id).await.unwrap();
        let updated = service.status().unwrap();
        let updated_counts = updated.activity_counts;
        assert_eq!(updated_counts.failed, 0);
        assert_eq!(updated_counts.queued, 2);
        service.engine.shutdown().await;
    }
}
