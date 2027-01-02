use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use chrono::{Duration as ChronoDuration, Utc};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher as NotifyWatcher};
use reqwest::Client;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, GoogleOAuth, IntegrationKind};
use crate::credentials::CredentialStore;
use crate::drive::{DriveClient, DriveError, UploadProgress as DriveUploadProgress, UploadRequest};
use crate::files::{self, FileFilter};
use crate::nvidia;
use crate::oauth_config;
use crate::steam::{self, GameNameResolver};
use crate::store::{Job, ScanUpdate, UploadStore};

const WORKER_COUNT: usize = 3;
const DEBOUNCE: Duration = Duration::from_millis(800);
const STABILITY_WAIT: Duration = Duration::from_millis(600);
const SCAN_INTERVAL: Duration = Duration::from_secs(300);
const WATCH_RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default)]
pub struct RuntimeSnapshot {
    pub running: bool,
    pub auth_ready: HashSet<String>,
    pub watchers: HashSet<String>,
    pub errors: HashMap<String, String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct UploadProgressSnapshot {
    pub bytes_uploaded: u64,
    pub bytes_total: u64,
}

pub struct Shared {
    pub info: Mutex<RuntimeSnapshot>,
    pub wake: Notify,
    progress: Mutex<HashMap<i64, UploadProgressSnapshot>>,
    cooldowns: Mutex<HashMap<String, Instant>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            info: Mutex::new(RuntimeSnapshot::default()),
            wake: Notify::new(),
            progress: Mutex::new(HashMap::new()),
            cooldowns: Mutex::new(HashMap::new()),
        }
    }

    fn set_upload_progress(&self, job_id: i64, bytes_uploaded: u64, bytes_total: u64) {
        if let Ok(mut progress) = self.progress.lock() {
            progress.insert(
                job_id,
                UploadProgressSnapshot {
                    bytes_uploaded,
                    bytes_total,
                },
            );
        }
    }

    fn remove_upload_progress(&self, job_id: i64) {
        if let Ok(mut progress) = self.progress.lock() {
            progress.remove(&job_id);
        }
    }

    fn upload_progress_snapshot(&self) -> HashMap<i64, UploadProgressSnapshot> {
        self.progress
            .lock()
            .map(|progress| progress.clone())
            .unwrap_or_default()
    }

    fn set_auth_required(&self, config_id: &str, message: String) {
        if let Ok(mut info) = self.info.lock() {
            info.auth_ready.remove(config_id);
            info.errors.insert(config_id.to_owned(), message);
        }
    }

    fn set_cooldown(&self, config_id: &str, delay: Duration) {
        if let Ok(mut cooldowns) = self.cooldowns.lock() {
            cooldowns.insert(config_id.to_owned(), Instant::now() + delay);
        }
    }

    fn clear_cooldown(&self, config_id: &str) {
        if let Ok(mut cooldowns) = self.cooldowns.lock() {
            cooldowns.remove(config_id);
        }
    }

    fn claimable_config_ids(&self) -> Vec<String> {
        let Ok(info) = self.info.lock() else {
            return Vec::new();
        };
        let cooldowns = self.cooldowns.lock().unwrap_or_else(|err| err.into_inner());
        let now = Instant::now();
        let mut ids: Vec<String> = info
            .auth_ready
            .iter()
            .filter(|config_id| cooldowns.get(*config_id).is_none_or(|until| *until <= now))
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    fn set_error(&self, config_id: &str, message: impl Into<String>) {
        if let Ok(mut info) = self.info.lock() {
            info.errors.insert(config_id.to_owned(), message.into());
        }
    }

    fn clear_error_with_prefix(&self, config_id: &str, prefix: &str) {
        if let Ok(mut info) = self.info.lock()
            && info
                .errors
                .get(config_id)
                .is_some_and(|message| message.starts_with(prefix))
        {
            info.errors.remove(config_id);
        }
    }

    fn set_watcher_active(&self, config_id: &str, active: bool) {
        if let Ok(mut info) = self.info.lock() {
            if active {
                info.watchers.insert(config_id.to_owned());
            } else {
                info.watchers.remove(config_id);
            }
        }
    }
}

struct DynamicState {
    providers: HashMap<String, Arc<DriveClient>>,
    configs: HashMap<String, Config>,
}

struct WatcherHandle {
    config: Config,
    #[allow(dead_code)]
    generation: u64,
    cancel: CancellationToken,
    handles: Vec<JoinHandle<()>>,
}

struct WorkerHandle {
    #[allow(dead_code)]
    generation: u64,
    cancel: CancellationToken,
    handles: Vec<JoinHandle<()>>,
}

pub struct Engine {
    store: Arc<UploadStore>,
    credentials: Arc<CredentialStore>,
    http: Client,
    steam_games: Arc<GameNameResolver>,
    shared: Arc<Shared>,
    state: Arc<RwLock<DynamicState>>,
    watchers: AsyncMutex<HashMap<String, WatcherHandle>>,
    workers: AsyncMutex<Option<WorkerHandle>>,
    generation: AtomicU64,
}

impl Engine {
    pub fn new(
        store: Arc<UploadStore>,
        credentials: Arc<CredentialStore>,
        http: Client,
        steam_cache_path: PathBuf,
    ) -> Self {
        let steam_games = Arc::new(GameNameResolver::new(http.clone(), steam_cache_path));
        Self {
            store,
            credentials,
            http,
            steam_games,
            shared: Arc::new(Shared::new()),
            state: Arc::new(RwLock::new(DynamicState {
                providers: HashMap::new(),
                configs: HashMap::new(),
            })),
            watchers: AsyncMutex::new(HashMap::new()),
            workers: AsyncMutex::new(None),
            generation: AtomicU64::new(0),
        }
    }

    pub fn snapshot(&self) -> RuntimeSnapshot {
        self.shared
            .info
            .lock()
            .map(|info| info.clone())
            .unwrap_or_default()
    }

    pub fn upload_progress(&self) -> HashMap<i64, UploadProgressSnapshot> {
        self.shared.upload_progress_snapshot()
    }

