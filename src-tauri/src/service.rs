use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use reqwest::Client;
use serde::Serialize;

use crate::config::{
    Config, ConfigInput, ConfigStore, GoogleOAuth, IntegrationKind, NvidiaSettings,
    PROVIDER_GOOGLE_DRIVE, SteamSettings,
};
use crate::credentials::CredentialStore;
use crate::drive::DriveClient;
use crate::engine::Engine;
use crate::nvidia::{self, GalleryInfo};
use crate::oauth;
use crate::oauth_config;
use crate::paths::AppPaths;
use crate::steam::{self, AccountSelection, SteamAccount, SteamInstallation};
use crate::store::{QueueStats, UploadStore};
use crate::updates::{self, UpdateStatus};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigView {
    pub config: Config,
    pub connected: bool,
    pub auth_ready: bool,
    pub watcher_active: bool,
    pub runtime_error: Option<String>,
    pub queue: QueueStats,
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
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    pub running: bool,
    pub oauth_configured: bool,
    pub configs: Vec<ConfigView>,
    pub steam: SteamView,
    pub nvidia: NvidiaView,
    pub activity: Vec<UploadActivity>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectOutcome {
    pub used_fallback: bool,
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
}

impl Service {
    pub fn new(paths: AppPaths) -> Result<Arc<Self>> {
        let config_store = ConfigStore::open(&paths.config_file)?;
        let uploads = Arc::new(UploadStore::open(&paths.database)?);
        let credentials = Arc::new(CredentialStore::new(&paths.token_dir)?);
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
        }))
    }

    pub async fn reload(&self) -> Result<()> {
        let (configs, legacy, steam_settings, nvidia_settings) = {
            let store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            (
                store.configs(),
                store.google_oauth(),
                store.steam_settings(),
                store.nvidia_settings(),
            )
        };
        let steam_info = Self::build_steam_runtime(&steam_settings);
        let nvidia_info = Self::build_nvidia_runtime(&nvidia_settings);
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
            if self.credentials.load(&config.id).ok().flatten().is_some() {
                connected.insert(config.id.clone());
            }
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
            created_at: now,
            updated_at: now,
            integration: Some(IntegrationKind::Nvidia),
        })
    }

    /// Copies a working Google token from another configuration or integration
    /// so enabling Steam/NVIDIA does not require another login.
    fn seed_integration_credential(&self, target_config_id: &str) -> Result<()> {
        if self.credentials.load(target_config_id)?.is_some() {
            return Ok(());
        }
        let mut source_ids: Vec<String> = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .configs()
            .into_iter()
            .map(|config| config.id)
            .collect();
        if let Ok(info) = self.steam.lock()
            && let Some(config) = &info.synthetic
        {
            source_ids.push(config.id.clone());
        }
        if let Ok(info) = self.nvidia.lock()
            && let Some(config) = &info.synthetic
        {
            source_ids.push(config.id.clone());
        }
        for config_id in source_ids {
            if config_id == target_config_id {
                continue;
            }
            if let Some(token) = self.credentials.load(&config_id)? {
                self.credentials.save(target_config_id, &token)?;
                return Ok(());
            }
        }
        Ok(())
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
        let (configs, legacy) = {
            let store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            (store.configs(), store.google_oauth())
        };
        let snapshot = self.engine.snapshot();
        let oauth_configured =
            oauth_config::is_configured(&legacy.client_id, &legacy.client_secret);
        let connected_cache = self
            .connected
            .lock()
            .map(|cache| cache.clone())
            .unwrap_or_default();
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
            let queue = self.uploads.stats(&config.id)?;
            views.push(ConfigView {
                config: config.clone(),
                connected,
                auth_ready,
                watcher_active,
                runtime_error,
                queue,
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
            Some(id) => self.uploads.stats(id)?,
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
            Some(id) => self.uploads.stats(id)?,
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
            });
        }

        Ok(AppStatus {
            running: snapshot.running,
            oauth_configured,
            configs: views,
            steam: steam_view,
            nvidia: nvidia_view,
            activity,
        })
    }

    pub async fn add_config(&self, input: ConfigInput) -> Result<Config> {
        let config = {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.add(input)?
        };
        self.reload().await?;
        Ok(config)
    }

    pub async fn update_config(&self, id: &str, input: ConfigInput) -> Result<Config> {
        let config = {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.update(id, input)?
        };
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
        self.uploads.delete_config(id)?;
        if let Err(err) = self.credentials.delete(id) {
            tracing::warn!(config = %id, error = %err, "remove stored Google credentials");
        }
        self.reload().await
    }

    pub async fn retry_config(&self, id: &str) -> Result<()> {
        self.uploads.retry_config(id)?;
        self.engine.clear_cooldown(id);
        Ok(())
    }

    pub async fn set_steam_enabled(&self, enabled: bool) -> Result<()> {
        let mut settings = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .steam_settings();
        settings.enabled = enabled;
        let mut seed_id: Option<String> = None;
        if enabled {
            let runtime = Self::build_steam_runtime(&settings);
            if let Some(account) = &runtime.selected {
                if settings.user_id.is_none() {
                    settings.user_id = Some(account.id.clone());
                }
                seed_id = runtime.synthetic.as_ref().map(|config| config.id.clone());
            }
        }
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_steam(settings)?;
        }
        if let Some(config_id) = seed_id {
            self.seed_integration_credential(&config_id)?;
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
        let seed_id = if enabled {
            Self::build_nvidia_runtime(&settings)
                .synthetic
                .map(|config| config.id)
        } else {
            None
        };
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_nvidia(settings)?;
        }
        if let Some(config_id) = seed_id {
            self.seed_integration_credential(&config_id)?;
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
        let seed_id = if settings.enabled {
            Self::build_nvidia_runtime(&settings)
                .synthetic
                .map(|config| config.id)
        } else {
            None
        };
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_nvidia(settings)?;
        }
        if let Some(config_id) = seed_id {
            self.seed_integration_credential(&config_id)?;
        }
        self.reload().await
    }

    pub async fn set_steam_user(&self, user_id: &str) -> Result<()> {
        let installation = steam::discover_installation()?;
        let accounts = steam::discover_accounts(&installation.root);
        if !accounts.iter().any(|account| account.id == user_id) {
            bail!("Steam account {user_id} was not found");
        }
        let mut settings = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .steam_settings();
        settings.user_id = Some(user_id.to_owned());
        let seed_id = if settings.enabled {
            Self::build_steam_runtime(&settings)
                .synthetic
                .map(|config| config.id)
        } else {
            None
        };
        {
            let mut store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            store.set_steam(settings)?;
        }
        if let Some(config_id) = seed_id {
            self.seed_integration_credential(&config_id)?;
        }
        self.reload().await
    }

    /// Opens the configuration's Google Drive destination folder in the
    /// default web browser. The folder hierarchy is created if it does not
    /// exist yet.
    pub async fn open_drive_folder(&self, id: &str) -> Result<()> {
        let config = self.target_config(id)?;
        let token = self.credentials.load(&config.id)?.ok_or_else(|| {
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
            config.id.clone(),
            self.credentials.clone(),
        );
        let link = drive
            .folder_link(&config.remote_root)
            .await
            .map_err(|err| anyhow!("{err}"))?;
        open::that(&link).with_context(|| format!("open {link} in default browser"))?;
        Ok(())
    }

    pub async fn check_for_updates(&self) -> Result<UpdateStatus> {
        let status = updates::check_for_updates(&self.http, env!("CARGO_PKG_VERSION")).await?;
        tracing::debug!(
            current = %status.current_version,
            latest = %status.latest_version,
            available = status.update_available,
            url = %status.release_url,
            "GitHub release update check completed"
        );
        Ok(status)
    }

    pub fn open_release_page(&self, url: &str) -> Result<()> {
        updates::open_release_page(url)
    }

    pub async fn disconnect(&self, id: &str) -> Result<()> {
        self.target_config(id)?;
        self.credentials.delete(id)?;
        self.reload().await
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
        let token = oauth::authorize(&self.http, &oauth_client)
            .await
            .map_err(|err| anyhow!("{err}"))?;
        let drive = DriveClient::new(
            self.http.clone(),
            oauth_client,
            token.clone(),
            config.id.clone(),
            self.credentials.clone(),
        );
        let about = drive
            .test()
            .await
            .map_err(|err| anyhow!("verify Google Drive access: {err}"))?;
        tracing::info!(
            name = about.display_name.as_deref().unwrap_or("unknown"),
            email = about.email_address.as_deref().unwrap_or("unknown"),
            permission_id = about.permission_id.as_deref().unwrap_or("unknown"),
            storage_limit = ?about.storage_limit,
            storage_usage = ?about.storage_usage,
            "verified Google Drive access"
        );
        let used_fallback = self.credentials.save(&config.id, &token)?;
        self.uploads.retry_config(&config.id)?;
        self.reload().await?;
        Ok(ConnectOutcome { used_fallback })
    }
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
    use crate::credentials::OAuthToken;
    use tempfile::tempdir;
    use uuid::Uuid;

    fn test_service(root: &std::path::Path) -> Arc<Service> {
        let paths = AppPaths::from_roots(root.join("config"), root.join("data")).unwrap();
        Service::new(paths).unwrap()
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
    async fn integration_credentials_are_reused_and_disconnected_independently() {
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
                    include_extensions: None,
                    exclude_patterns: None,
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
                })
                .unwrap();
            (first, second)
        };
        let token = OAuthToken {
            access_token: "access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: Utc::now() + chrono::Duration::hours(1),
        };
        let _ = service.credentials.save(&first.id, &token).unwrap();
        let _ = service.credentials.save(&second.id, &token).unwrap();

        let integration_id = format!("test-integration-{}", Uuid::new_v4().simple());
        service
            .seed_integration_credential(&integration_id)
            .unwrap();
        assert_eq!(
            service.credentials.load(&integration_id).unwrap().unwrap(),
            token
        );

        service.disconnect(&second.id).await.unwrap();
        assert!(service.credentials.load(&second.id).unwrap().is_none());
        assert_eq!(service.credentials.load(&first.id).unwrap().unwrap(), token);

        let _ = service.credentials.delete(&first.id);
        let _ = service.credentials.delete(&integration_id);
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
            })
            .unwrap();
        let err = service.open_drive_folder(&config.id).await.unwrap_err();
        assert!(err.to_string().contains("not connected"));
        service.engine.shutdown().await;
    }
}
