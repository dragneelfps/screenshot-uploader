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
use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore, mpsc};
use tokio::task::{JoinHandle, JoinSet};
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
const WATCH_EVENT_CAPACITY: usize = 1024;
const WATCH_PENDING_FILE_LIMIT: usize = 2048;
const WATCH_PENDING_DIR_LIMIT: usize = 128;
const WATCH_VERIFY_CONCURRENCY: usize = 8;
const WALK_CONCURRENCY: usize = 2;
const HASH_CONCURRENCY: usize = 2;
const SCAN_CONCURRENCY: usize = 2;
const AUTH_REQUIRED_PREFIX: &str = "Google Drive needs to be reconnected:";
const ACCOUNT_ERROR_PREFIXES: [&str; 8] = [
    AUTH_REQUIRED_PREFIX,
    "Google Drive storage is full:",
    "Google Drive rate limit",
    "Google Drive daily upload quota",
    "Google Drive is temporarily",
    "Google Drive API is not",
    "Google OAuth client configuration is invalid",
    "Google Drive access is blocked",
];
const DRIVE_ERROR_PREFIXES: [&str; 11] = [
    AUTH_REQUIRED_PREFIX,
    "Google Drive storage is full:",
    "Google Drive rate limit",
    "Google Drive daily upload quota",
    "Google Drive is temporarily",
    "Google Drive rejected the",
    "Google Drive permission",
    "Google Drive API is not",
    "Google Drive access is blocked",
    "Google Drive folder access is blocked",
    "Google Drive folder structure limit",
];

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

#[derive(Default)]
struct BreakerState {
    /// Maps each configured source to its account/credential scope key.
    scopes: HashMap<String, String>,
    /// Configs with a loaded Drive provider in the current runtime.
    loaded: HashSet<String>,
    /// Account/credential-scoped cooldowns (rate limits, quota, auth, transient).
    cooldowns: HashMap<String, Instant>,
    /// Source-scoped cooldowns for folder-specific blocking/configuration errors.
    source_cooldowns: HashMap<String, Instant>,
    /// Account/credential-scoped auth-required messages.
    auth_required: HashMap<String, String>,
}

impl BreakerState {
    fn scope_for(&self, config_id: &str) -> String {
        self.scopes
            .get(config_id)
            .cloned()
            .unwrap_or_else(|| config_id.to_owned())
    }

    fn configs_in_scope(&self, scope: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .scopes
            .iter()
            .filter(|(_, value)| value.as_str() == scope)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }
}

pub struct Shared {
    pub info: Mutex<RuntimeSnapshot>,
    pub wake: Notify,
    progress: Mutex<HashMap<i64, UploadProgressSnapshot>>,
    breaker: Mutex<BreakerState>,
}