    pub fn steam_game_name(&self, app_id: u32) -> Option<String> {
        self.steam_games.cached_name(app_id)
    }

    /// Updates providers and watchers surgically: unchanged configurations keep
    /// their watcher tasks and in-flight worker uploads are never aborted by a
    /// configuration edit.
    pub async fn reload(&self, configs: &[Config], legacy_oauth: &GoogleOAuth) -> Result<()> {
        let resolved = oauth_config::resolve(&legacy_oauth.client_id, &legacy_oauth.client_secret);
        if let Err(err) = &resolved {
            tracing::warn!(error = %err, "Google OAuth client is not configured");
        } else if let Ok(client) = &resolved {
            tracing::info!(source = client.source, "Google OAuth client configured");
        }
        let previous_configs = self
            .state
            .read()
            .map(|state| state.configs.clone())
            .unwrap_or_default();
        let previous_auth_ready = self
            .shared
            .info
            .lock()
            .map(|info| info.auth_ready.clone())
            .unwrap_or_default();

        let mut providers: HashMap<String, Arc<DriveClient>> = HashMap::new();
        let mut auth_ready: HashSet<String> = HashSet::new();
        let mut config_errors: Vec<(String, Option<String>)> = Vec::new();
        let mut changed_ids: Vec<String> = Vec::new();
        for cfg in configs {
            let unchanged = previous_configs.get(&cfg.id) == Some(cfg);
            if !unchanged {
                changed_ids.push(cfg.id.clone());
            }
            let mut loaded = false;
            if cfg.enabled {
                match &resolved {
                    Ok(client) => {
                        let credential_key = crate::credentials::credential_key_for_config(cfg);
                        match self.credentials.load_async(&credential_key).await {
                            Ok(Some(token)) => {
                                providers.insert(
                                    cfg.id.clone(),
                                    Arc::new(
                                        DriveClient::new(
                                            self.http.clone(),
                                            client.clone(),
                                            token,
                                            credential_key,
                                            self.credentials.clone(),
                                        )
                                        .with_store(self.store.clone()),
                                    ),
                                );
                                loaded = true;
                            }
                            Ok(None) => config_errors.push((
                                cfg.id.clone(),
                                Some("Google Drive is not connected".into()),
                            )),
                            Err(err) => config_errors.push((
                                cfg.id.clone(),
                                Some(format!("load Google Drive credentials: {err}")),
                            )),
                        }
                    }
                    Err(err) => config_errors.push((cfg.id.clone(), Some(err.to_string()))),
                }
            }
            if loaded {
                let ready = if unchanged {
                    previous_auth_ready.contains(&cfg.id)
                } else {
                    true
                };
                if ready {
                    auth_ready.insert(cfg.id.clone());
                }
                if !unchanged {
                    config_errors.push((cfg.id.clone(), None));
                }
            }
        }
        {
            let mut state = self.state.write().unwrap_or_else(|err| err.into_inner());
            *state = DynamicState {
                providers,
                configs: configs
                    .iter()
                    .map(|config| (config.id.clone(), config.clone()))
                    .collect(),
            };
        }
        let active_ids: HashSet<String> = configs.iter().map(|cfg| cfg.id.clone()).collect();
        {
            let mut info = self.shared.info.lock().unwrap_or_else(|e| e.into_inner());
            info.running = true;
            info.auth_ready = auth_ready;
            for id in previous_configs.keys() {
                if !active_ids.contains(id) {
                    info.watchers.remove(id);
                    info.errors.remove(id);
                }
            }
            for (id, error) in config_errors {
                if let Some(error) = error {
                    info.errors.insert(id, error);
                } else {
                    info.errors.remove(&id);
                }
            }
        }
        for id in &changed_ids {
            self.shared.clear_cooldown(id);
        }

        self.reload_watchers(configs).await;
        self.ensure_workers().await;
        Ok(())
    }

