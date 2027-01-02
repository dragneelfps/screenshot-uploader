//! Steam discovery, KeyValues parsing, screenshot path mapping, and game-name
//! resolution. Steam screenshots live in:
//!
//! `<Steam>/userdata/<AccountID>/760/remote/<AppID>/screenshots/<file>`

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

const SCREENSHOTS_APP_ID: &str = "760";
const STORE_API_ENDPOINT: &str = "https://store.steampowered.com/api/appdetails";
const STORE_API_TIMEOUT: Duration = Duration::from_secs(10);
const STORE_RETRY_BACKOFF: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamAccount {
    pub id: String,
    pub account_name: String,
    pub persona_name: String,
    pub most_recent: bool,
}

impl SteamAccount {
    pub fn display_name(&self) -> String {
        if !self.persona_name.is_empty() {
            self.persona_name.clone()
        } else if !self.account_name.is_empty() {
            self.account_name.clone()
        } else {
            format!("Steam user {}", self.id)
        }
    }
}

#[derive(Debug, Clone)]
pub struct SteamInstallation {
    pub root: PathBuf,
}

#[derive(Debug, Clone)]
pub enum AccountSelection {
    Selected(SteamAccount),
    NeedsSelection,
    NoAccounts,
}

pub fn discover_installation() -> Result<SteamInstallation> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    #[cfg(target_os = "windows")]
    {
        use winreg::RegKey;
        use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

        if let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey("Software\\Valve\\Steam")
            && let Ok(path) = key.get_value::<String, _>("SteamPath")
        {
            candidates.push(PathBuf::from(path));
        }
        for subkey in [
            "SOFTWARE\\WOW6432Node\\Valve\\Steam",
            "SOFTWARE\\Valve\\Steam",
        ] {
            if let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(subkey)
                && let Ok(path) = key.get_value::<String, _>("InstallPath")
            {
                candidates.push(PathBuf::from(path));
            }
        }
        if let Some(program_files_x86) =
            std::env::var_os("ProgramFiles(x86)").filter(|value| !value.is_empty())
        {
            candidates.push(PathBuf::from(program_files_x86).join("Steam"));
        }
        if let Some(program_files) =
            std::env::var_os("ProgramFiles").filter(|value| !value.is_empty())
        {
            candidates.push(PathBuf::from(program_files).join("Steam"));
        }
    }

    #[cfg(not(target_os = "windows"))]
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);

    #[cfg(target_os = "macos")]
    if let Some(home) = &home {
        candidates.push(home.join("Library/Application Support/Steam"));
    }

    #[cfg(target_os = "linux")]
    if let Some(home) = &home {
        candidates.push(home.join(".local/share/Steam"));
        candidates.push(home.join(".steam/steam"));
        candidates.push(home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"));
        candidates.push(home.join("snap/steam/common/.local/share/Steam"));
    }

    find_installation(&candidates)
}

pub fn find_installation(candidates: &[PathBuf]) -> Result<SteamInstallation> {
    for candidate in candidates {
        if candidate.join("userdata").is_dir() {
            let root = fs::canonicalize(candidate)
                .map(strip_verbatim_prefix)
                .unwrap_or_else(|_| candidate.clone());
            return Ok(SteamInstallation { root });
        }
    }
    bail!("Steam installation with a userdata folder was not found")
}

/// Registry values often contain `c:/program files (x86)/steam`. Canonicalizing
/// fixes casing and separators; strip Windows' `\\?\` prefix for readable paths.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

pub fn screenshots_remote_dir(steam_root: &Path, user_id: &str) -> PathBuf {
    steam_root
        .join("userdata")
        .join(user_id)
        .join(SCREENSHOTS_APP_ID)
        .join("remote")
}

