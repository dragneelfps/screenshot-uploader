use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Client;
use serde::Serialize;

use crate::config::{Config, ConfigInput, ConfigStore};
use crate::credentials::CredentialStore;
use crate::drive::DriveClient;
use crate::engine::Engine;
use crate::oauth;
use crate::oauth_config;
use crate::paths::AppPaths;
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
pub struct AppStatus {
    pub running: bool,
    pub oauth_configured: bool,
    pub configs: Vec<ConfigView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectOutcome {
    pub used_fallback: bool,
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
        let engine = Engine::new(uploads.clone(), credentials.clone(), http.clone());
        Ok(Arc::new(Self {
            paths,
            configs: Mutex::new(config_store),
            uploads,
            credentials,
            http,
            engine,
            connecting: Arc::new(Mutex::new(HashSet::new())),
            connected: Mutex::new(HashSet::new()),
        }))
    }

    pub async fn reload(&self) -> Result<()> {
        let (configs, legacy) = {
            let store = self
                .configs
                .lock()
                .map_err(|_| anyhow!("configuration lock poisoned"))?;
            (store.configs(), store.google_oauth())
        };
        // Cache token presence so status polling never touches the OS keychain
        // repeatedly.
        let mut connected = HashSet::new();
        for config in &configs {
            if self.credentials.load(&config.id).ok().flatten().is_some() {
                connected.insert(config.id.clone());
            }
        }
        if let Ok(mut cache) = self.connected.lock() {
            *cache = connected;
        }
        self.engine.reload(&configs, &legacy).await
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
        let mut views = Vec::with_capacity(configs.len());
        for config in configs {
            let auth_ready = snapshot.auth_ready.contains(&config.id);
            let connected = auth_ready
                || self
                    .connected
                    .lock()
                    .map(|cache| cache.contains(&config.id))
                    .unwrap_or(false);
            let watcher_active = snapshot.watchers.contains(&config.id);
            let runtime_error = snapshot.errors.get(&config.id).cloned();
            let queue = self.uploads.stats(&config.id)?;
            views.push(ConfigView {
                config,
                connected,
                auth_ready,
                watcher_active,
                runtime_error,
                queue,
            });
        }
        Ok(AppStatus {
            running: snapshot.running,
            oauth_configured,
            configs: views,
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

    pub async fn disconnect(&self, id: &str) -> Result<()> {
        if self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .get(id)
            .is_none()
        {
            bail!("configuration not found");
        }
        self.credentials.delete(id)?;
        self.reload().await
    }

    pub async fn connect(&self, id: &str) -> Result<ConnectOutcome> {
        let config = self
            .configs
            .lock()
            .map_err(|_| anyhow!("configuration lock poisoned"))?
            .get(id)
            .ok_or_else(|| anyhow!("configuration not found"))?;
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

        let legacy = self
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