    async fn reload_watchers(&self, configs: &[Config]) {
        let mut watchers = self.watchers.lock().await;
        let new_configs: HashMap<&str, &Config> = configs
            .iter()
            .map(|config| (config.id.as_str(), config))
            .collect();
        let stale_ids: Vec<String> = watchers
            .iter()
            .filter(|(id, handle)| {
                new_configs
                    .get(id.as_str())
                    .is_none_or(|config| **config != handle.config)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale_ids {
            if let Some(handle) = watchers.remove(&id) {
                handle.cancel.cancel();
                for handle in handle.handles {
                    handle.abort();
                }
            }
        }
        for cfg in configs {
            if watchers.contains_key(&cfg.id) {
                continue;
            }
            let cancel = CancellationToken::new();
            let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::debug!(config = %cfg.id, generation, "starting watcher runtime");
            let handles = vec![
                spawn_scanner(
                    cfg.clone(),
                    self.store.clone(),
                    self.shared.clone(),
                    cancel.clone(),
                ),
                spawn_watcher_supervisor(
                    cfg.clone(),
                    self.store.clone(),
                    self.shared.clone(),
                    cancel.clone(),
                ),
            ];
            watchers.insert(
                cfg.id.clone(),
                WatcherHandle {
                    config: cfg.clone(),
                    generation,
                    cancel,
                    handles,
                },
            );
        }
    }

    async fn ensure_workers(&self) {
        let mut workers = self.workers.lock().await;
        if workers.is_some() {
            return;
        }
        let cancel = CancellationToken::new();
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let mut handles = Vec::with_capacity(WORKER_COUNT);
        for _ in 0..WORKER_COUNT {
            handles.push(tokio::spawn(worker_loop(
                self.store.clone(),
                Arc::clone(&self.state),
                self.shared.clone(),
                cancel.clone(),
                self.steam_games.clone(),
            )));
        }
        *workers = Some(WorkerHandle {
            generation,
            cancel,
            handles,
        });
    }

    #[cfg(test)]
    fn watcher_generation(&self, config_id: &str) -> Option<u64> {
        self.watchers
            .try_lock()
            .ok()
            .and_then(|watchers| watchers.get(config_id).map(|handle| handle.generation))
    }

    #[cfg(test)]
    async fn worker_generation(&self) -> Option<u64> {
        self.workers
            .lock()
            .await
            .as_ref()
            .map(|workers| workers.generation)
    }

    pub fn mark_connected(&self, config_id: &str) {
        if let Ok(mut info) = self.shared.info.lock() {
            info.auth_ready.insert(config_id.to_owned());
            info.errors.remove(config_id);
        }
        self.shared.wake.notify_waiters();
    }

    pub fn clear_cooldown(&self, config_id: &str) {
        self.shared.clear_cooldown(config_id);
        self.shared.wake.notify_waiters();
    }

    pub async fn shutdown(&self) {
        let mut watchers = self.watchers.lock().await;
        for (_, handle) in watchers.drain() {
            handle.cancel.cancel();
            for handle in handle.handles {
                handle.abort();
            }
        }
        drop(watchers);
        let mut workers = self.workers.lock().await;
        if let Some(old) = workers.take() {
            old.cancel.cancel();
            let mut handles = old.handles;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            for handle in &mut handles {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if tokio::time::timeout(remaining, &mut *handle).await.is_err() {
                    handle.abort();
                }
            }
        }
        if let Ok(mut info) = self.shared.info.lock() {
            info.running = false;
        }
    }
}

fn spawn_scanner(
    config: Config,
    store: Arc<UploadStore>,
    shared: Arc<Shared>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let cfg = config.clone();
            let st = store.clone();
            let sh = shared.clone();
            let token = cancel.clone();
            let result =
                tokio::task::spawn_blocking(move || scan_once(&cfg, &st, &sh, &token)).await;
            match result {
                Ok(Ok(_)) => {}
                Ok(Err(err)) if !cancel.is_cancelled() => {
                    tracing::warn!(config = %config.id, error = %err, "reconciliation scan failed");
                    shared.set_error(&config.id, format!("Filesystem scan failed: {err}"));
                }
                Err(err) if !cancel.is_cancelled() => {
                    tracing::warn!(config = %config.id, error = %err, "reconciliation scan task failed");
                }
                _ => {}
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(SCAN_INTERVAL) => {}
            }
        }
    })
}

fn scan_once(
    config: &Config,
    store: &UploadStore,
    shared: &Shared,
    cancel: &CancellationToken,
) -> Result<usize> {
    let filter = FileFilter::new(config);
    let baseline = store.load_baseline(&config.id).unwrap_or_default();
    let snapshot = store.load_scan_snapshot(&config.id).unwrap_or_default();
    let stop = AtomicBool::new(false);
    let mut updates: Vec<ScanUpdate> = Vec::new();
    let result = files::walk_files(
        Path::new(&config.local_root),
        &filter,
        &stop,
        |path, rel| {
            if cancel.is_cancelled() {
                stop.store(true, Ordering::Relaxed);
                return;
            }
            let metadata = fs::metadata(&path).ok();
            if let Some((baseline_size, baseline_modified)) = baseline.get(&rel) {
                if let Some(metadata) = &metadata
                    && metadata.len() as i64 == *baseline_size
                    && files::modified_ms(metadata) == Some(*baseline_modified)
                {
                    return;
                }
                if let Err(err) = store.remove_baseline(&config.id, &rel) {
                    tracing::warn!(path = %rel, error = %err, "release file baseline");
                }
            }
            if let Some(metadata) = &metadata
                && snapshot.get(&rel).is_some_and(|row| {
                    row.is_unchanged(metadata.len() as i64, files::modified_ns(metadata))
                })
            {
                return;
            }
            match files::fingerprint_if_stable(&path, Duration::from_secs(2)) {
                Ok(Some(hashes)) => {
                    updates.push(ScanUpdate {
                        local_path: path.to_string_lossy().into_owned(),
                        relative_path: rel,
                        fingerprint: hashes.sha256,
                        md5: hashes.md5,
                        fingerprint_size: Some(hashes.size),
                        fingerprint_modified_ns: hashes.modified_ns,
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    let message = err
                        .to_string()
                        .replace(&path.to_string_lossy().into_owned(), &rel);
                    tracing::warn!(path = %rel, error = %message, "fingerprint file during scan")
                }
            }
        },
    );
    let mut count = updates.len();
    if !updates.is_empty() {
        match store.apply_scan_updates(
            &config.id,
            config.account_id.as_deref().unwrap_or(""),
            &config.remote_root,
            &updates,
        ) {
            Ok(()) => shared.wake.notify_one(),
            Err(err) => {
                count = 0;
                tracing::warn!(
                    config = %config.id,
                    files = updates.len(),
                    error = %err,
                    "queue discovered files"
                );
                shared.set_error(
                    &config.id,
                    format!("Could not queue a discovered file: {err}"),
                );
            }
        }
    }
    if result.is_ok() {
        tracing::debug!(config = %config.id, files = count, "reconciliation scan complete");
    }
    result.map(|_| count)
}

fn spawn_watcher_supervisor(
    config: Config,
    store: Arc<UploadStore>,
    shared: Arc<Shared>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if cancel.is_cancelled() {
                break;
            }
            shared.set_watcher_active(&config.id, false);
            match watch_root(&config, &store, &shared, &cancel).await {
                Ok(()) if cancel.is_cancelled() => break,
                Ok(()) => {}
                Err(err) if !cancel.is_cancelled() => {
                    tracing::warn!(config = %config.id, error = %err, "filesystem watcher stopped");
                    shared.set_error(&config.id, format!("Filesystem watcher stopped: {err}"));
                }
                Err(_) => break,
            }
            shared.set_watcher_active(&config.id, false);
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(WATCH_RETRY) => {}
            }
        }
        shared.set_watcher_active(&config.id, false);
    })
}