pub fn discover_accounts(steam_root: &Path) -> Vec<SteamAccount> {
    let login_users = parse_login_users(steam_root).unwrap_or_default();
    let mut accounts = Vec::new();
    let Ok(entries) = fs::read_dir(steam_root.join("userdata")) else {
        return accounts;
    };
    for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        if !is_app_id_segment(&id) {
            continue;
        }
        if !screenshots_remote_dir(steam_root, &id).is_dir() {
            continue;
        }
        let login = login_users.get(&id);
        accounts.push(SteamAccount {
            id: id.clone(),
            account_name: login
                .map(|user| user.account_name.clone())
                .unwrap_or_default(),
            persona_name: login
                .map(|user| user.persona_name.clone())
                .unwrap_or_default(),
            most_recent: login.map(|user| user.most_recent).unwrap_or(false),
        });
    }
    accounts.sort_by(|a, b| {
        b.most_recent
            .cmp(&a.most_recent)
            .then_with(|| a.id.cmp(&b.id))
    });
    accounts
}

pub fn select_account(
    accounts: &[SteamAccount],
    configured_user_id: Option<&str>,
) -> AccountSelection {
    if accounts.is_empty() {
        return AccountSelection::NoAccounts;
    }
    if let Some(configured) = configured_user_id
        && let Some(account) = accounts.iter().find(|account| account.id == configured)
    {
        return AccountSelection::Selected(account.clone());
    }
    if accounts.len() == 1 {
        return AccountSelection::Selected(accounts[0].clone());
    }
    let recent: Vec<&SteamAccount> = accounts
        .iter()
        .filter(|account| account.most_recent)
        .collect();
    if recent.len() == 1 {
        return AccountSelection::Selected(recent[0].clone());
    }
    AccountSelection::NeedsSelection
}

pub fn is_app_id_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 10
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u32>().is_ok()
}

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty() && segment != "." && segment != ".."
}

/// Parses `<AppID>/screenshots/<relative screenshot path>`.
pub fn parse_screenshot_path(relative_path: &str) -> Option<(u32, String)> {
    let normalized = relative_path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.len() < 3
        || !parts.iter().all(|part| valid_segment(part))
        || !is_app_id_segment(parts[0])
    {
        return None;
    }
    if parts[1] != "screenshots" {
        return None;
    }
    let app_id = parts[0].parse::<u32>().ok()?;
    Some((app_id, parts[2..].join("/")))
}

/// Directories worth traversing inside Steam's `760/remote` directory.
pub fn is_layout_directory(relative_path: &str) -> bool {
    let normalized = relative_path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.is_empty()
        || !parts.iter().all(|part| valid_segment(part))
        || !is_app_id_segment(parts[0])
    {
        return false;
    }
    match parts.len() {
        1 => true,
        _ => parts[1] == "screenshots",
    }
}

pub fn is_screenshot_file(relative_path: &str) -> bool {
    parse_screenshot_path(relative_path).is_some()
}

pub fn config_id(user_id: &str) -> String {
    format!("steam-{user_id}")
}

/// Produces the subfolder under the Steam Screenshots root for an app.
pub fn game_folder_name(game_name: Option<&str>, app_id: u32) -> String {
    match game_name.and_then(sanitize_game_name) {
        Some(name) => format!("{name} [{app_id}]"),
        None => format!("Steam App {app_id}"),
    }
}

/// Maps a local screenshot path to `<game folder>/<path below screenshots>`.
pub fn remote_relative_path(
    game_name: Option<&str>,
    app_id: u32,
    local_relative_path: &str,
) -> Option<String> {
    let (parsed_app_id, tail) = parse_screenshot_path(local_relative_path)?;
    if parsed_app_id != app_id {
        return None;
    }
    Some(format!("{}/{}", game_folder_name(game_name, app_id), tail))
}

pub fn sanitize_game_name(name: &str) -> Option<String> {
    let replaced: String = name
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '-'
            } else {
                ch
            }
        })
        .collect();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|ch| ch == ' ' || ch == '.');
    let limited: String = trimmed.chars().take(80).collect();
    let final_name = limited.trim_end_matches([' ', '.']).trim();
    if final_name.is_empty() {
        None
    } else {
        Some(final_name.to_owned())
    }
}

// ---------------------------------------------------------------------------
// KeyValues (VDF) parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum VdfValue {
    String(String),
    Object(VdfObject),
}

#[derive(Debug, Clone, Default, PartialEq)]
struct VdfObject {
    entries: Vec<(String, VdfValue)>,
}