impl Shared {
    fn new() -> Self {
        Self {
            info: Mutex::new(RuntimeSnapshot::default()),
            wake: Notify::new(),
            progress: Mutex::new(HashMap::new()),
            breaker: Mutex::new(BreakerState::default()),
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

    fn set_config_scopes(&self, scopes: HashMap<String, String>, loaded: HashSet<String>) {
        let mut breaker = self.breaker.lock().unwrap_or_else(|err| err.into_inner());
        breaker.scopes = scopes;
        breaker.loaded = loaded;
    }

    fn auth_required_messages(&self) -> HashMap<String, String> {
        self.breaker
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .auth_required
            .clone()
    }

    fn scope_config_ids(&self, config_id: &str) -> Vec<String> {
        let breaker = self.breaker.lock().unwrap_or_else(|err| err.into_inner());
        let scope = breaker.scope_for(config_id);
        let mut ids = breaker.configs_in_scope(&scope);
        if !ids.iter().any(|id| id == config_id) {
            ids.push(config_id.to_owned());
        }
        ids
    }

    fn set_auth_required(&self, config_id: &str, message: String) {
        let (message, ids) = {
            let mut breaker = self.breaker.lock().unwrap_or_else(|err| err.into_inner());
            let scope = breaker.scope_for(config_id);
            breaker.auth_required.insert(scope.clone(), message.clone());
            let mut ids = breaker.configs_in_scope(&scope);
            if !ids.iter().any(|id| id == config_id) {
                ids.push(config_id.to_owned());
            }
            (message, ids)
        };
        if let Ok(mut info) = self.info.lock() {
            for id in ids {
                info.auth_ready.remove(&id);
                info.errors.insert(id, message.clone());
            }
        }
    }

    fn mark_connected(&self, config_id: &str) {
        let (restored, all_ids) = {
            let mut breaker = self.breaker.lock().unwrap_or_else(|err| err.into_inner());
            let scope = breaker.scope_for(config_id);
            breaker.auth_required.remove(&scope);
            breaker.cooldowns.remove(&scope);
            breaker.source_cooldowns.remove(config_id);
            let mut ids = breaker.configs_in_scope(&scope);
            if !ids.iter().any(|id| id == config_id) {
                ids.push(config_id.to_owned());
            }
            let restored: Vec<String> = ids
                .iter()
                .filter(|id| *id == config_id || breaker.loaded.contains(*id))
                .cloned()
                .collect();
            (restored, ids)
        };
        if let Ok(mut info) = self.info.lock() {
            for id in restored {
                info.auth_ready.insert(id);
            }
            info.errors.remove(config_id);
            for id in all_ids {
                if id != config_id {
                    clear_error_with_prefix_locked(&mut info, &id, AUTH_REQUIRED_PREFIX);
                }
            }
        }
        self.wake.notify_waiters();
    }

    fn set_cooldown(&self, config_id: &str, delay: Duration) {
        let mut breaker = self.breaker.lock().unwrap_or_else(|err| err.into_inner());
        let scope = breaker.scope_for(config_id);
        breaker.cooldowns.insert(scope, Instant::now() + delay);
    }

    fn set_source_cooldown(&self, config_id: &str, delay: Duration) {
        let mut breaker = self.breaker.lock().unwrap_or_else(|err| err.into_inner());
        breaker
            .source_cooldowns
            .insert(config_id.to_owned(), Instant::now() + delay);
    }

    fn clear_cooldown(&self, config_id: &str) {
        let mut breaker = self.breaker.lock().unwrap_or_else(|err| err.into_inner());
        let scope = breaker.scope_for(config_id);
        breaker.cooldowns.remove(&scope);
        breaker.source_cooldowns.remove(config_id);
    }

    fn claimable_config_ids(&self) -> Vec<String> {
        let auth_ready = self
            .info
            .lock()
            .map(|info| info.auth_ready.clone())
            .unwrap_or_default();
        let breaker = self.breaker.lock().unwrap_or_else(|err| err.into_inner());
        let now = Instant::now();
        let mut ids: Vec<String> = auth_ready
            .into_iter()
            .filter(|config_id| {
                let scope = breaker.scope_for(config_id);
                !breaker.auth_required.contains_key(&scope)
                    && breaker
                        .cooldowns
                        .get(&scope)
                        .is_none_or(|until| *until <= now)
                    && breaker
                        .source_cooldowns
                        .get(config_id)
                        .is_none_or(|until| *until <= now)
            })
            .collect();
        ids.sort();
        ids
    }

    fn set_error(&self, config_id: &str, message: impl Into<String>) {
        if let Ok(mut info) = self.info.lock() {
            info.errors.insert(config_id.to_owned(), message.into());
        }
    }

    fn set_scope_error(&self, config_id: &str, message: impl Into<String>) {
        let ids = self.scope_config_ids(config_id);
        let message = message.into();
        if let Ok(mut info) = self.info.lock() {
            for id in ids {
                info.errors.insert(id, message.clone());
            }
        }
    }

    fn clear_error_with_prefix(&self, config_id: &str, prefix: &str) {
        if let Ok(mut info) = self.info.lock() {
            clear_error_with_prefix_locked(&mut info, config_id, prefix);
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

fn clear_error_with_prefix_locked(info: &mut RuntimeSnapshot, config_id: &str, prefix: &str) {
    if info
        .errors
        .get(config_id)
        .is_some_and(|message| message.starts_with(prefix))
    {
        info.errors.remove(config_id);
    }
}

struct DynamicState {
    providers: HashMap<String, Arc<DriveClient>>,
    providers_by_key: HashMap<String, Arc<DriveClient>>,
    configs: HashMap<String, Config>,
}

/// Caps blocking filesystem work shared by every watcher and scanner in the
/// engine. Watcher hashes also take a `hash` permit; reconciliation scans hash
/// sequentially inside their own blocking task, so worst-case concurrent
/// hashing is `HASH_CONCURRENCY + SCAN_CONCURRENCY`.
struct FsWorkers {
    walk: Arc<Semaphore>,
    hash: Arc<Semaphore>,
    scan: Arc<Semaphore>,
}

impl FsWorkers {
    fn new() -> Self {
        Self {
            walk: Arc::new(Semaphore::new(WALK_CONCURRENCY)),
            hash: Arc::new(Semaphore::new(HASH_CONCURRENCY)),
            scan: Arc::new(Semaphore::new(SCAN_CONCURRENCY)),
        }
    }

    #[cfg(test)]
    fn with_limits(walk: usize, hash: usize, scan: usize) -> Self {
        Self {
            walk: Arc::new(Semaphore::new(walk)),
            hash: Arc::new(Semaphore::new(hash)),
            scan: Arc::new(Semaphore::new(scan)),
        }
    }
}

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Bounded queue between notify's synchronous callback and the async watcher
/// loop. Overflow drops events instead of growing memory or blocking the OS
/// watcher thread; the watcher loop turns overflow into a full reconciliation.
struct BoundedEventQueue {
    sender: mpsc::Sender<notify::Result<Event>>,
    overflowed: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
}

impl BoundedEventQueue {
    fn new(capacity: usize) -> (Self, mpsc::Receiver<notify::Result<Event>>) {
        let (sender, receiver) = mpsc::channel(capacity);
        (
            Self {
                sender,
                overflowed: Arc::new(AtomicBool::new(false)),
                dropped: Arc::new(AtomicU64::new(0)),
            },
            receiver,
        )
    }

    fn send(&self, event: notify::Result<Event>) {
        match self.sender.try_send(event) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.overflowed.store(true, Ordering::Release);
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    fn take_overflow(&self) -> Option<u64> {
        if self.overflowed.swap(false, Ordering::AcqRel) {
            Some(self.dropped.swap(0, Ordering::AcqRel))
        } else {
            None
        }
    }
}

/// Coalesces watcher events per path/folder and bounds the number of pending
/// paths so a mass file burst cannot grow memory without bound.
struct PendingWatcherEvents {
    files: HashMap<PathBuf, Instant>,
    dirs: HashMap<PathBuf, Instant>,
    file_limit: usize,
    dir_limit: usize,
    overflowed: bool,
}

impl PendingWatcherEvents {
    fn new() -> Self {
        Self {
            files: HashMap::new(),
            dirs: HashMap::new(),
            file_limit: WATCH_PENDING_FILE_LIMIT,
            dir_limit: WATCH_PENDING_DIR_LIMIT,
            overflowed: false,
        }
    }

    #[cfg(test)]
    fn with_limits(file_limit: usize, dir_limit: usize) -> Self {
        Self {
            files: HashMap::new(),
            dirs: HashMap::new(),
            file_limit,
            dir_limit,
            overflowed: false,
        }
    }

    fn schedule_file(&mut self, path: PathBuf, deadline: Instant) {
        if !self.files.contains_key(&path) && self.files.len() >= self.file_limit {
            self.overflowed = true;
            return;
        }
        self.files.insert(path, deadline);
    }

    fn schedule_dir(&mut self, path: PathBuf, deadline: Instant) {
        if !self.dirs.contains_key(&path) && self.dirs.len() >= self.dir_limit {
            self.overflowed = true;
            return;
        }
        self.dirs.insert(path, deadline);
    }

    fn remove_path(&mut self, path: &Path) {
        self.files.remove(path);
        self.dirs.remove(path);
    }

    fn take_overflow(&mut self) -> bool {
        std::mem::take(&mut self.overflowed)
    }

    fn take_due_files(&mut self, now: Instant, limit: usize) -> Vec<PathBuf> {
        if limit == 0 {
            return Vec::new();
        }
        let mut due: Vec<(Instant, PathBuf)> = self
            .files
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(path, deadline)| (*deadline, path.clone()))
            .collect();
        due.sort_by(|(a_deadline, a_path), (b_deadline, b_path)| {
            a_deadline.cmp(b_deadline).then_with(|| a_path.cmp(b_path))
        });
        let paths: Vec<PathBuf> = due.into_iter().take(limit).map(|(_, path)| path).collect();
        for path in &paths {
            self.files.remove(path);
        }
        paths
    }

    fn take_due_dirs(&mut self, now: Instant) -> Vec<PathBuf> {
        let mut due: Vec<(Instant, PathBuf)> = self
            .dirs
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(path, deadline)| (*deadline, path.clone()))
            .collect();
        due.sort_by(|(a_deadline, a_path), (b_deadline, b_path)| {
            a_deadline.cmp(b_deadline).then_with(|| a_path.cmp(b_path))
        });
        let paths: Vec<PathBuf> = due.into_iter().map(|(_, path)| path).collect();
        for path in &paths {
            self.dirs.remove(path);
        }
        paths
    }

    fn next_deadline(&self, include_files: bool) -> Option<Instant> {
        let dirs = self.dirs.values().min().copied();
        let files = if include_files {
            self.files.values().min().copied()
        } else {
            None
        };
        match (dirs, files) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(deadline), None) | (None, Some(deadline)) => Some(deadline),
            (None, None) => None,
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty()
    }

    #[cfg(test)]
    fn contains_file(&self, path: &Path) -> bool {
        self.files.contains_key(path)
    }
}

/// Wakes the scanner early when the watcher loses events; repeated requests
/// before the scanner consumes one collapse into a single pending scan.
struct ReconcileSignal {
    pending: AtomicBool,
    notify: Notify,
}

impl ReconcileSignal {
    fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn request(&self) {
        self.pending.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    async fn wait(&self) {
        loop {
            if self.pending.swap(false, Ordering::AcqRel) {
                return;
            }
            self.notify.notified().await;
        }
    }
}

enum WatchWake {
    Cancelled,
    Event(Option<notify::Result<Event>>),
    Task(Result<(), tokio::task::JoinError>),
    Deadline,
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
    fs_workers: Arc<FsWorkers>,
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
                providers_by_key: HashMap::new(),
                configs: HashMap::new(),
            })),
            watchers: AsyncMutex::new(HashMap::new()),
            workers: AsyncMutex::new(None),
            fs_workers: Arc::new(FsWorkers::new()),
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

    pub fn set_steam_lookup_online(&self, enabled: bool) {
        self.steam_games.set_online_lookup(enabled);
    }

    #[cfg(test)]
    pub fn steam_online_lookup_enabled(&self) -> bool {
        self.steam_games.online_lookup_enabled()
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
        let (previous_configs, previous_providers_by_key) = self
            .state
            .read()
            .map(|state| (state.configs.clone(), state.providers_by_key.clone()))
            .unwrap_or_default();
        let previous_auth_ready = self
            .shared
            .info
            .lock()
            .map(|info| info.auth_ready.clone())
            .unwrap_or_default();

        let mut providers: HashMap<String, Arc<DriveClient>> = HashMap::new();
        let mut providers_by_key: HashMap<String, Arc<DriveClient>> = HashMap::new();
        let mut credential_cache: HashMap<
            String,
            Result<Option<crate::credentials::OAuthToken>, String>,
        > = HashMap::new();
        let mut config_scopes: HashMap<String, String> = HashMap::new();
        let mut loaded_ids: HashSet<String> = HashSet::new();
        let mut auth_ready: HashSet<String> = HashSet::new();
        let mut config_errors: Vec<(String, Option<String>)> = Vec::new();
        let mut changed_ids: Vec<String> = Vec::new();
        for cfg in configs {
            let credential_key = crate::credentials::credential_key_for_config(cfg);
            config_scopes.insert(cfg.id.clone(), credential_key.clone());
            let unchanged = previous_configs.get(&cfg.id) == Some(cfg);
            if !unchanged {
                changed_ids.push(cfg.id.clone());
            }
            let mut loaded = false;
            if cfg.enabled {
                match &resolved {
                    Ok(client) => {
                        let loaded_credentials = if let Some(cached) =
                            credential_cache.get(&credential_key)
                        {
                            cached.clone()
                        } else {
                            let loaded = match self.credentials.load_async(&credential_key).await {
                                Ok(token) => Ok(token),
                                Err(err) => Err(format!("load Google Drive credentials: {err}")),
                            };
                            credential_cache.insert(credential_key.clone(), loaded.clone());
                            loaded
                        };
                        match loaded_credentials {
                            Ok(Some(token)) => {
                                let provider = if let Some(existing) =
                                    providers_by_key.get(&credential_key)
                                {
                                    existing.clone()
                                } else if let Some(existing) =
                                    previous_providers_by_key.get(&credential_key)
                                {
                                    match existing.sync_token_from_store().await {
                                        Ok(()) => existing.clone(),
                                        Err(err) => {
                                            tracing::warn!(
                                                error = %err,
                                                "refresh cached Google credentials during reload"
                                            );
                                            Arc::new(
                                                DriveClient::new(
                                                    self.http.clone(),
                                                    client.clone(),
                                                    token,
                                                    credential_key.clone(),
                                                    self.credentials.clone(),
                                                )
                                                .with_store(self.store.clone()),
                                            )
                                        }
                                    }
                                } else {
                                    Arc::new(
                                        DriveClient::new(
                                            self.http.clone(),
                                            client.clone(),
                                            token,
                                            credential_key.clone(),
                                            self.credentials.clone(),
                                        )
                                        .with_store(self.store.clone()),
                                    )
                                };
                                providers_by_key.insert(credential_key, provider.clone());
                                providers.insert(cfg.id.clone(), provider);
                                loaded = true;
                            }
                            Ok(None) => config_errors.push((
                                cfg.id.clone(),
                                Some("Google Drive is not connected".into()),
                            )),
                            Err(message) => {
                                config_errors.push((cfg.id.clone(), Some(message)));
                            }
                        }
                    }
                    Err(err) => config_errors.push((cfg.id.clone(), Some(err.to_string()))),
                }
            }
            if loaded {
                loaded_ids.insert(cfg.id.clone());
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
        self.shared
            .set_config_scopes(config_scopes.clone(), loaded_ids);
        let auth_required = self.shared.auth_required_messages();
        for (config_id, scope) in &config_scopes {
            if let Some(message) = auth_required.get(scope) {
                auth_ready.remove(config_id);
                config_errors.push((config_id.clone(), Some(message.clone())));
            }
        }
        {
            let mut state = self.state.write().unwrap_or_else(|err| err.into_inner());
            *state = DynamicState {
                providers,
                providers_by_key,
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
            let reconcile = Arc::new(ReconcileSignal::new());
            tracing::debug!(config = %cfg.id, generation, "starting watcher runtime");
            let handles = vec![
                spawn_scanner(
                    cfg.clone(),
                    self.store.clone(),
                    self.shared.clone(),
                    cancel.clone(),
                    Arc::clone(&self.fs_workers),
                    Arc::clone(&reconcile),
                    self.steam_games.clone(),
                ),
                spawn_watcher_supervisor(
                    cfg.clone(),
                    self.store.clone(),
                    self.shared.clone(),
                    cancel.clone(),
                    Arc::clone(&self.fs_workers),
                    reconcile,
                    self.steam_games.clone(),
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
        self.shared.mark_connected(config_id);
    }

    pub fn clear_cooldown(&self, config_id: &str) {
        self.shared.clear_cooldown(config_id);
        self.shared.wake.notify_waiters();
    }

    #[cfg(test)]
    fn provider_for_config(&self, config_id: &str) -> Option<Arc<DriveClient>> {
        self.state
            .read()
            .ok()
            .and_then(|state| state.providers.get(config_id).cloned())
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
    workers: Arc<FsWorkers>,
    reconcile: Arc<ReconcileSignal>,
    steam_games: Arc<GameNameResolver>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let permit = tokio::select! {
                _ = cancel.cancelled() => return,
                permit = workers.scan.clone().acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            let cfg = config.clone();
            let st = store.clone();
            let sh = shared.clone();
            let token = cancel.clone();
            let steam = steam_games.clone();
            let scan = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                scan_once_inner(&cfg, &st, &sh, &token, Some(&steam))
            });
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                result = scan => result,
            };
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
                _ = reconcile.wait() => {}
                _ = tokio::time::sleep(SCAN_INTERVAL) => {}
            }
        }
    })
}

#[cfg(test)]
fn scan_once(
    config: &Config,
    store: &UploadStore,
    shared: &Shared,
    cancel: &CancellationToken,
) -> Result<usize> {
    scan_once_inner(config, store, shared, cancel, None)
}

fn scan_once_inner(
    config: &Config,
    store: &UploadStore,
    shared: &Shared,
    cancel: &CancellationToken,
    steam_games: Option<&GameNameResolver>,
) -> Result<usize> {
    let filter = FileFilter::new(config);
    let baseline = store.load_baseline(&config.id).unwrap_or_default();
    let snapshot = store.load_scan_snapshot(&config.id).unwrap_or_default();
    let stop = AtomicBool::new(false);
    let mut updates: Vec<ScanUpdate> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut steam_app_ids: HashSet<u32> = HashSet::new();
    let result = files::walk_files(
        Path::new(&config.local_root),
        &filter,
        &stop,
        |path, rel| {
            if cancel.is_cancelled() {
                stop.store(true, Ordering::Relaxed);
                return;
            }
            seen.insert(rel.clone());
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
            if config.integration == Some(IntegrationKind::Steam)
                && let Some((app_id, _)) = steam::parse_screenshot_path(&rel)
            {
                steam_app_ids.insert(app_id);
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
    if let Some(steam_games) = steam_games {
        for app_id in &steam_app_ids {
            steam_games.prefetch(*app_id);
        }
    }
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
    let mut missing_count = 0usize;
    if result.is_ok() && !cancel.is_cancelled() {
        // Deletion reconciliation is local-only and non-destructive: it never
        // deletes local files or Google Drive files. Only rows accepted by the
        // current file filter are considered, so changing extensions or
        // exclusions cannot mark still-tracked rows as missing.
        let mut missing: Vec<String> = snapshot
            .iter()
            .filter(|(rel, row)| {
                !seen.contains(*rel) && !row.source_missing && filter.matches(rel, false)
            })
            .map(|(rel, _)| rel.clone())
            .collect();
        missing.sort();
        if !missing.is_empty() {
            match store.mark_sources_missing(&config.id, &missing) {
                Ok(changed) => missing_count = changed,
                Err(err) => {
                    tracing::warn!(
                        config = %config.id,
                        files = missing.len(),
                        error = %err,
                        "reconcile removed files"
                    );
                }
            }
        }
    }
    if result.is_ok() {
        tracing::debug!(
            config = %config.id,
            files = count,
            missing = missing_count,
            "reconciliation scan complete"
        );
    }
    result.map(|_| count)
}

fn spawn_watcher_supervisor(
    config: Config,
    store: Arc<UploadStore>,
    shared: Arc<Shared>,
    cancel: CancellationToken,
    workers: Arc<FsWorkers>,
    reconcile: Arc<ReconcileSignal>,
    steam_games: Arc<GameNameResolver>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if cancel.is_cancelled() {
                break;
            }
            shared.set_watcher_active(&config.id, false);
            match watch_root(
                &config,
                &store,
                &shared,
                &cancel,
                &workers,
                &reconcile,
                &steam_games,
            )
            .await
            {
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
    workers: &Arc<FsWorkers>,
    reconcile: &Arc<ReconcileSignal>,
    steam_games: &Arc<GameNameResolver>,
) -> Result<()> {
    let root = files::canonical_root(Path::new(&config.local_root))?;
    let (event_queue, mut rx) = BoundedEventQueue::new(WATCH_EVENT_CAPACITY);
    let event_queue = Arc::new(event_queue);
    let notify_queue = Arc::clone(&event_queue);
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |event| {
        notify_queue.send(event);
    })?;
    watcher.watch(&root, RecursiveMode::Recursive)?;
    shared.set_watcher_active(&config.id, true);
    shared.clear_error_with_prefix(&config.id, "Filesystem watcher");
    shared.clear_error_with_prefix(&config.id, "Filesystem scan failed");
    tracing::debug!(config = %config.id, "watching folder");

    let filter = Arc::new(FileFilter::new(config));
    let mut pending = PendingWatcherEvents::new();
    let mut in_flight = JoinSet::new();
    loop {
        if let Some(dropped) = event_queue.take_overflow() {
            tracing::warn!(
                config = %config.id,
                dropped,
                "watcher event queue overflowed; scheduling full reconciliation"
            );
            reconcile.request();
        }
        if pending.take_overflow() {
            tracing::warn!(
                config = %config.id,
                "watcher pending path limit reached; scheduling full reconciliation"
            );
            reconcile.request();
        }
        let slots = WATCH_VERIFY_CONCURRENCY.saturating_sub(in_flight.len());
        for path in pending.take_due_files(Instant::now(), slots) {
            in_flight.spawn(verify_and_enqueue(
                path,
                root.clone(),
                config.clone(),
                Arc::clone(store),
                Arc::clone(shared),
                cancel.clone(),
                Arc::clone(workers),
                Arc::clone(steam_games),
            ));
        }

        let can_start_file = in_flight.len() < WATCH_VERIFY_CONCURRENCY;
        let next_deadline = pending.next_deadline(can_start_file);
        let sleep = async {
            match next_deadline {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(sleep);
        let wake = tokio::select! {
            _ = cancel.cancelled() => WatchWake::Cancelled,
            event = rx.recv() => WatchWake::Event(event),
            Some(result) = in_flight.join_next(), if !in_flight.is_empty() => WatchWake::Task(result),
            _ = &mut sleep => WatchWake::Deadline,
        };
        match wake {
            WatchWake::Cancelled => {
                shared.set_watcher_active(&config.id, false);
                return Ok(());
            }
            WatchWake::Event(event) => match event {
                Some(Ok(event)) => {
                    handle_notify_event(event, &root, &filter, &mut watcher, &mut pending)
                }
                Some(Err(err)) => return Err(anyhow::anyhow!("filesystem watcher error: {err}")),
                None => return Err(anyhow::anyhow!("filesystem watcher channel closed")),
            },
            WatchWake::Task(result) => {
                if let Err(err) = result
                    && !err.is_cancelled()
                {
                    tracing::warn!(
                        config = %config.id,
                        error = %err,
                        "watcher file verification task failed"
                    );
                }
            }
            WatchWake::Deadline => {
                let due_dirs = pending.take_due_dirs(Instant::now());
                for directory in due_dirs {
                    if cancel.is_cancelled() {
                        shared.set_watcher_active(&config.id, false);
                        return Ok(());
                    }
                    let collected = collect_directory_files(
                        &root,
                        directory,
                        Arc::clone(&filter),
                        Arc::clone(workers),
                        cancel,
                    )
                    .await;
                    for (file, _) in collected {
                        if cancel.is_cancelled() {
                            shared.set_watcher_active(&config.id, false);
                            return Ok(());
                        }
                        pending.schedule_file(file, Instant::now());
                    }
                }
            }
        }
    }
}

async fn collect_directory_files(
    root: &Path,
    directory: PathBuf,
    filter: Arc<FileFilter>,
    workers: Arc<FsWorkers>,
    cancel: &CancellationToken,
) -> Vec<(PathBuf, String)> {
    let permit = tokio::select! {
        _ = cancel.cancelled() => return Vec::new(),
        permit = workers.walk.clone().acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => return Vec::new(),
        },
    };
    if cancel.is_cancelled() {
        return Vec::new();
    }
    let root = root.to_path_buf();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_guard = StopOnDrop(stop.clone());
    let task_stop = stop.clone();
    let collect = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        files::collect_files(&root, &directory, &filter, &task_stop)
    });
    let collected = tokio::select! {
        _ = cancel.cancelled() => Vec::new(),
        result = collect => result.unwrap_or_default(),
    };
    drop(stop_guard);
    collected
}

fn handle_notify_event(
    event: Event,
    root: &Path,
    filter: &FileFilter,
    watcher: &mut RecommendedWatcher,
    pending: &mut PendingWatcherEvents,
) {
    let deadline = Instant::now() + DEBOUNCE;
    for path in event.paths {
        // Never follow links: a symlink inside the watched folder must not
        // resolve to a file or directory outside the root.
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                if path != root && files::safe_relative_path(root, &path).is_none() {
                    pending.remove_path(&path);
                    continue;
                }
                // Recursive watches usually add new directories automatically.
                // Explicitly adding is harmless if already present and repairs
                // backends that require it. Directory contents are collected
                // after the debounce on a bounded blocking worker.
                let _ = watcher.watch(&path, RecursiveMode::Recursive);
                pending.schedule_dir(path, deadline);
            }
            Ok(meta) if meta.is_file() => {
                if files::safe_relative_path(root, &path)
                    .is_some_and(|rel| filter.matches(&rel, false))
                {
                    pending.schedule_file(path, deadline);
                }
            }
            _ => {
                pending.remove_path(&path);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn verify_and_enqueue(
    path: PathBuf,
    root: PathBuf,
    config: Config,
    store: Arc<UploadStore>,
    shared: Arc<Shared>,
    cancel: CancellationToken,
    workers: Arc<FsWorkers>,
    steam_games: Arc<GameNameResolver>,
) {
    let Some(relative) = files::safe_relative_path(&root, &path) else {
        return;
    };
    let filter = FileFilter::new(&config);
    if !filter.matches(&relative, false) {
        return;
    }
    // Reject symlinks (and other non-regular paths) before waiting or hashing.
    // `symlink_metadata().is_file()` is false for symlinks, so a link pointing
    // outside the watched root can never be hashed or queued.
    let Ok(initial) = tokio::fs::symlink_metadata(&path).await else {
        return;
    };
    if !initial.is_file() {
        return;
    }
    if config.integration == Some(IntegrationKind::Steam)
        && let Some((app_id, _)) = steam::parse_screenshot_path(&relative)
    {
        steam_games.prefetch(app_id);
    }
    tokio::select! {
        _ = cancel.cancelled() => return,
        _ = tokio::time::sleep(STABILITY_WAIT) => {}
    }
    let Ok(first) = tokio::fs::symlink_metadata(&path).await else {
        return;
    };
    if !first.is_file() {
        return;
    }
    tokio::select! {
        _ = cancel.cancelled() => return,
        _ = tokio::time::sleep(STABILITY_WAIT) => {}
    }
    let Ok(second) = tokio::fs::symlink_metadata(&path).await else {
        return;
    };
    if !second.is_file()
        || second.len() != first.len()
        || second.modified().ok() != first.modified().ok()
    {
        return;
    }
    let hash_permit = tokio::select! {
        _ = cancel.cancelled() => return,
        permit = workers.hash.clone().acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => return,
        },
    };
    if cancel.is_cancelled() {
        return;
    }
    let hash_path = path.clone();
    let hash_cancel = cancel.clone();
    let hashing = tokio::task::spawn_blocking(move || {
        // Keep the permit with the blocking work so cancelling a waiter still
        // bounds concurrent hashing while the file read finishes.
        let _permit = hash_permit;
        if hash_cancel.is_cancelled() {
            return None;
        }
        files::hash_file(&hash_path).ok()
    });
    let hashes = tokio::select! {
        _ = cancel.cancelled() => return,
        result = hashing => match result {
            Ok(Some(hashes)) => hashes,
            _ => return,
        },
    };
    let Ok(third) = tokio::fs::symlink_metadata(&path).await else {
        return;
    };
    if !third.is_file()
        || third.len() != second.len()
        || third.modified().ok() != second.modified().ok()
    {
        return;
    }
    if cancel.is_cancelled() {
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
    let total_size = match tokio::fs::symlink_metadata(&local_path).await {
        Ok(meta) if meta.is_file() => meta.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let _ = store.mark_canceled_missing_source(job, crate::store::SOURCE_MISSING_MESSAGE);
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
            // Local manifest/cache names resolve immediately; an online Store
            // lookup is bounded per AppID so a slow network call cannot hold up
            // upload start. The lookup continues in the background for later
            // uploads and Gallery display; this job keeps its chosen folder.
            let game_name = steam_games.resolve_for_upload(app_id).await;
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
                if let Some(account_id) = &config.account_id
                    && let Err(err) = store.mark_account_connected(account_id)
                {
                    tracing::warn!(
                        error = %err,
                        "reset Google account authentication status after upload"
                    );
                }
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
            shared.set_auth_required(&job.config_id, format!("{AUTH_REQUIRED_PREFIX} {message}"));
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
            shared.set_scope_error(&job.config_id, message.clone());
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
            shared.set_scope_error(&job.config_id, message.clone());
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
            shared.set_scope_error(&job.config_id, message.clone());
            tracing::warn!(path = %job.relative_path, error = %message, "Google Drive configuration error");
            false
        }
        Err(DriveError::Blocked(message)) => {
            let delay = ChronoDuration::hours(1);
            let next = Utc::now() + delay;
            let _ = store.mark_retry(job, &message, next);
            // Folder permission and structure errors are source-specific and
            // must not stop sibling folders on the same Google account.
            shared.set_source_cooldown(&job.config_id, chrono_to_std(delay));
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
    for prefix in DRIVE_ERROR_PREFIXES {
        shared.clear_error_with_prefix(config_id, prefix);
    }
    for sibling in shared.scope_config_ids(config_id) {
        if sibling == config_id {
            continue;
        }
        for prefix in ACCOUNT_ERROR_PREFIXES {
            shared.clear_error_with_prefix(&sibling, prefix);
        }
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

    #[test]
    fn shared_account_breaker_blocks_siblings_and_reconnect_restores_loaded_configs() {
        let shared = Shared::new();
        let scope = "account:perm-1";
        let mut scopes = HashMap::new();
        scopes.insert("a".to_owned(), scope.to_owned());
        scopes.insert("b".to_owned(), scope.to_owned());
        scopes.insert("c".to_owned(), "cfg-c".to_owned());
        let loaded = ["a", "b", "c"]
            .into_iter()
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        shared.set_config_scopes(scopes, loaded);
        {
            let mut info = shared.info.lock().unwrap();
            for id in ["a", "b", "c"] {
                info.auth_ready.insert(id.to_owned());
            }
        }
        assert_eq!(shared.claimable_config_ids(), vec!["a", "b", "c"]);

        shared.set_cooldown("a", Duration::from_secs(60));
        assert_eq!(shared.claimable_config_ids(), vec!["c"]);
        // Clearing the cooldown through any sibling clears the account scope.
        shared.clear_cooldown("b");
        assert_eq!(shared.claimable_config_ids(), vec!["a", "b", "c"]);

        shared.set_auth_required("a", format!("{AUTH_REQUIRED_PREFIX} revoked"));
        assert_eq!(shared.claimable_config_ids(), vec!["c"]);
        {
            let info = shared.info.lock().unwrap();
            assert!(!info.auth_ready.contains("a"));
            assert!(!info.auth_ready.contains("b"));
            assert!(info.auth_ready.contains("c"));
            assert_eq!(
                info.errors.get("a").map(String::as_str),
                Some("Google Drive needs to be reconnected: revoked")
            );
            assert_eq!(
                info.errors.get("b").map(String::as_str),
                Some("Google Drive needs to be reconnected: revoked")
            );
        }

        shared.mark_connected("a");
        assert_eq!(shared.claimable_config_ids(), vec!["a", "b", "c"]);
        {
            let info = shared.info.lock().unwrap();
            assert!(info.auth_ready.contains("a"));
            assert!(info.auth_ready.contains("b"));
            assert!(!info.errors.contains_key("a"));
            assert!(!info.errors.contains_key("b"));
        }

        // Source-scoped folder blocks only stop the affected folder.
        shared.set_source_cooldown("a", Duration::from_secs(60));
        assert_eq!(shared.claimable_config_ids(), vec!["b", "c"]);
        shared.clear_cooldown("a");
        assert_eq!(shared.claimable_config_ids(), vec!["a", "b", "c"]);
    }

    #[test]
    fn steam_online_lookup_defaults_off_and_toggles_resolver_gate() {
        let state = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(state.path().join("uploads.db")).unwrap());
        let credentials = Arc::new(CredentialStore::new(state.path().join("tokens")).unwrap());
        let engine = Engine::new(
            store,
            credentials,
            Client::new(),
            state.path().join("steam_games.json"),
        );
        assert!(!engine.steam_online_lookup_enabled());
        engine.set_steam_lookup_online(true);
        assert!(engine.steam_online_lookup_enabled());
        engine.set_steam_lookup_online(false);
        assert!(!engine.steam_online_lookup_enabled());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reload_shares_drive_runtime_per_account_and_sees_token_updates() {
        let root_a = tempdir().unwrap();
        let root_b = tempdir().unwrap();
        let root_c = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(state.path().join("uploads.db")).unwrap());
        let credentials = Arc::new(CredentialStore::new(state.path().join("tokens")).unwrap());
        let now = Utc::now();
        let token = |access: &str| crate::credentials::OAuthToken {
            access_token: access.into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: now + ChronoDuration::hours(1),
        };
        let account_key = crate::credentials::account_credential_key("perm-1");
        credentials
            .save(&account_key, &token("account-access"))
            .unwrap();
        credentials.save("c", &token("legacy-access")).unwrap();
        let make_config = |id: &str, root: &Path, account_id: Option<&str>| Config {
            id: id.into(),
            name: id.into(),
            local_root: root.to_string_lossy().into_owned(),
            provider: crate::config::PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: "Screenshots".into(),
            enabled: true,
            include_extensions: vec![".png".into()],
            exclude_patterns: vec![],
            account_id: account_id.map(str::to_owned),
            include_existing: true,
            created_at: now,
            updated_at: now,
            integration: None,
        };
        let config_a = make_config("a", root_a.path(), Some("perm-1"));
        let config_b = make_config("b", root_b.path(), Some("perm-1"));
        let config_c = make_config("c", root_c.path(), None);
        let engine = Engine::new(
            store,
            credentials.clone(),
            Client::new(),
            state.path().join("steam_games.json"),
        );
        let configs = vec![config_a, config_b, config_c];
        let oauth = GoogleOAuth {
            client_id: "client-id".into(),
            client_secret: "client-secret".into(),
        };
        engine.reload(&configs, &oauth).await.unwrap();
        let provider_a = engine.provider_for_config("a").unwrap();
        let provider_b = engine.provider_for_config("b").unwrap();
        let provider_c = engine.provider_for_config("c").unwrap();
        assert!(Arc::ptr_eq(&provider_a, &provider_b));
        assert!(!Arc::ptr_eq(&provider_a, &provider_c));
        assert_eq!(
            provider_a.cached_token_for_test().await.access_token,
            "account-access"
        );

        credentials
            .save(&account_key, &token("refreshed-access"))
            .unwrap();
        engine.reload(&configs, &oauth).await.unwrap();
        let reloaded_a = engine.provider_for_config("a").unwrap();
        let reloaded_b = engine.provider_for_config("b").unwrap();
        assert!(Arc::ptr_eq(&provider_a, &reloaded_a));
        assert!(Arc::ptr_eq(&reloaded_a, &reloaded_b));
        assert_eq!(
            reloaded_a.cached_token_for_test().await.access_token,
            "refreshed-access"
        );
        engine.shutdown().await;
    }

    fn spawn_http_mock<F>(handler: F) -> (String, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        tokio::spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 8192];
                    let Ok(read) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    let request = String::from_utf8_lossy(&buffer[..read]);
                    let mut parts = request.lines().next().unwrap_or("").split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let target = parts.next().unwrap_or("").to_owned();
                    recorded.lock().unwrap().push(format!("{method} {target}"));
                    let (status, body) = handler(&method, &target);
                    let response = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{address}"), requests)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn process_job_updates_account_auth_status_and_blocks_siblings() {
        use crate::credentials::{OAuthToken, account_credential_key};
        use crate::oauth_config::ResolvedClient;
        use crate::store::AccountRecord;
        use std::sync::atomic::AtomicBool;

        let fail_token = Arc::new(AtomicBool::new(false));
        let fail_token_flag = Arc::clone(&fail_token);
        let (base, _) = spawn_http_mock(move |method, target| {
            if method == "POST" && target == "/token" {
                if fail_token_flag.load(Ordering::SeqCst) {
                    return (
                        400,
                        r#"{"error":"invalid_grant","error_description":"revoked"}"#.into(),
                    );
                }
                return (
                    200,
                    r#"{"access_token":"new-access","expires_in":3600}"#.into(),
                );
            }
            if method == "GET" && target.starts_with("/drive/v3/files/folder-1") {
                return (
                    200,
                    r#"{"id":"folder-1","mimeType":"application/vnd.google-apps.folder","trashed":false}"#.into(),
                );
            }
            if method == "GET" && target.contains("files/generateIds") {
                return (200, r#"{"ids":["file-1"]}"#.into());
            }
            if method == "GET" && target.starts_with("/drive/v3/files?") {
                return (200, r#"{"files":[]}"#.into());
            }
            if method == "POST" && target.starts_with("/upload/drive/v3/files") {
                return (
                    200,
                    r#"{"id":"file-1","size":"5","md5Checksum":"5d41402abc4b2a76b9719d911017c592","mimeType":"image/png"}"#.into(),
                );
            }
            (404, r#"{"error":{"message":"not found"}}"#.into())
        });
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(state.path().join("uploads.db")).unwrap());
        let credentials = Arc::new(CredentialStore::new(state.path().join("tokens")).unwrap());
        let account_id = "perm-1";
        let key = account_credential_key(account_id);
        store
            .upsert_account(&AccountRecord {
                permission_id: account_id.into(),
                email: "ada@example.com".into(),
                display_name: "Ada".into(),
                auth_status: "auth_required".into(),
                storage_limit: None,
                storage_usage: None,
            })
            .unwrap();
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
            account_id: Some(account_id.into()),
            include_existing: true,
            created_at: now,
            updated_at: now,
            integration: None,
        };
        store
            .folder_cache_put(&key, "root", "Screenshots", "folder-1")
            .unwrap();
        let file = root.path().join("shot.png");
        std::fs::write(&file, b"hello").unwrap();
        store
            .enqueue(
                "cfg",
                &file.to_string_lossy(),
                "shot.png",
                "fp",
                "5d41402abc4b2a76b9719d911017c592",
                account_id,
                "Screenshots",
            )
            .unwrap();
        let job = store
            .claim_next(&["cfg".into()], Utc::now())
            .unwrap()
            .unwrap();
        let oauth = ResolvedClient {
            client_id: "client-id".into(),
            client_secret: "client-secret".into(),
            source: "test",
        };
        let token = OAuthToken {
            access_token: "access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: Utc::now() + ChronoDuration::hours(1),
        };
        let provider = DriveClient::new(
            Client::new(),
            oauth.clone(),
            token,
            key.clone(),
            credentials.clone(),
        )
        .with_store(store.clone())
        .with_endpoints(
            format!("{base}/drive/v3"),
            format!("{base}/upload/drive/v3"),
            format!("{base}/token"),
        );
        let steam = GameNameResolver::new(Client::new(), state.path().join("steam.json"));
        let shared = Arc::new(Shared::new());
        let mut scopes = HashMap::new();
        scopes.insert("cfg".to_owned(), key.clone());
        scopes.insert("sib".to_owned(), key.clone());
        shared.set_config_scopes(
            scopes,
            ["cfg", "sib"].into_iter().map(str::to_owned).collect(),
        );
        {
            let mut info = shared.info.lock().unwrap();
            info.auth_ready.insert("cfg".into());
            info.auth_ready.insert("sib".into());
        }
        let cancel = CancellationToken::new();
        assert!(!process_job(&store, &provider, &config, &shared, &cancel, &steam, &job).await);
        assert_eq!(store.stats("cfg").unwrap().uploaded, 1);
        assert_eq!(
            store.list_accounts().unwrap()[0].auth_status,
            "connected",
            "successful upload resets auth_required"
        );

        // Revoked refresh token marks the account and blocks sibling sources.
        fail_token.store(true, Ordering::SeqCst);
        let file_two = root.path().join("two.png");
        std::fs::write(&file_two, b"hello").unwrap();
        store
            .enqueue(
                "cfg",
                &file_two.to_string_lossy(),
                "two.png",
                "fp2",
                "5d41402abc4b2a76b9719d911017c592",
                account_id,
                "Screenshots",
            )
            .unwrap();
        let job_two = store
            .claim_next(&["cfg".into()], Utc::now())
            .unwrap()
            .unwrap();
        let expired = OAuthToken {
            access_token: "old-access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: chrono::DateTime::UNIX_EPOCH,
        };
        let provider_two = DriveClient::new(Client::new(), oauth, expired, key, credentials)
            .with_store(store.clone())
            .with_endpoints(
                format!("{base}/drive/v3"),
                format!("{base}/upload/drive/v3"),
                format!("{base}/token"),
            );
        shared.set_config_scopes(
            {
                let mut scopes = HashMap::new();
                scopes.insert("cfg".to_owned(), account_credential_key(account_id));
                scopes.insert("sib".to_owned(), account_credential_key(account_id));
                scopes
            },
            ["cfg", "sib"].into_iter().map(str::to_owned).collect(),
        );
        {
            let mut info = shared.info.lock().unwrap();
            info.auth_ready.insert("cfg".into());
            info.auth_ready.insert("sib".into());
        }
        assert!(
            !process_job(
                &store,
                &provider_two,
                &config,
                &shared,
                &cancel,
                &steam,
                &job_two
            )
            .await
        );
        assert_eq!(
            store.list_accounts().unwrap()[0].auth_status,
            "auth_required"
        );
        assert!(shared.claimable_config_ids().is_empty());
        {
            let info = shared.info.lock().unwrap();
            assert!(!info.auth_ready.contains("cfg"));
            assert!(!info.auth_ready.contains("sib"));
            assert!(
                info.errors
                    .get("sib")
                    .is_some_and(|message| message.starts_with(AUTH_REQUIRED_PREFIX))
            );
        }
        shared.mark_connected("sib");
        assert_eq!(shared.claimable_config_ids(), vec!["cfg", "sib"]);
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

    #[test]
    fn scan_reconciles_deleted_sources_and_reused_paths() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = UploadStore::open(state.path().join("uploads.db")).unwrap();
        let file = root.path().join("shot.png");
        let old = SystemTime::now() - Duration::from_secs(10);
        std::fs::write(&file, b"original").unwrap();
        set_modified(&file, old);
        let original_metadata = fs::metadata(&file).unwrap();
        let original_mtime = files::modified_ns(&original_metadata);

        let config = scan_test_config(root.path());
        let shared = Shared::new();
        let cancel = CancellationToken::new();

        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 1);
        let job = store
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        store.mark_success(&job, "remote-shot").unwrap();
        assert_eq!(store.gallery_records(10).unwrap().len(), 1);

        // Deleting the uploaded file marks it missing but preserves the row
        // and its Drive file identity while hiding it from the Gallery.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 0);
        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        assert!(snapshot["shot.png"].source_missing);
        assert_eq!(snapshot["shot.png"].state, "uploaded");
        assert!(store.gallery_records(10).unwrap().is_empty());
        assert_eq!(
            store.gallery_target(job.id).unwrap().unwrap().1,
            "remote-shot"
        );

        // Recreating identical content with the same size and mtime must still
        // be processed because the row is flagged source_missing.
        std::fs::write(&file, b"original").unwrap();
        set_modified(&file, old);
        let metadata = fs::metadata(&file).unwrap();
        assert_eq!(original_metadata.len(), metadata.len());
        assert_eq!(original_mtime, files::modified_ns(&metadata));
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 1);
        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        assert!(!snapshot["shot.png"].source_missing);
        assert_eq!(snapshot["shot.png"].state, "uploaded");
        assert_eq!(store.gallery_records(10).unwrap().len(), 1);
        assert_eq!(
            store.gallery_target(job.id).unwrap().unwrap().1,
            "remote-shot"
        );
        assert!(
            store
                .claim_next(std::slice::from_ref(&config.id), Utc::now())
                .unwrap()
                .is_none()
        );

        // Delete again, then reuse the path with different content of the same
        // size and mtime. It must queue as a new upload and drop the old Drive
        // ID instead of overwriting the previous remote file.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 0);
        assert!(store.load_scan_snapshot("cfg").unwrap()["shot.png"].source_missing);
        std::fs::write(&file, b"modified").unwrap();
        set_modified(&file, old);
        let changed_metadata = fs::metadata(&file).unwrap();
        assert_eq!(changed_metadata.len(), metadata.len());
        assert_eq!(files::modified_ns(&changed_metadata), original_mtime);
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 1);
        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        assert!(!snapshot["shot.png"].source_missing);
        assert_eq!(snapshot["shot.png"].state, "queued");
        assert!(store.gallery_target(job.id).unwrap().unwrap().1.is_empty());
        let next = store
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        assert_ne!(next.fingerprint, job.fingerprint);
        assert!(next.remote_file_id.is_empty());
    }

    #[test]
    fn scan_cancels_deleted_pending_rows_and_leaves_uploading_rows() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = UploadStore::open(state.path().join("uploads.db")).unwrap();
        let config = scan_test_config(root.path());
        let shared = Shared::new();
        let cancel = CancellationToken::new();

        for name in ["retry.png", "uploading.png", "queued.png"] {
            std::fs::write(root.path().join(name), b"image").unwrap();
        }
        let enqueue = |relative_path: &str, fingerprint: &str| {
            store
                .enqueue(
                    "cfg",
                    &root.path().join(relative_path).to_string_lossy(),
                    relative_path,
                    fingerprint,
                    "md5",
                    "",
                    "Screenshots",
                )
                .unwrap();
        };

        enqueue("retry.png", "fp-retry");
        let retry = store
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        store
            .mark_retry(&retry, "offline", Utc::now() + ChronoDuration::hours(1))
            .unwrap();
        enqueue("uploading.png", "fp-uploading");
        let uploading = store
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        enqueue("queued.png", "fp-queued");

        for name in ["retry.png", "uploading.png", "queued.png"] {
            std::fs::remove_file(root.path().join(name)).unwrap();
        }
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 0);

        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        assert!(snapshot["retry.png"].source_missing);
        assert_eq!(snapshot["retry.png"].state, "canceled");
        assert!(snapshot["queued.png"].source_missing);
        assert_eq!(snapshot["queued.png"].state, "canceled");
        assert!(!snapshot["uploading.png"].source_missing);
        assert_eq!(snapshot["uploading.png"].state, "uploading");

        let activity = store.recent_activity(10).unwrap();
        let error_for = |relative_path: &str| {
            activity
                .iter()
                .find(|record| record.relative_path == relative_path)
                .and_then(|record| record.last_error.clone())
        };
        assert_eq!(
            error_for("queued.png").as_deref(),
            Some(crate::store::SOURCE_MISSING_MESSAGE)
        );
        assert_eq!(
            error_for("retry.png").as_deref(),
            Some(crate::store::SOURCE_MISSING_MESSAGE)
        );
        assert_eq!(error_for("uploading.png"), None);
        assert!(store.mark_success(&uploading, "remote").unwrap());
    }

    #[test]
    fn scan_does_not_mark_filtered_out_rows_missing() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = UploadStore::open(state.path().join("uploads.db")).unwrap();
        let mut config = scan_test_config(root.path());
        config.include_extensions = vec![".png".into()];
        config.exclude_patterns = vec!["private/*".into()];
        let shared = Shared::new();
        let cancel = CancellationToken::new();

        for relative_path in ["private/shot.png", "ignored.jpg"] {
            store
                .enqueue(
                    "cfg",
                    &root.path().join(relative_path).to_string_lossy(),
                    relative_path,
                    "fp",
                    "md5",
                    "",
                    "Screenshots",
                )
                .unwrap();
        }
        assert_eq!(scan_once(&config, &store, &shared, &cancel).unwrap(), 0);
        let snapshot = store.load_scan_snapshot("cfg").unwrap();
        assert!(!snapshot["private/shot.png"].source_missing);
        assert!(!snapshot["ignored.jpg"].source_missing);
        assert_eq!(snapshot.len(), 2);
    }

    fn create_symlink(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            if target.is_dir() {
                std::os::windows::fs::symlink_dir(target, link).is_ok()
            } else {
                std::os::windows::fs::symlink_file(target, link).is_ok()
            }
        }
    }