async fn watch_root(
    config: &Config,
    store: &Arc<UploadStore>,
    shared: &Arc<Shared>,
    cancel: &CancellationToken,
) -> Result<()> {
    let root = files::canonical_root(Path::new(&config.local_root))?;
    let (tx, mut rx) = mpsc::unbounded_channel::<notify::Result<Event>>();
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |event| {
        let _ = tx.send(event);
    })?;
    watcher.watch(&root, RecursiveMode::Recursive)?;
    shared.set_watcher_active(&config.id, true);
    shared.clear_error_with_prefix(&config.id, "Filesystem watcher");
    shared.clear_error_with_prefix(&config.id, "Filesystem scan failed");
    tracing::debug!(config = %config.id, "watching folder");

    let filter = Arc::new(FileFilter::new(config));
    let mut pending: HashMap<PathBuf, Instant> = HashMap::new();
    loop {
        let next_deadline = pending.values().min().copied();
        let sleep = async {
            match next_deadline {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(sleep);
        tokio::select! {
            _ = cancel.cancelled() => {
                shared.set_watcher_active(&config.id, false);
                return Ok(());
            }
            event = rx.recv() => {
                match event {
                    Some(Ok(event)) => handle_notify_event(event, &root, &filter, &mut watcher, &mut pending, cancel),
                    Some(Err(err)) => return Err(anyhow::anyhow!("filesystem watcher error: {err}")),
                    None => return Err(anyhow::anyhow!("filesystem watcher channel closed")),
                }
            }
            _ = &mut sleep => {
                let now = Instant::now();
                let due: Vec<PathBuf> = pending
                    .iter()
                    .filter(|(_, deadline)| **deadline <= now)
                    .map(|(path, _)| path.clone())
                    .collect();
                for path in due {
                    pending.remove(&path);
                    tokio::spawn(verify_and_enqueue(
                        path,
                        root.clone(),
                        config.clone(),
                        Arc::clone(store),
                        Arc::clone(shared),
                        cancel.clone(),
                    ));
                }
            }
        }
    }
}

fn handle_notify_event(
    event: Event,
    root: &Path,
    filter: &FileFilter,
    watcher: &mut RecommendedWatcher,
    pending: &mut HashMap<PathBuf, Instant>,
    cancel: &CancellationToken,
) {
    let deadline = Instant::now() + DEBOUNCE;
    for path in event.paths {
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                // Recursive watches usually add new directories automatically.
                // Explicitly adding is harmless if already present and repairs
                // backends that require it.
                let _ = watcher.watch(&path, RecursiveMode::Recursive);
                let stop = AtomicBool::new(false);
                for (file, _) in files::collect_files(root, &path, filter, &stop) {
                    if cancel.is_cancelled() {
                        return;
                    }
                    pending.insert(file, deadline);
                }
            }
            Ok(meta) if meta.is_file() => {
                if files::relative_path(root, &path).is_some_and(|rel| filter.matches(&rel, false))
                {
                    pending.insert(path, deadline);
                }
            }
            _ => {
                pending.remove(&path);
            }
        }
    }
}

async fn verify_and_enqueue(
    path: PathBuf,
    root: PathBuf,
    config: Config,
    store: Arc<UploadStore>,
    shared: Arc<Shared>,
    cancel: CancellationToken,
) {
    tokio::select! {
        _ = cancel.cancelled() => return,
        _ = tokio::time::sleep(STABILITY_WAIT) => {}
    }
    let Ok(first) = tokio::fs::metadata(&path).await else {
        return;
    };
    if !first.is_file() {
        return;
    }
    tokio::select! {
        _ = cancel.cancelled() => return,
        _ = tokio::time::sleep(STABILITY_WAIT) => {}
    }
    let Ok(second) = tokio::fs::metadata(&path).await else {
        return;
    };
    if !second.is_file()
        || second.len() != first.len()
        || second.modified().ok() != first.modified().ok()
    {
        return;
    }
    let hash_path = path.clone();
    let Ok(Ok(hashes)) = tokio::task::spawn_blocking(move || files::hash_file(&hash_path)).await
    else {
        return;
    };
    let Ok(third) = tokio::fs::metadata(&path).await else {
        return;
    };
    if third.len() != second.len() || third.modified().ok() != second.modified().ok() {
        return;
    }
    let Some(relative) = files::relative_path(&root, &path) else {
        return;
    };
    if !FileFilter::new(&config).matches(&relative, false) || cancel.is_cancelled() {
        return;
    }
    if let Some(modified_ms) = files::modified_ms(&third)
        && store
            .baseline_matches(&config.id, &relative, third.len() as i64, modified_ms)
            .unwrap_or(false)
    {
        return;
    }
    if let Err(err) = store.remove_baseline(&config.id, &relative) {
        tracing::warn!(path = %relative, error = %err, "release file baseline");
    }
    if let Err(err) = store.enqueue_with_fingerprint(
        &config.id,
        &path.to_string_lossy(),
        &relative,
        &hashes.sha256,
        &hashes.md5,
        config.account_id.as_deref().unwrap_or(""),
        &config.remote_root,
        third.len() as i64,
        files::modified_ns(&third),
    ) {
        tracing::warn!(path = %relative, error = %err, "queue changed file");
        shared.set_error(
            &config.id,
            format!("Could not queue a discovered file: {err}"),
        );
        return;
    }
    tracing::info!(path = %relative, "discovered image");
    shared.wake.notify_one();
}

async fn worker_loop(
    store: Arc<UploadStore>,
    state: Arc<RwLock<DynamicState>>,
    shared: Arc<Shared>,
    cancel: CancellationToken,
    steam_games: Arc<GameNameResolver>,
) {
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let active_ids = shared.claimable_config_ids();
        match store.claim_next(&active_ids, Utc::now()) {
            Ok(Some(job)) => {
                let looked_up = {
                    let state = state.read().unwrap_or_else(|err| err.into_inner());
                    match (
                        state.providers.get(&job.config_id).cloned(),
                        state.configs.get(&job.config_id).cloned(),
                    ) {
                        (Some(provider), Some(config)) => Some((provider, config)),
                        _ => None,
                    }
                };
                let Some((provider, config)) = looked_up else {
                    let _ = store.mark_retry(
                        &job,
                        "cloud provider is not available",
                        Utc::now() + ChronoDuration::minutes(1),
                    );
                    continue;
                };
                if process_job(
                    &store,
                    provider.as_ref(),
                    &config,
                    &shared,
                    &cancel,
                    &steam_games,
                    &job,
                )
                .await
                {
                    return;
                }
            }
            Ok(None) => {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = shared.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "claim upload job");
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        }
    }
}