impl VdfObject {
    fn get(&self, key: &str) -> Option<&VdfValue> {
        self.entries
            .iter()
            .find(|(entry_key, _)| entry_key.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    }

    fn get_object(&self, key: &str) -> Option<&VdfObject> {
        self.get(key).and_then(VdfValue::as_object)
    }

    fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(VdfValue::as_str)
    }
}

impl VdfValue {
    fn as_object(&self) -> Option<&VdfObject> {
        match self {
            VdfValue::Object(object) => Some(object),
            VdfValue::String(_) => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            VdfValue::String(value) => Some(value),
            VdfValue::Object(_) => None,
        }
    }
}

enum Token {
    Str(String),
    Open,
    Close,
}

fn tokenize(input: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\u{feff}' || ch.is_whitespace() {
            index += 1;
            continue;
        }
        if ch == '/' && chars.get(index + 1) == Some(&'/') {
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        match ch {
            '{' => {
                tokens.push(Token::Open);
                index += 1;
            }
            '}' => {
                tokens.push(Token::Close);
                index += 1;
            }
            '"' => {
                index += 1;
                let mut value = String::new();
                let mut closed = false;
                while index < chars.len() {
                    let current = chars[index];
                    index += 1;
                    if current == '"' {
                        closed = true;
                        break;
                    }
                    if current == '\\' {
                        let Some(&escaped) = chars.get(index) else {
                            break;
                        };
                        index += 1;
                        match escaped {
                            'n' => value.push('\n'),
                            'r' => value.push('\r'),
                            't' => value.push('\t'),
                            '\\' => value.push('\\'),
                            '"' => value.push('"'),
                            other => {
                                value.push('\\');
                                value.push(other);
                            }
                        }
                    } else {
                        value.push(current);
                    }
                }
                if !closed {
                    bail!("unterminated quoted string in VDF");
                }
                tokens.push(Token::Str(value));
            }
            _ => {
                let start = index;
                while index < chars.len()
                    && !chars[index].is_whitespace()
                    && !matches!(chars[index], '{' | '}' | '"')
                {
                    index += 1;
                }
                if index == start {
                    bail!("unexpected character in VDF");
                }
                tokens.push(Token::Str(chars[start..index].iter().collect()));
            }
        }
    }
    Ok(tokens)
}

struct VdfParser {
    tokens: Vec<Token>,
    position: usize,
}

impl VdfParser {
    fn parse_object(&mut self, expect_close: bool) -> Result<VdfObject> {
        let mut object = VdfObject::default();
        loop {
            let Some(token) = self.tokens.get(self.position) else {
                if expect_close {
                    bail!("unexpected end of VDF object");
                }
                return Ok(object);
            };
            match token {
                Token::Close => {
                    self.position += 1;
                    if expect_close {
                        return Ok(object);
                    }
                    bail!("unexpected closing brace in VDF");
                }
                Token::Open => bail!("unexpected opening brace in VDF"),
                Token::Str(key) => {
                    let key = key.clone();
                    self.position += 1;
                    let Some(value_token) = self.tokens.get(self.position) else {
                        bail!("missing value for VDF key {key:?}");
                    };
                    match value_token {
                        Token::Str(value) => {
                            let value = value.clone();
                            self.position += 1;
                            object.entries.push((key, VdfValue::String(value)));
                        }
                        Token::Open => {
                            self.position += 1;
                            let child = self.parse_object(true)?;
                            object.entries.push((key, VdfValue::Object(child)));
                        }
                        Token::Close => bail!("missing value for VDF key {key:?}"),
                    }
                }
            }
        }
    }
}

fn parse_vdf(input: &str) -> Result<VdfObject> {
    let tokens = tokenize(input)?;
    let mut parser = VdfParser {
        tokens,
        position: 0,
    };
    parser.parse_object(false)
}

#[derive(Debug, Clone, Default)]
struct LoginUser {
    account_name: String,
    persona_name: String,
    most_recent: bool,
    timestamp: u64,
}

