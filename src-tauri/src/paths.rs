use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

const APP_DIR: &str = "screenshot-uploader";
pub const ENV_CONFIG_DIR: &str = "SU_CONFIG_DIR";
pub const ENV_DATA_DIR: &str = "SU_DATA_DIR";

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub token_dir: PathBuf,
    pub legacy_token_dir: PathBuf,
    pub config_file: PathBuf,
    pub database: PathBuf,
    pub log_file: PathBuf,
}

impl AppPaths {
    pub fn default() -> Result<Self> {
        let home = home_dir();
        let config_base = match std::env::var_os(ENV_CONFIG_DIR).filter(|v| !v.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => platform_config_dir(home.as_deref()),
        };
        let data_base = match std::env::var_os(ENV_DATA_DIR).filter(|v| !v.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => platform_data_dir(home.as_deref()),
        };
        Self::from_roots(config_base, data_base)
    }

    pub fn from_roots(config_dir: impl AsRef<Path>, data_dir: impl AsRef<Path>) -> Result<Self> {
        let config_dir = config_dir.as_ref().to_path_buf();
        let data_dir = data_dir.as_ref().to_path_buf();
        let log_dir = data_dir.join("logs");
        let token_dir = data_dir.join("tokens");
        let legacy_token_dir = config_dir.join("tokens");
        let paths = Self {
            config_file: config_dir.join("config.json"),
            database: data_dir.join("uploads.db"),
            log_file: log_dir.join("app.log"),
            config_dir,
            data_dir,
            log_dir,
            token_dir,
            legacy_token_dir,
        };
        for dir in [
            &paths.config_dir,
            &paths.data_dir,
            &paths.log_dir,
            &paths.token_dir,
        ] {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        Ok(paths)
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn platform_config_dir(home: Option<&Path>) -> PathBuf {
    if cfg!(target_os = "windows")
        && let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty())
    {
        return PathBuf::from(appdata).join(APP_DIR);
    }
    if cfg!(target_os = "macos")
        && let Some(home) = home
    {
        return home.join("Library/Application Support").join(APP_DIR);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join(APP_DIR);
    }
    home.unwrap_or_else(|| Path::new("."))
        .join(".config")
        .join(APP_DIR)
}

fn platform_data_dir(home: Option<&Path>) -> PathBuf {
    if cfg!(target_os = "windows")
        && let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())
    {
        return PathBuf::from(local).join(APP_DIR);
    }
    if cfg!(target_os = "macos")
        && let Some(home) = home
    {
        return home.join("Library/Caches").join(APP_DIR);
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join(APP_DIR);
    }
    home.unwrap_or_else(|| Path::new("."))
        .join(".cache")
        .join(APP_DIR)
}