/// Returns true when shutdown was requested during an upload.
async fn process_job(
    store: &UploadStore,
    provider: &DriveClient,
    config: &Config,
    shared: &Arc<Shared>,
    cancel: &CancellationToken,
    steam_games: &GameNameResolver,
    job: &Job,
) -> bool {
    if cancel.is_cancelled() {
        return true;
    }
    let local_path = PathBuf::from(&job.local_path);
    let total_size = match tokio::fs::metadata(&local_path).await {
        Ok(meta) if meta.is_file() => meta.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let _ = store.mark_canceled(job, "source file is no longer available");
            return false;
        }
        Ok(_) => {
            let _ = store.mark_failed(job, "source path is not a regular file");
            return false;
        }
        Err(err) => {
            let message = format!("cannot access source file: {err}");
            let _ = store.mark_retry(job, &message, Utc::now() + retry_delay(job.attempts));
            return false;
        }
    };
    if !config.enabled {
        let _ = store.mark_canceled(job, "configuration was disabled");
        return false;
    }

    let remote_relative_path = match config.integration {
        Some(IntegrationKind::Steam) => {
            let Some((app_id, _)) = steam::parse_screenshot_path(&job.relative_path) else {
                let message = format!("invalid Steam screenshot path: {}", job.relative_path);
                let _ = store.mark_failed(job, &message);
                shared.set_error(&job.config_id, message.clone());
                tracing::error!(path = %job.relative_path, error = %message, "upload failed permanently");
                return false;
            };
            // Name resolution is cached and never blocks the watcher or other workers.
            let game_name = steam_games.resolve(app_id).await;
            match steam::remote_relative_path(game_name.as_deref(), app_id, &job.relative_path) {
                Some(path) => path,
                None => {
                    let message =
                        format!("could not map Steam screenshot path: {}", job.relative_path);
                    let _ = store.mark_failed(job, &message);
                    shared.set_error(&job.config_id, message);
                    return false;
                }
            }
        }
        Some(IntegrationKind::Nvidia) => match nvidia::remote_relative_path(&job.relative_path) {
            Some(path) => path,
            None => {
                let message = format!(
                    "could not map NVIDIA screenshot path: {}",
                    job.relative_path
                );
                let _ = store.mark_failed(job, &message);
                shared.set_error(&job.config_id, message);
                return false;
            }
        },
        None => job.relative_path.clone(),
    };
    tracing::info!(
        path = %job.relative_path,
        remote = %remote_relative_path,
        config = %job.config_id,
        attempt = job.attempts,
        "uploading"
    );
    let request = UploadRequest {
        local_path: local_path.clone(),
        remote_relative_path,
        remote_root: config.remote_root.clone(),
        remote_file_id: job.remote_file_id.clone(),
        job_id: job.id,
        config_id: job.config_id.clone(),
        local_md5: job.md5.clone(),
        pregenerated_id: job.pregenerated_id.clone(),
        session_uri: job.session_uri.clone(),
        session_size: job.session_size,
        session_remote_id: job.session_remote_id.clone(),
        lease_id: job.lease_id,
    };
    shared.set_upload_progress(job.id, 0, total_size);
    if let Err(err) = store.set_bytes_total(job, total_size) {
        tracing::warn!(error = %err, job = job.id, "record upload size");
    }
    let progress_shared = Arc::clone(shared);
    let progress_job_id = job.id;
    let progress: DriveUploadProgress = Arc::new(move |bytes_uploaded, bytes_total| {
        progress_shared.set_upload_progress(progress_job_id, bytes_uploaded, bytes_total);
    });
    let result = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = store.mark_retry(job, "upload interrupted by application shutdown", Utc::now() + ChronoDuration::minutes(1));
            shared.remove_upload_progress(job.id);
            return true;
        }
        result = provider.upload(&request, progress) => result,
    };

    let keep_worker = match result {
        Ok(uploaded) => {
            if let Err(err) = store.mark_success(job, &uploaded.remote_file_id) {
                tracing::error!(error = %err, "record upload success");
                shared.set_error(
                    &job.config_id,
                    format!("Upload succeeded but its queue state could not be saved: {err}"),
                );
            } else {
                tracing::info!(path = %job.relative_path, config = %job.config_id, "uploaded");
                clear_drive_error(shared, &job.config_id);
            }
            false
        }
        Err(DriveError::Permanent { message, .. }) => {
            let _ = store.mark_failed(job, &message);
            shared.set_error(&job.config_id, message.clone());
            tracing::error!(path = %job.relative_path, error = %message, "upload failed permanently");
            false
        }
        Err(DriveError::AuthRequired(message)) => {
            let next = Utc::now() + ChronoDuration::hours(1);
            let _ = store.mark_retry(job, &message, next);
            if let Some(account_id) = &config.account_id {
                let _ = store.set_account_auth_status(account_id, "auth_required");
            }
            shared.set_auth_required(
                &job.config_id,
                format!("Google Drive needs to be reconnected: {message}"),
            );
            tracing::warn!(path = %job.relative_path, error = %message, "upload requires reauthorization");
            false
        }
        Err(DriveError::RateLimited {
            message,
            retry_after,
            daily,
        }) => {
            let delay = if daily {
                daily_limit_delay()
            } else {
                retry_after
                    .map(chrono_from_std)
                    .unwrap_or_else(|| retry_delay(job.attempts))
            };
            let next = Utc::now() + delay;
            let _ = store.mark_retry(job, &message, next);
            shared.set_cooldown(&job.config_id, chrono_to_std(delay));
            shared.set_error(&job.config_id, message.clone());
            tracing::warn!(
                path = %job.relative_path,
                attempt = job.attempts,
                next = %next,
                daily,
                error = %message,
                "Google Drive rate limited the upload; will retry"
            );
            false
        }
        Err(DriveError::QuotaExceeded(message)) => {
            let delay = ChronoDuration::minutes(15);
            let next = Utc::now() + delay;
            let _ = store.mark_retry(job, &message, next);
            shared.set_cooldown(&job.config_id, chrono_to_std(delay));
            shared.set_error(&job.config_id, message.clone());
            tracing::warn!(
                path = %job.relative_path,
                next = %next,
                error = %message,
                "Google Drive storage is full; upload paused"
            );
            false
        }
        Err(DriveError::Config(message)) => {
            let delay = ChronoDuration::hours(1);
            let next = Utc::now() + delay;
            let _ = store.mark_retry(job, &message, next);
            shared.set_cooldown(&job.config_id, chrono_to_std(delay));
            shared.set_error(&job.config_id, message.clone());
            tracing::warn!(path = %job.relative_path, error = %message, "Google Drive configuration error");
            false
        }
        Err(DriveError::Blocked(message)) => {
            let delay = ChronoDuration::hours(1);
            let next = Utc::now() + delay;
            let _ = store.mark_retry(job, &message, next);
            shared.set_cooldown(&job.config_id, chrono_to_std(delay));
            shared.set_error(&job.config_id, message.clone());
            tracing::warn!(path = %job.relative_path, error = %message, "Google Drive access blocked");
            false
        }
        Err(DriveError::Transient(message)) => {
            let delay = retry_delay(job.attempts);
            let next = Utc::now() + delay;
            let _ = store.mark_retry(job, &message, next);
            shared.set_cooldown(&job.config_id, chrono_to_std(delay));
            tracing::warn!(path = %job.relative_path, attempt = job.attempts, next = %next, error = %message, "upload failed; will retry");
            false
        }
    };
    shared.remove_upload_progress(job.id);
    keep_worker
}