    #[test]
    fn watcher_rejects_symlink_file_and_directory_events() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let canonical_root = files::canonical_root(root.path()).unwrap();
        let outside_file = outside.path().join("secret.png");
        std::fs::write(&outside_file, b"secret").unwrap();
        let file_link = canonical_root.join("link.png");
        let has_file_link = create_symlink(&outside_file, &file_link);
        let outside_dir = outside.path().join("dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("nested.png"), b"secret").unwrap();
        let dir_link = canonical_root.join("linked");
        let has_dir_link = create_symlink(&outside_dir, &dir_link);
        if !has_file_link && !has_dir_link {
            return;
        }

        let config = scan_test_config(root.path());
        let filter = FileFilter::new(&config);
        let mut watcher = notify::recommended_watcher(|_| {}).unwrap();
        let mut pending = PendingWatcherEvents::new();
        if has_file_link {
            let event = Event {
                kind: notify::EventKind::Create(notify::event::CreateKind::File),
                paths: vec![file_link],
                attrs: Default::default(),
            };
            handle_notify_event(event, &canonical_root, &filter, &mut watcher, &mut pending);
            assert!(pending.is_empty());
        }
        if has_dir_link {
            let event = Event {
                kind: notify::EventKind::Create(notify::event::CreateKind::Folder),
                paths: vec![dir_link.clone()],
                attrs: Default::default(),
            };
            handle_notify_event(event, &canonical_root, &filter, &mut watcher, &mut pending);
            assert!(pending.is_empty());

            // A file reached through an intermediate symlinked directory is
            // also rejected even though symlink_metadata on the leaf sees a
            // regular file.
            let escaped = dir_link.join("nested.png");
            assert!(escaped.is_file());
            let event = Event {
                kind: notify::EventKind::Create(notify::event::CreateKind::File),
                paths: vec![escaped],
                attrs: Default::default(),
            };
            handle_notify_event(event, &canonical_root, &filter, &mut watcher, &mut pending);
            assert!(pending.is_empty());
        }

        let real = canonical_root.join("real.png");
        std::fs::write(&real, b"real").unwrap();
        let event = Event {
            kind: notify::EventKind::Create(notify::event::CreateKind::File),
            paths: vec![real.clone()],
            attrs: Default::default(),
        };
        handle_notify_event(event, &canonical_root, &filter, &mut watcher, &mut pending);
        assert!(pending.contains_file(&real));
        assert_eq!(pending.files.len(), 1);
    }