/// loginusers.vdf keys are SteamID64 values, while userdata directory names are
/// the lower 32-bit account IDs. Individual SteamID64 accounts start at
/// 76561197960265728.
fn steam_account_id(raw_id: &str) -> String {
    const STEAM_ID64_BASE: u64 = 76_561_197_960_265_728;
    if raw_id.len() == 17
        && let Ok(steam_id64) = raw_id.parse::<u64>()
        && steam_id64 >= STEAM_ID64_BASE
    {
        return (steam_id64 - STEAM_ID64_BASE).to_string();
    }
    raw_id.to_owned()
}

fn parse_login_users(steam_root: &Path) -> Result<HashMap<String, LoginUser>> {
    let path = steam_root.join("config").join("loginusers.vdf");
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let document = parse_vdf(&text)?;
    let users = document
        .get_object("users")
        .ok_or_else(|| anyhow!("loginusers.vdf has no users object"))?;
    let mut result: HashMap<String, LoginUser> = HashMap::new();
    for (raw_id, value) in &users.entries {
        let Some(object) = value.as_object() else {
            continue;
        };
        result.insert(
            steam_account_id(raw_id),
            LoginUser {
                account_name: object.get_str("AccountName").unwrap_or_default().to_owned(),
                persona_name: object.get_str("PersonaName").unwrap_or_default().to_owned(),
                most_recent: object
                    .get_str("MostRecent")
                    .is_some_and(|value| value == "1")
                    || object
                        .get_str("AutoLogin")
                        .is_some_and(|value| value == "1"),
                timestamp: object
                    .get_str("Timestamp")
                    .or_else(|| object.get_str("timestamp"))
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(0),
            },
        );
    }
    // Older Steam versions omit MostRecent; fall back to the latest login time.
    if !result.values().any(|user| user.most_recent)
        && let Some(latest) = result.values().map(|user| user.timestamp).max()
        && latest > 0
    {
        for user in result.values_mut() {
            user.most_recent = user.timestamp == latest;
        }
    }
    Ok(result)
}

/// Resolves an installed game's display name from Steam library manifests.
pub fn installed_game_name(app_id: u32) -> Option<String> {
    let installation = discover_installation().ok()?;
    installed_game_name_in(&installation.root, app_id)
}