fn clear_drive_error(shared: &Shared, config_id: &str) {
    for prefix in [
        "Google Drive needs to be reconnected:",
        "Google Drive storage is full:",
        "Google Drive rate limit",
        "Google Drive daily upload quota",
        "Google Drive is temporarily",
        "Google Drive rejected the",
        "Google Drive permission",
        "Google Drive API is not",
        "Google Drive access is blocked",
        "Google OAuth client configuration is invalid",
    ] {
        shared.clear_error_with_prefix(config_id, prefix);
    }
}

fn chrono_from_std(duration: Duration) -> ChronoDuration {
    ChronoDuration::from_std(duration).unwrap_or_else(|_| ChronoDuration::seconds(60))
}

fn chrono_to_std(duration: ChronoDuration) -> Duration {
    duration.to_std().unwrap_or(Duration::from_secs(60))
}

fn daily_limit_delay() -> ChronoDuration {
    let now = Utc::now();
    let today_reset = now
        .date_naive()
        .and_hms_opt(8, 0, 0)
        .expect("valid time")
        .and_utc();
    let next_reset = if now < today_reset {
        today_reset
    } else {
        today_reset + ChronoDuration::days(1)
    };
    next_reset
        .signed_duration_since(now)
        .max(ChronoDuration::minutes(1))
}

