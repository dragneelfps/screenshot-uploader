use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use reqwest::Client;
use serde::Serialize;

use crate::config::{
    Config, ConfigInput, ConfigStore, GoogleOAuth, PROVIDER_GOOGLE_DRIVE, SteamSettings,
};
use crate::credentials::CredentialStore;
use crate::drive::DriveClient;
use crate::engine::Engine;
use crate::oauth;
use crate::oauth_config;
use crate::paths::AppPaths;
use crate::steam::{self, AccountSelection, SteamAccount, SteamInstallation};
use crate::store::{QueueStats, UploadStore};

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
pub struct AppStatus {
    pub running: bool,
    pub oauth_configured: bool,
    pub configs: Vec<ConfigView>,
    pub steam: SteamView,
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
}

impl Service {
    pub fn new(paths: AppPaths) -> Result<Arc<Self>> {
        let config_store = ConfigStore::open(&paths.config_file)?;
        let uploads = Arc::new(UploadStore::open(&paths.database)?);
        let credentials = Arc::new(CredentialStore::new(&paths.token_dir)?);
        let http = Client::builder()
            .user_agent(format!("ScreenshotUploader/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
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
        }))
    }

    pub async fn reload(&self) -> Result<()> {
        let (configs, legacy, steam_settings) = {
            let store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            (
                store.configs(),
                store.google_oauth(),
                store.steam_settings(),
            )
        };
        let steam_info = Self::build_steam_runtime(&steam_settings);
        let mut engine_configs = configs.clone();
        if let Some(steam_config) = &steam_info.synthetic {
            engine_configs.push(steam_config.clone());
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
            steam: true,
        })
    }

    /// Copies a working Google token from an existing folder configuration to
    /// the Steam integration so enabling Steam does not require another login.
    fn seed_steam_credential(&self, steam_config_id: &str) -> Result<()> {
        if self.credentials.load(steam_config_id)?.is_some() {
            return Ok(());
        }
        let config_ids: Vec<String> = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .configs()
            .into_iter()
            .map(|config| config.id)
            .collect();
        for config_id in config_ids {
            if let Some(token) = self.credentials.load(&config_id)? {
                self.credentials.save(steam_config_id, &token)?;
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
        let mut config_lookup: HashMap<String, (String, bool)> = configs
            .iter()
            .map(|config| (config.id.clone(), (config.name.clone(), config.steam)))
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
            config_lookup.insert(config.id.clone(), (config.name.clone(), config.steam));
        }
        let live_progress = self.engine.upload_progress();
        let records = self.uploads.recent_activity(100)?;
        let mut activity = Vec::with_capacity(records.len());
        for record in records {
            let (config_name, is_steam) = config_lookup
                .get(&record.config_id)
                .cloned()
                .unwrap_or_else(|| {
                    let is_steam = record.config_id.starts_with("steam-");
                    (
                        if is_steam {
                            "Steam Screenshots".to_owned()
                        } else {
                            "Removed folder".to_owned()
                        },
                        is_steam,
                    )
                });
            let live = live_progress.get(&record.id).copied().unwrap_or_default();
            let mut bytes_uploaded = live.bytes_uploaded;
            let bytes_total = live.bytes_total;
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
        self.reload().await
    }

    pub async fn retry_config(&self, id: &str) -> Result<()> {
        self.uploads.retry_config(id)?;
        self.reload().await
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
            self.seed_steam_credential(&config_id)?;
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
            self.seed_steam_credential(&config_id)?;
        }
        self.reload().await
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
        drive
            .test()
            .await
            .map_err(|err| anyhow!("verify Google Drive access: {err}"))?;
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