pub fn installed_game_name_in(steam_root: &Path, app_id: u32) -> Option<String> {
    let mut libraries = vec![steam_root.to_path_buf()];
    let library_folders = steam_root.join("steamapps").join("libraryfolders.vdf");
    if let Ok(text) = fs::read_to_string(&library_folders)
        && let Ok(document) = parse_vdf(&text)
        && let Some(folders) = document.get_object("libraryfolders")
    {
        for (_, value) in &folders.entries {
            if let Some(path) = value.as_object().and_then(|object| object.get_str("path")) {
                let library = PathBuf::from(path);
                if !libraries.contains(&library) {
                    libraries.push(library);
                }
            }
        }
    }
    for library in libraries {
        let manifest = library
            .join("steamapps")
            .join(format!("appmanifest_{app_id}.acf"));
        let Ok(text) = fs::read_to_string(&manifest) else {
            continue;
        };
        let Ok(document) = parse_vdf(&text) else {
            continue;
        };
        if let Some(name) = document
            .get_object("AppState")
            .and_then(|state| state.get_str("name"))
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            return Some(name.to_owned());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Game-name caching and Steam Store fallback
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedGame {
    name: String,
    source: String,
    resolved_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CacheFile {
    #[serde(default = "cache_version")]
    version: u32,
    #[serde(default)]
    games: HashMap<String, CachedGame>,
}

fn cache_version() -> u32 {
    1
}

impl Default for CacheFile {
    fn default() -> Self {
        Self {
            version: cache_version(),
            games: HashMap::new(),
        }
    }
}

/// Resolves and caches game names across restarts. Installed manifests win over
/// cached names. The public Store API is contacted only when the user opts in
/// to online lookups; otherwise local manifests/cache are used and callers fall
/// back to `Steam App <AppID>`.
pub struct GameNameResolver {
    http: Client,
    cache_path: PathBuf,
    store_api_endpoint: String,
    online_lookup: AtomicBool,
    cache: Mutex<HashMap<u32, CachedGame>>,
    failed_attempts: Mutex<HashMap<u32, Instant>>,
    lookup_lock: AsyncMutex<()>,
}

impl GameNameResolver {
    pub fn new(http: Client, cache_path: PathBuf) -> Self {
        Self::with_store_endpoint(http, cache_path, STORE_API_ENDPOINT.to_owned())
    }

    fn with_store_endpoint(http: Client, cache_path: PathBuf, store_api_endpoint: String) -> Self {
        let cache = load_cache(&cache_path);
        Self {
            http,
            cache_path,
            store_api_endpoint,
            online_lookup: AtomicBool::new(false),
            cache: Mutex::new(cache),
            failed_attempts: Mutex::new(HashMap::new()),
            lookup_lock: AsyncMutex::new(()),
        }
    }

    pub fn set_online_lookup(&self, enabled: bool) {
        self.online_lookup.store(enabled, Ordering::SeqCst);
    }

    pub fn online_lookup_enabled(&self) -> bool {
        self.online_lookup.load(Ordering::SeqCst)
    }

    pub fn cached_name(&self, app_id: u32) -> Option<String> {
        self.cached(app_id).map(|cached| cached.name)
    }

    pub async fn resolve(&self, app_id: u32) -> Option<String> {
        let _guard = self.lookup_lock.lock().await;

        if let Some(name) = installed_game_name(app_id) {
            let unchanged = self
                .cached(app_id)
                .is_some_and(|cached| cached.source == "manifest" && cached.name == name);
            if !unchanged {
                self.store_cache(app_id, name.clone(), "manifest");
            }
            return Some(name);
        }
        if let Some(cached) = self.cached(app_id) {
            return Some(cached.name);
        }
        if !self.online_lookup_enabled() {
            return None;
        }
        if let Ok(failed) = self.failed_attempts.lock()
            && failed
                .get(&app_id)
                .is_some_and(|attempt| attempt.elapsed() < STORE_RETRY_BACKOFF)
        {
            return None;
        }
        if let Ok(mut failed) = self.failed_attempts.lock() {
            failed.insert(app_id, Instant::now());
        }

        match self.fetch_store_name(app_id).await {
            Ok(Some(name)) => {
                self.store_cache(app_id, name.clone(), "store");
                Some(name)
            }
            Ok(None) => None,
            Err(err) => {
                tracing::debug!(app_id, error = %err, "Steam Store game-name lookup failed");
                None
            }
        }
    }

    fn cached(&self, app_id: u32) -> Option<CachedGame> {
        self.cache.lock().ok()?.get(&app_id).cloned()
    }

    fn store_cache(&self, app_id: u32, name: String, source: &str) {
        let Ok(mut cache) = self.cache.lock() else {
            return;
        };
        cache.insert(
            app_id,
            CachedGame {
                name,
                source: source.to_owned(),
                resolved_at: Utc::now(),
            },
        );
        let file = CacheFile {
            version: cache_version(),
            games: cache
                .iter()
                .map(|(id, game)| (id.to_string(), game.clone()))
                .collect(),
        };
        if let Err(err) = write_cache(&self.cache_path, &file) {
            tracing::warn!(error = %err, "save Steam game-name cache");
        }
    }

    async fn fetch_store_name(&self, app_id: u32) -> Result<Option<String>> {
        let url = format!("{}?appids={app_id}&l=english", self.store_api_endpoint);
        let response = self
            .http
            .get(url)
            .timeout(STORE_API_TIMEOUT)
            .send()
            .await
            .context("request Steam Store app details")?;
        if !response.status().is_success() {
            bail!("Steam Store returned HTTP {}", response.status());
        }
        let payload: serde_json::Value = response
            .json()
            .await
            .context("decode Steam Store response")?;
        let Some(entry) = payload.get(app_id.to_string()) else {
            return Ok(None);
        };
        if !entry
            .get("success")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let name = entry
            .get("data")
            .and_then(|data| data.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        Ok(name)
    }
}

fn load_cache(path: &Path) -> HashMap<u32, CachedGame> {
    let Ok(bytes) = fs::read(path) else {
        return HashMap::new();
    };
    let Ok(file) = serde_json::from_slice::<CacheFile>(&bytes) else {
        tracing::warn!("ignoring unreadable Steam game cache");
        return HashMap::new();
    };
    file.games
        .into_iter()
        .filter_map(|(id, game)| id.parse::<u32>().ok().map(|id| (id, game)))
        .collect()
}

fn write_cache(path: &Path, file: &CacheFile) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut body = serde_json::to_vec_pretty(file)?;
    body.push(b'\n');
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, &body).with_context(|| format!("write {}", temp.display()))?;
    fs::rename(&temp, path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn fake_steam() -> tempfile::TempDir {
        let root = tempdir().unwrap();
        fs::create_dir_all(root.path().join("userdata/181608701/760/remote")).unwrap();
        fs::create_dir_all(root.path().join("userdata/252525252/760/remote")).unwrap();
        fs::create_dir_all(root.path().join("config")).unwrap();
        write(
            &root.path().join("config/loginusers.vdf"),
            r#"
            "users"
            {
                "76561198212790980"
                {
                    "AccountName" "second"
                    "PersonaName" "Second Player"
                    "MostRecent" "0"
                }
                "76561198141874429"
                {
                    "AccountName" "sourabh"
                    "PersonaName" "Sourabh"
                    "AutoLogin" "1"
                }
            }
            "#,
        );
        root
    }

    #[test]
    fn parses_vdf_escapes_and_nested_objects() {
        let document = parse_vdf(
            r#"
            // comment
            "AppState"
            {
                "appid" "730"
                "name" "Counter-Strike: \"Global\" Offensive"
                "path" "D:\\SteamLibrary"
            }
            "#,
        )
        .unwrap();
        let state = document.get_object("AppState").unwrap();
        assert_eq!(state.get_str("appid"), Some("730"));
        assert_eq!(
            state.get_str("name"),
            Some("Counter-Strike: \"Global\" Offensive")
        );
        assert_eq!(state.get_str("path"), Some(r"D:\SteamLibrary"));
    }

    #[test]
    fn discovers_accounts_and_prefers_most_recent() {
        let root = fake_steam();
        let accounts = discover_accounts(root.path());
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].id, "181608701");
        assert_eq!(accounts[0].persona_name, "Sourabh");
        assert!(accounts[0].most_recent);

        let selection = select_account(&accounts, None);
        match selection {
            AccountSelection::Selected(account) => assert_eq!(account.id, "181608701"),
            _ => panic!("expected most recent account to be selected"),
        }
        assert!(
            matches!(select_account(&accounts, Some("252525252")), AccountSelection::Selected(account) if account.id == "252525252")
        );
        assert!(
            matches!(select_account(&accounts, Some("missing")), AccountSelection::Selected(account) if account.id == "181608701")
        );
    }

    #[test]
    fn single_account_and_no_accounts_are_handled() {
        let one = vec![SteamAccount {
            id: "1".into(),
            account_name: "one".into(),
            persona_name: String::new(),
            most_recent: false,
        }];
        assert!(
            matches!(select_account(&one, None), AccountSelection::Selected(account) if account.id == "1")
        );
        assert!(matches!(
            select_account(&[], None),
            AccountSelection::NoAccounts
        ));
    }

    #[test]
    fn finds_screenshot_path_layout_only() {
        assert_eq!(
            parse_screenshot_path("730/screenshots/20260101_1.jpg"),
            Some((730, "20260101_1.jpg".into()))
        );
        assert_eq!(
            parse_screenshot_path("730/screenshots/sub/20260101_1.png"),
            Some((730, "sub/20260101_1.png".into()))
        );
        assert!(parse_screenshot_path("730/other/20260101_1.jpg").is_none());
        assert!(parse_screenshot_path("../730/screenshots/a.jpg").is_none());
        assert!(parse_screenshot_path("not-an-app/screenshots/a.jpg").is_none());
        assert!(is_layout_directory("730"));
        assert!(is_layout_directory("730/screenshots"));
        assert!(!is_layout_directory("730/screenshots-other"));
        assert!(!is_layout_directory("steamapps"));
    }

    #[test]
    fn maps_remote_paths_and_sanitizes_names() {
        assert_eq!(
            game_folder_name(Some("Counter-Strike 2"), 730),
            "Counter-Strike 2 [730]"
        );
        assert_eq!(game_folder_name(None, 730), "Steam App 730");
        assert_eq!(
            game_folder_name(Some("A/B: \"Game\"?"), 10),
            "A-B- -Game-- [10]"
        );
        assert_eq!(
            remote_relative_path(
                Some("Stardew Valley"),
                413150,
                "413150/screenshots/2026/a.jpg"
            ),
            Some("Stardew Valley [413150]/2026/a.jpg".into())
        );
        assert!(remote_relative_path(Some("X"), 413150, "730/screenshots/a.jpg").is_none());
    }

    #[test]
    fn reads_installed_game_name_from_any_steam_library() {
        let steam = tempdir().unwrap();
        let library = tempdir().unwrap();
        fs::create_dir_all(steam.path().join("userdata")).unwrap();
        write(
            &steam.path().join("steamapps/libraryfolders.vdf"),
            &format!(
                "\"libraryfolders\"\n{{\n  \"0\"\n  {{\n    \"path\" \"{}\"\n  }}\n  \"1\"\n  {{\n    \"path\" \"{}\"\n  }}\n}}\n",
                steam.path().to_string_lossy().replace('\\', "\\\\"),
                library.path().to_string_lossy().replace('\\', "\\\\")
            ),
        );
        write(
            &library.path().join("steamapps/appmanifest_413150.acf"),
            "\"AppState\"\n{\n  \"appid\" \"413150\"\n  \"name\" \"Stardew Valley\"\n}\n",
        );
        assert_eq!(
            installed_game_name_in(steam.path(), 413150),
            Some("Stardew Valley".into())
        );
        assert_eq!(installed_game_name_in(steam.path(), 999), None);
    }

    #[tokio::test]
    async fn resolver_uses_cached_name_without_network_when_no_manifest_exists() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("steam_games.json");
        write(
            &cache_path,
            r#"{"version":1,"games":{"730":{"name":"Counter-Strike 2","source":"store","resolvedAt":"2026-01-01T00:00:00Z"}}}"#,
        );
        let resolver = GameNameResolver::new(Client::new(), cache_path);
        assert_eq!(
            resolver.resolve(730).await.as_deref(),
            Some("Counter-Strike 2")
        );
    }

    #[tokio::test]
    async fn resolver_skips_store_network_when_online_lookup_is_disabled() {
        let dir = tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let resolver = GameNameResolver::with_store_endpoint(
            Client::new(),
            dir.path().join("steam_games.json"),
            format!("http://{address}/api/appdetails"),
        );
        assert!(!resolver.online_lookup_enabled());
        // No manifest and no cache entry: the resolver must return no name
        // rather than contacting the configured Store endpoint.
        assert_eq!(resolver.resolve(3_999_999_999).await, None);
        match listener.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("disabled online lookup should not connect: {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolver_queries_store_only_after_online_lookup_is_enabled() {
        use std::io::{Read, Write};

        let dir = tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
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
            let _ = sender.send(String::from_utf8_lossy(&request).into_owned());
            let body = r#"{"3999999999":{"success":true,"data":{"name":"Test Game"}}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        let resolver = GameNameResolver::with_store_endpoint(
            Client::new(),
            dir.path().join("steam_games.json"),
            format!("http://{address}/api/appdetails"),
        );
        resolver.set_online_lookup(true);
        assert!(resolver.online_lookup_enabled());
        assert_eq!(
            resolver.resolve(3_999_999_999).await.as_deref(),
            Some("Test Game")
        );
        let request = receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .to_ascii_lowercase();
        assert!(request.contains("get /api/appdetails?appids=3999999999&l=english"));
        server.join().unwrap();
        // The resolved name is cached locally even after online lookup is off.
        resolver.set_online_lookup(false);
        assert_eq!(
            resolver.resolve(3_999_999_999).await.as_deref(),
            Some("Test Game")
        );
        assert!(dir.path().join("steam_games.json").is_file());
    }
}