fn retry_delay(attempts: i64) -> ChronoDuration {
    let attempts = attempts.clamp(1, 8) as u32;
    let base_secs = 5u64.saturating_mul(1u64 << (attempts - 1)).min(600);
    let max_jitter = (base_secs / 4).max(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let jitter = (nanos as u64) % max_jitter;
    ChronoDuration::seconds((base_secs + jitter) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn shared_state_gates_claiming_on_auth_and_cooldowns() {
        let shared = Shared::new();
        {
            let mut info = shared.info.lock().unwrap();
            info.auth_ready.insert("a".into());
            info.auth_ready.insert("b".into());
        }
        assert_eq!(shared.claimable_config_ids(), vec!["a", "b"]);

        shared.set_cooldown("a", Duration::from_secs(60));
        assert_eq!(shared.claimable_config_ids(), vec!["b"]);
        shared.clear_cooldown("a");
        assert_eq!(shared.claimable_config_ids(), vec!["a", "b"]);

        shared.set_auth_required("a", "reconnect".into());
        assert_eq!(shared.claimable_config_ids(), vec!["b"]);
        assert_eq!(
            shared
                .info
                .lock()
                .unwrap()
                .errors
                .get("a")
                .map(String::as_str),
            Some("reconnect")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reload_of_one_config_preserves_other_watchers_and_workers() {
        let root_a = tempdir().unwrap();
        let root_b = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(state.path().join("uploads.db")).unwrap());
        let credentials = Arc::new(CredentialStore::new(state.path().join("tokens")).unwrap());
        let engine = Engine::new(
            store,
            credentials,
            Client::new(),
            state.path().join("steam_games.json"),
        );
        let now = Utc::now();
        let make_config = |id: &str, root: &Path, remote_root: &str| Config {
            id: id.into(),
            name: id.into(),
            local_root: root.to_string_lossy().into_owned(),
            provider: crate::config::PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: remote_root.into(),
            enabled: false,
            include_extensions: vec![".png".into()],
            exclude_patterns: vec![],
            account_id: None,
            include_existing: true,
            created_at: now,
            updated_at: now,
            integration: None,
        };
        let config_a = make_config("a", root_a.path(), "A");
        let config_b = make_config("b", root_b.path(), "B");
        engine
            .reload(
                &[config_a.clone(), config_b.clone()],
                &GoogleOAuth::default(),
            )
            .await
            .unwrap();
        let a_generation = engine.watcher_generation("a").unwrap();
        let b_generation = engine.watcher_generation("b").unwrap();
        let workers_generation = engine.worker_generation().await.unwrap();

        let mut changed_a = config_a;
        changed_a.remote_root = "A-Changed".into();
        changed_a.updated_at = Utc::now();
        engine
            .reload(&[changed_a, config_b], &GoogleOAuth::default())
            .await
            .unwrap();
        assert_ne!(engine.watcher_generation("a").unwrap(), a_generation);
        assert_eq!(engine.watcher_generation("b").unwrap(), b_generation);
        assert_eq!(
            engine.worker_generation().await.unwrap(),
            workers_generation
        );
        engine.shutdown().await;
    }

    #[test]
    fn scan_skips_baselined_files_until_they_change() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = UploadStore::open(state.path().join("uploads.db")).unwrap();
        let file = root.path().join("shot.png");
        let old = SystemTime::now() - Duration::from_secs(10);
        std::fs::write(&file, b"original").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();

        let metadata = fs::metadata(&file).unwrap();
        let baseline = vec![(
            "shot.png".to_owned(),
            metadata.len() as i64,
            files::modified_ms(&metadata).unwrap(),
        )];
        store.replace_baseline("cfg", &baseline).unwrap();

        let now = Utc::now();
        let config = Config {
            id: "cfg".into(),
            name: "Test".into(),
            local_root: root.path().to_string_lossy().into_owned(),
            provider: crate::config::PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: "Screenshots".into(),
            enabled: true,
            include_extensions: vec![".png".into()],
            exclude_patterns: vec![],
            account_id: None,
            include_existing: false,
            created_at: now,
            updated_at: now,
            integration: None,
        };
        let shared = Shared::new();
        let cancel = CancellationToken::new();

        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 0);
        assert_eq!(store.stats("cfg").unwrap().queued, 0);

        std::fs::write(&file, b"changed content").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 1);
        assert_eq!(store.stats("cfg").unwrap().queued, 1);
        assert!(store.load_baseline("cfg").unwrap().is_empty());
    }

    fn scan_test_config(root: &Path) -> Config {
        let now = Utc::now();
        Config {
            id: "cfg".into(),
            name: "Test".into(),
            local_root: root.to_string_lossy().into_owned(),
            provider: crate::config::PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: "Screenshots".into(),
            enabled: true,
            include_extensions: vec![".png".into()],
            exclude_patterns: vec![],
            account_id: None,
            include_existing: false,
            created_at: now,
            updated_at: now,
            integration: None,
        }
    }

    fn set_modified(path: &Path, modified: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }

    #[test]
    fn scan_skips_unchanged_files_and_updates_changed_metadata() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = UploadStore::open(state.path().join("uploads.db")).unwrap();
        let file = root.path().join("shot.png");
        let old = SystemTime::now() - Duration::from_secs(10);
        std::fs::write(&file, b"original").unwrap();
        set_modified(&file, old);

        let config = scan_test_config(root.path());
        let shared = Shared::new();
        let cancel = CancellationToken::new();

        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 1);
        assert_eq!(store.stats("cfg").unwrap().queued, 1);
        let job = store
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        store.mark_success(&job, "remote").unwrap();
        let first_metadata = fs::metadata(&file).unwrap();
        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        let row = &snapshot["shot.png"];
        assert_eq!(row.fingerprint_size, Some(first_metadata.len() as i64));
        assert_eq!(
            row.fingerprint_modified_ns,
            files::modified_ns(&first_metadata)
        );
        let updated_at_before = store.recent_activity(10).unwrap()[0].updated_at;

        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 0);
        let stats = store.stats("cfg").unwrap();
        assert_eq!(stats.uploaded, 1);
        assert_eq!(stats.queued, 0);
        assert_eq!(
            store.recent_activity(10).unwrap()[0].updated_at,
            updated_at_before
        );
        assert_eq!(store.load_scan_snapshot("cfg").unwrap(), snapshot);

        // Same fingerprint with new mtime is rehashed, records metadata, and
        // keeps the completed upload state.
        set_modified(&file, old + Duration::from_secs(1));
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 1);
        let stats = store.stats("cfg").unwrap();
        assert_eq!(stats.uploaded, 1);
        assert_eq!(stats.queued, 0);
        let touched_metadata = fs::metadata(&file).unwrap();
        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        let row = &snapshot["shot.png"];
        assert_eq!(row.fingerprint_size, Some(touched_metadata.len() as i64));
        assert_eq!(
            row.fingerprint_modified_ns,
            files::modified_ns(&touched_metadata)
        );

        // Changed content is rehashed, re-queued, and stored with new metadata.
        std::fs::write(&file, b"changed content").unwrap();
        set_modified(&file, old + Duration::from_secs(2));
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 1);
        let stats = store.stats("cfg").unwrap();
        assert_eq!(stats.uploaded, 0);
        assert_eq!(stats.queued, 1);
        let changed_metadata = fs::metadata(&file).unwrap();
        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        let row = &snapshot["shot.png"];
        assert_eq!(row.fingerprint_size, Some(changed_metadata.len() as i64));
        assert_eq!(
            row.fingerprint_modified_ns,
            files::modified_ns(&changed_metadata)
        );
        assert_eq!(row.state, "queued");
    }

    #[test]
    fn scan_rescans_canceled_rows_even_when_metadata_matches() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = UploadStore::open(state.path().join("uploads.db")).unwrap();
        let file = root.path().join("shot.png");
        let old = SystemTime::now() - Duration::from_secs(10);
        std::fs::write(&file, b"original").unwrap();
        set_modified(&file, old);

        let config = scan_test_config(root.path());
        let shared = Shared::new();
        let cancel = CancellationToken::new();
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 1);
        let job = store
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        store.mark_canceled(&job, "missing").unwrap();
        assert_eq!(store.stats("cfg").unwrap().canceled, 1);
        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        assert_eq!(snapshot["shot.png"].state, "canceled");

        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 1);
        let stats = store.stats("cfg").unwrap();
        assert_eq!(stats.queued, 1);
        assert_eq!(stats.canceled, 0);
        assert_eq!(
            store.load_scan_snapshot("cfg").unwrap()["shot.png"].state,
            "queued"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reload_does_not_requeue_inflight_uploads() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(state.path().join("uploads.db")).unwrap());
        let credentials = Arc::new(CredentialStore::new(state.path().join("tokens")).unwrap());
        let engine = Engine::new(
            store.clone(),
            credentials,
            Client::new(),
            state.path().join("steam_games.json"),
        );
        let now = Utc::now();
        let config = Config {
            id: "cfg".into(),
            name: "Test".into(),
            local_root: root.path().to_string_lossy().into_owned(),
            provider: crate::config::PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: "Screenshots".into(),
            enabled: false,
            include_extensions: vec![".png".into()],
            exclude_patterns: vec![],
            account_id: None,
            include_existing: true,
            created_at: now,
            updated_at: now,
            integration: None,
        };
        store
            .enqueue(
                "cfg",
                &root.path().join("a.png").to_string_lossy(),
                "a.png",
                "fp",
                "md5",
                "account",
                "Screenshots",
            )
            .unwrap();
        let job = store
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();

        engine
            .reload(&[config], &GoogleOAuth::default())
            .await
            .unwrap();

        let stats = store.stats("cfg").unwrap();
        assert_eq!(stats.uploading, 1);
        assert_eq!(stats.queued, 0);
        assert!(
            store
                .claim_next(&["cfg".into()], Utc::now())
                .unwrap()
                .is_none()
        );
        assert!(store.mark_success(&job, "remote-id").unwrap());
        engine.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_queues_a_new_nested_image() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(state.path().join("uploads.db")).unwrap());
        let credentials = Arc::new(CredentialStore::new(state.path().join("tokens")).unwrap());
        let engine = Engine::new(
            store.clone(),
            credentials,
            Client::new(),
            state.path().join("steam_games.json"),
        );
        let now = Utc::now();
        let config = Config {
            id: "cfg".into(),
            name: "Test".into(),
            local_root: root.path().to_string_lossy().into_owned(),
            provider: crate::config::PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: "Screenshots".into(),
            enabled: true,
            include_extensions: vec![".png".into()],
            exclude_patterns: vec![],
            account_id: None,
            include_existing: true,
            created_at: now,
            updated_at: now,
            integration: None,
        };
        engine
            .reload(std::slice::from_ref(&config), &GoogleOAuth::default())
            .await
            .unwrap();

        let mut watching = false;
        for _ in 0..50 {
            if engine.snapshot().watchers.contains("cfg") {
                watching = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(watching, "watcher did not start");

        let nested = root.path().join("one/two/three");
        tokio::fs::create_dir_all(&nested).await.unwrap();
        let image = nested.join("screenshot.png");
        tokio::fs::write(&image, b"image bytes").await.unwrap();

        let mut queued = false;
        for _ in 0..100 {
            if store.stats("cfg").unwrap().queued == 1 {
                queued = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(queued, "new nested image was not queued by the watcher");
        let metadata = fs::metadata(&image).unwrap();
        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        let row = &snapshot["one/two/three/screenshot.png"];
        assert_eq!(row.fingerprint_size, Some(metadata.len() as i64));
        assert_eq!(row.fingerprint_modified_ns, files::modified_ns(&metadata));
        let shared = Shared::new();
        let cancel = CancellationToken::new();
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 0);
        assert_eq!(store.stats("cfg").unwrap().queued, 1);
        engine.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nvidia_config_queues_existing_and_new_profile_screenshots() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let profile = root.path().join("The Witcher 3");
        let nested = profile.join("Nested");
        tokio::fs::create_dir_all(&nested).await.unwrap();
        let existing = profile.join("existing.png");
        tokio::fs::write(&existing, b"existing image")
            .await
            .unwrap();
        // Make the existing capture old enough for the scanner's stability check.
        std::fs::File::options()
            .write(true)
            .open(&existing)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(10)),
            )
            .unwrap();
        tokio::fs::write(profile.join("recording.mp4"), b"video")
            .await
            .unwrap();
        tokio::fs::write(root.path().join("root-level.png"), b"stray")
            .await
            .unwrap();

        let store = Arc::new(UploadStore::open(state.path().join("uploads.db")).unwrap());
        let credentials = Arc::new(CredentialStore::new(state.path().join("tokens")).unwrap());
        let engine = Engine::new(
            store.clone(),
            credentials,
            Client::new(),
            state.path().join("steam_games.json"),
        );
        let now = Utc::now();
        let config = Config {
            id: crate::nvidia::CONFIG_ID.into(),
            name: crate::nvidia::CONFIG_NAME.into(),
            local_root: root.path().to_string_lossy().into_owned(),
            provider: crate::config::PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: crate::config::DEFAULT_NVIDIA_REMOTE_ROOT.into(),
            enabled: true,
            include_extensions: vec![".png".into(), ".jpg".into(), ".jpeg".into()],
            exclude_patterns: vec![],
            account_id: None,
            include_existing: true,
            created_at: now,
            updated_at: now,
            integration: Some(crate::config::IntegrationKind::Nvidia),
        };
        engine
            .reload(&[config], &GoogleOAuth::default())
            .await
            .unwrap();

        let mut scanned = false;
        for _ in 0..100 {
            if store.stats(crate::nvidia::CONFIG_ID).unwrap().queued == 1 {
                scanned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(scanned, "existing NVIDIA screenshot was not queued");

        let mut watching = false;
        for _ in 0..50 {
            if engine
                .snapshot()
                .watchers
                .contains(crate::nvidia::CONFIG_ID)
            {
                watching = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(watching, "NVIDIA watcher did not start");

        let new_capture = nested.join("new capture.png");
        tokio::fs::write(&new_capture, b"new image").await.unwrap();
        let mut queued_new = false;
        for _ in 0..100 {
            if store.stats(crate::nvidia::CONFIG_ID).unwrap().queued == 2 {
                queued_new = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        engine.shutdown().await;
        assert!(
            queued_new,
            "new NVIDIA screenshot was not queued by the watcher"
        );
    }
}