    #[tokio::test]
    async fn verify_and_enqueue_rejects_symlink_files() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let canonical_root = files::canonical_root(root.path()).unwrap();
        let outside_file = outside.path().join("secret.png");
        std::fs::write(&outside_file, b"secret").unwrap();
        let link = canonical_root.join("link.png");
        if !create_symlink(&outside_file, &link) {
            return;
        }
        let state = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(state.path().join("uploads.db")).unwrap());
        let shared = Arc::new(Shared::new());
        let config = scan_test_config(root.path());
        let workers = Arc::new(FsWorkers::new());
        let steam = Arc::new(GameNameResolver::new(
            Client::new(),
            state.path().join("steam.json"),
        ));
        verify_and_enqueue(
            link,
            canonical_root.clone(),
            config.clone(),
            store.clone(),
            shared.clone(),
            CancellationToken::new(),
            Arc::clone(&workers),
            Arc::clone(&steam),
        )
        .await;
        assert_eq!(store.stats("cfg").unwrap().queued, 0);
        assert!(store.load_scan_snapshot("cfg").unwrap().is_empty());

        let outside_dir = outside.path().join("dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("nested.png"), b"secret").unwrap();
        let dir_link = canonical_root.join("linked");
        if create_symlink(&outside_dir, &dir_link) {
            verify_and_enqueue(
                dir_link.join("nested.png"),
                canonical_root,
                config,
                store.clone(),
                shared,
                CancellationToken::new(),
                workers,
                steam,
            )
            .await;
            assert_eq!(store.stats("cfg").unwrap().queued, 0);
            assert!(store.load_scan_snapshot("cfg").unwrap().is_empty());
        }
    }

    fn test_event(path: &str) -> Event {
        Event {
            kind: notify::EventKind::Create(notify::event::CreateKind::File),
            paths: vec![PathBuf::from(path)],
            attrs: Default::default(),
        }
    }

    #[test]
    fn bounded_watcher_queue_drops_and_reports_overflow() {
        let (queue, mut rx) = BoundedEventQueue::new(2);
        for index in 0..3 {
            queue.send(Ok(test_event(&format!("{index}.png"))));
        }
        assert_eq!(queue.take_overflow(), Some(1));
        assert_eq!(queue.take_overflow(), None);

        let mut queued = Vec::new();
        while let Ok(Ok(event)) = rx.try_recv() {
            queued.push(event.paths[0].clone());
        }
        assert_eq!(
            queued,
            vec![PathBuf::from("0.png"), PathBuf::from("1.png")],
            "queued events stay available while the overflowed event is dropped"
        );
    }

    #[test]
    fn pending_watcher_events_coalesce_paths_and_report_overflow() {
        let mut pending = PendingWatcherEvents::with_limits(2, 1);
        let start = Instant::now();
        let first = start + Duration::from_millis(100);
        let second = start + Duration::from_millis(200);

        pending.schedule_file(PathBuf::from("a.png"), first);
        pending.schedule_file(PathBuf::from("a.png"), second);
        assert_eq!(pending.files.len(), 1);
        assert_eq!(pending.files[Path::new("a.png")], second);

        pending.schedule_file(PathBuf::from("b.png"), first);
        pending.schedule_file(PathBuf::from("c.png"), first);
        assert!(!pending.files.contains_key(Path::new("c.png")));
        assert!(pending.take_overflow());
        assert!(!pending.take_overflow());

        assert_eq!(
            pending.take_due_files(first, 1),
            vec![PathBuf::from("b.png")]
        );
        assert!(pending.take_due_files(first, 1).is_empty());
        assert_eq!(
            pending.take_due_files(second, 8),
            vec![PathBuf::from("a.png")]
        );
        assert!(pending.files.is_empty());

        pending.schedule_dir(PathBuf::from("dir"), first);
        pending.schedule_dir(PathBuf::from("dir"), second);
        assert_eq!(pending.dirs.len(), 1);
        assert_eq!(pending.dirs[Path::new("dir")], second);
        pending.schedule_dir(PathBuf::from("other"), first);
        assert!(pending.take_overflow());
        assert!(pending.take_due_dirs(first).is_empty());
        assert_eq!(pending.take_due_dirs(second), vec![PathBuf::from("dir")]);
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn reconcile_signal_coalesces_pending_requests() {
        let signal = ReconcileSignal::new();
        signal.request();
        signal.request();
        tokio::time::timeout(Duration::from_millis(100), signal.wait())
            .await
            .expect("pending reconciliation should wake immediately");
        assert!(!signal.pending.load(Ordering::Acquire));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), signal.wait())
                .await
                .is_err(),
            "consumed request should not wake twice"
        );
        signal.request();
        tokio::time::timeout(Duration::from_millis(100), signal.wait())
            .await
            .expect("new request should wake scanner");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fs_workers_bound_hash_concurrency() {
        let workers = Arc::new(FsWorkers::with_limits(1, 2, 1));
        let active = Arc::new(AtomicU64::new(0));
        let peak = Arc::new(AtomicU64::new(0));
        let completed = Arc::new(AtomicU64::new(0));
        let mut tasks = JoinSet::new();
        for _ in 0..12 {
            let workers = Arc::clone(&workers);
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let completed = Arc::clone(&completed);
            tasks.spawn(async move {
                let _permit = workers.hash.clone().acquire_owned().await.unwrap();
                let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                peak.fetch_max(current, Ordering::AcqRel);
                tokio::time::sleep(Duration::from_millis(20)).await;
                active.fetch_sub(1, Ordering::AcqRel);
                completed.fetch_add(1, Ordering::Relaxed);
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        assert_eq!(completed.load(Ordering::Relaxed), 12);
        assert_eq!(peak.load(Ordering::Acquire), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn process_job_starts_upload_before_slow_steam_store_lookup() {
        use crate::credentials::{OAuthToken, account_credential_key};
        use crate::oauth_config::ResolvedClient;
        use std::io::{Read, Write};
        use std::sync::mpsc;

        let app_id = 3_999_999_997u32;
        let (base, requests) = spawn_http_mock(|method, target| {
            if method == "GET" && target.contains("files/generateIds") {
                return (200, r#"{"ids":["file-1"]}"#.into());
            }
            if method == "POST" && target.starts_with("/upload/drive/v3/files") {
                return (
                    200,
                    r#"{"id":"file-1","size":"5","md5Checksum":"5d41402abc4b2a76b9719d911017c592","mimeType":"image/png"}"#.into(),
                );
            }
            (404, r#"{"error":{"message":"not found"}}"#.into())
        });
        let store_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let store_address = store_listener.local_addr().unwrap();
        let (started_sender, started_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel::<()>();
        let store_server = std::thread::spawn(move || {
            let (mut stream, _) = store_listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            started_sender.send(()).unwrap();
            let _ = release_receiver.recv_timeout(Duration::from_secs(5));
            let body =
                format!(r#"{{"{app_id}":{{"success":true,"data":{{"name":"Slow Steam Game"}}}}}}"#);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });

        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(state.path().join("uploads.db")).unwrap());
        let credentials = Arc::new(CredentialStore::new(state.path().join("tokens")).unwrap());
        let account_id = "perm-1";
        let key = account_credential_key(account_id);
        let now = Utc::now();
        let config = Config {
            id: "steam-1".into(),
            name: "Steam".into(),
            local_root: root.path().to_string_lossy().into_owned(),
            provider: crate::config::PROVIDER_GOOGLE_DRIVE.into(),
            remote_root: "Screenshots".into(),
            enabled: true,
            include_extensions: vec![".png".into()],
            exclude_patterns: vec![],
            account_id: Some(account_id.into()),
            include_existing: true,
            created_at: now,
            updated_at: now,
            integration: Some(IntegrationKind::Steam),
        };
        // Only the deterministic fallback folder is cached: a successful
        // upload proves the worker did not wait for the Store-derived name.
        store
            .folder_cache_put(&key, "root", "Screenshots", "folder-root")
            .unwrap();
        store
            .folder_cache_put(
                &key,
                "folder-root",
                &format!("Steam App {app_id}"),
                "folder-game",
            )
            .unwrap();
        let relative = format!("{app_id}/screenshots/shot.png");
        let file = root.path().join(&relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"hello").unwrap();
        store
            .enqueue(
                &config.id,
                &file.to_string_lossy(),
                &relative,
                "fp",
                "5d41402abc4b2a76b9719d911017c592",
                account_id,
                "Screenshots",
            )
            .unwrap();
        let job = store
            .claim_next(std::slice::from_ref(&config.id), Utc::now())
            .unwrap()
            .unwrap();
        let provider = DriveClient::new(
            Client::new(),
            ResolvedClient {
                client_id: "client-id".into(),
                client_secret: "client-secret".into(),
                source: "test",
            },
            OAuthToken {
                access_token: "access".into(),
                token_type: "Bearer".into(),
                refresh_token: "refresh".into(),
                expires_at: Utc::now() + ChronoDuration::hours(1),
            },
            key.clone(),
            credentials,
        )
        .with_store(store.clone())
        .with_endpoints(
            format!("{base}/drive/v3"),
            format!("{base}/upload/drive/v3"),
            format!("{base}/token"),
        );
        let resolver = GameNameResolver::with_store_endpoint(
            Client::new(),
            state.path().join("steam.json"),
            format!("http://{store_address}/api/appdetails"),
        );
        resolver.set_online_lookup(true);
        let shared = Arc::new(Shared::new());
        let mut scopes = HashMap::new();
        scopes.insert(config.id.clone(), key);
        shared.set_config_scopes(scopes, [config.id.clone()].into_iter().collect());
        shared
            .info
            .lock()
            .unwrap()
            .auth_ready
            .insert(config.id.clone());
        let cancel = CancellationToken::new();
        let keep_worker = tokio::time::timeout(
            Duration::from_secs(3),
            process_job(
                &store, &provider, &config, &shared, &cancel, &resolver, &job,
            ),
        )
        .await
        .expect("upload start must not wait for the slow Steam Store lookup");
        assert!(!keep_worker);
        assert_eq!(store.stats(&config.id).unwrap().uploaded, 1);
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| { request.starts_with("POST /upload/drive/v3/files") })
        );

        tokio::task::spawn_blocking(move || started_receiver.recv_timeout(Duration::from_secs(3)))
            .await
            .unwrap()
            .expect("background Store lookup should have started");
        release_sender.send(()).unwrap();
        let resolved = tokio::time::timeout(Duration::from_secs(3), resolver.resolve(app_id))
            .await
            .expect("background Store lookup should complete");
        assert_eq!(resolved.as_deref(), Some("Slow Steam Game"));
        store_server.join().unwrap();
    }
}
