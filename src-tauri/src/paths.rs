use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

const APP_DIR: &str = "screenshot-uploader";
const DATABASE_FILE: &str = "uploads.db";
const STEAM_CACHE_FILE: &str = "steam_games.json";
pub const ENV_CONFIG_DIR: &str = "SU_CONFIG_DIR";
pub const ENV_DATA_DIR: &str = "SU_DATA_DIR";
pub const ENV_DOWNLOAD_DIR: &str = "SU_DOWNLOAD_DIR";

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub download_dir: PathBuf,
    pub log_dir: PathBuf,
    pub token_dir: PathBuf,
    pub legacy_token_dir: PathBuf,
    pub config_file: PathBuf,
    pub database: PathBuf,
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
            None => {
                let current = platform_data_dir(home.as_deref());
                if let Some(legacy) = legacy_platform_data_dir(home.as_deref())
                    && legacy != current
                {
                    migrate_legacy_data(&legacy, &current).with_context(|| {
                        format!(
                            "migrate legacy app data from {} to {}",
                            legacy.display(),
                            current.display()
                        )
                    })?;
                }
                current
            }
        };
        let download_dir =
            match std::env::var_os(ENV_DOWNLOAD_DIR).filter(|value| !value.is_empty()) {
                Some(value) => PathBuf::from(value),
                None => platform_download_dir(home.as_deref())
                    .unwrap_or_else(|| data_base.join("downloads")),
            };
        Self::build(config_base, data_base, download_dir)
    }

    #[allow(dead_code)]
    pub fn from_roots(config_dir: impl AsRef<Path>, data_dir: impl AsRef<Path>) -> Result<Self> {
        let config_dir = config_dir.as_ref().to_path_buf();
        let data_dir = data_dir.as_ref().to_path_buf();
        let download_dir = data_dir.join("downloads");
        Self::build(config_dir, data_dir, download_dir)
    }

    fn build(config_dir: PathBuf, data_dir: PathBuf, download_dir: PathBuf) -> Result<Self> {
        let log_dir = data_dir.join("logs");
        let token_dir = data_dir.join("tokens");
        let legacy_token_dir = config_dir.join("tokens");
        let paths = Self {
            config_file: config_dir.join("config.json"),
            database: data_dir.join(DATABASE_FILE),
            config_dir,
            data_dir,
            download_dir,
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

fn platform_download_dir(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(directory) = xdg_download_dir(home) {
        return Some(directory);
    }
    home.map(|home| home.join("Downloads"))
}

fn xdg_download_dir(home: Option<&Path>) -> Option<PathBuf> {
    let home = home?;
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let content = fs::read_to_string(config_dir.join("user-dirs.dirs")).ok()?;
    for line in content.lines() {
        let Some(value) = line.trim().strip_prefix("XDG_DOWNLOAD_DIR=") else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'');
        if value.is_empty() {
            continue;
        }
        if let Some(rest) = value.strip_prefix("$HOME") {
            return Some(home.join(rest.trim_start_matches(['/', '\\'])));
        }
        return Some(PathBuf::from(value));
    }
    None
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
        return home.join("Library/Application Support").join(APP_DIR);
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join(APP_DIR);
    }
    home.unwrap_or_else(|| Path::new("."))
        .join(".local/share")
        .join(APP_DIR)
}

/// Previous macOS/Linux builds stored persistent data under cache
/// directories. Windows has always used `%LOCALAPPDATA%` and needs no move.
fn legacy_platform_data_dir(home: Option<&Path>) -> Option<PathBuf> {
    if cfg!(target_os = "windows") {
        return None;
    }
    if cfg!(target_os = "macos") {
        return home.map(|home| home.join("Library/Caches").join(APP_DIR));
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join(APP_DIR));
    }
    home.map(|home| home.join(".cache").join(APP_DIR))
}

/// Moves legacy persistent data from a cache directory into the new data
/// directory. The SQLite database is moved together with its `-wal` and `-shm`
/// companions, writing the WAL/SHM first so an interrupted migration leaves the
/// destination database absent and can safely retry on the next startup.
pub fn migrate_legacy_data(legacy_dir: &Path, data_dir: &Path) -> Result<()> {
    if !legacy_dir.is_dir() {
        return Ok(());
    }
    let destination_db = data_dir.join(DATABASE_FILE);
    if !destination_db.exists() {
        let legacy_db = legacy_dir.join(DATABASE_FILE);
        if legacy_db.is_file() {
            fs::create_dir_all(data_dir)
                .with_context(|| format!("create {}", data_dir.display()))?;
            for name in [
                format!("{DATABASE_FILE}-wal"),
                format!("{DATABASE_FILE}-shm"),
                DATABASE_FILE.to_owned(),
            ] {
                move_file_if_missing(&legacy_dir.join(&name), &data_dir.join(name))?;
            }
        }
    }

    move_file_if_missing(
        &legacy_dir.join(STEAM_CACHE_FILE),
        &data_dir.join(STEAM_CACHE_FILE),
    )?;

    let legacy_tokens = legacy_dir.join("tokens");
    if legacy_tokens.is_dir() {
        let destination_tokens = data_dir.join("tokens");
        fs::create_dir_all(&destination_tokens)
            .with_context(|| format!("create {}", destination_tokens.display()))?;
        for entry in fs::read_dir(&legacy_tokens)
            .with_context(|| format!("read {}", legacy_tokens.display()))?
        {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                move_file_if_missing(&entry.path(), &destination_tokens.join(entry.file_name()))?;
            }
        }
        let _ = fs::remove_dir(&legacy_tokens);
    }
    Ok(())
}

fn move_file_if_missing(source: &Path, destination: &Path) -> Result<()> {
    if !source.is_file() || destination.exists() {
        return Ok(());
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if fs::rename(source, destination).is_ok() {
        return Ok(());
    }
    // Fall back to copy + atomic rename for cross-volume moves.
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .context("destination file name is not valid UTF-8")?;
    let temp = destination.with_file_name(format!(".{file_name}.migrating"));
    fs::copy(source, &temp).with_context(|| {
        format!(
            "copy legacy data from {} to {}",
            source.display(),
            temp.display()
        )
    })?;
    if let Err(err) = fs::rename(&temp, destination) {
        let _ = fs::remove_file(&temp);
        return Err(err).with_context(|| {
            format!(
                "move legacy data from {} to {}",
                source.display(),
                destination.display()
            )
        });
    }
    fs::remove_file(source)
        .with_context(|| format!("remove legacy data file {}", source.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn migrates_database_trio_steam_cache_and_tokens() {
        let dir = tempdir().unwrap();
        let legacy = dir.path().join("cache");
        let data = dir.path().join("data");
        fs::create_dir_all(legacy.join("tokens")).unwrap();
        fs::write(legacy.join("uploads.db"), b"database").unwrap();
        fs::write(legacy.join("uploads.db-wal"), b"write-ahead-log").unwrap();
        fs::write(legacy.join("uploads.db-shm"), b"shared-memory").unwrap();
        fs::write(legacy.join("steam_games.json"), b"{\"games\":{}}").unwrap();
        fs::write(legacy.join("tokens").join("token-file"), b"token").unwrap();

        migrate_legacy_data(&legacy, &data).unwrap();

        assert_eq!(fs::read(data.join("uploads.db")).unwrap(), b"database");
        assert_eq!(
            fs::read(data.join("uploads.db-wal")).unwrap(),
            b"write-ahead-log"
        );
        assert_eq!(
            fs::read(data.join("uploads.db-shm")).unwrap(),
            b"shared-memory"
        );
        assert_eq!(
            fs::read(data.join("steam_games.json")).unwrap(),
            b"{\"games\":{}}"
        );
        assert_eq!(
            fs::read(data.join("tokens").join("token-file")).unwrap(),
            b"token"
        );
        assert!(!legacy.join("uploads.db").exists());
        assert!(!legacy.join("uploads.db-wal").exists());
        assert!(!legacy.join("uploads.db-shm").exists());
        assert!(!legacy.join("steam_games.json").exists());
        assert!(!legacy.join("tokens").join("token-file").exists());
    }

    #[test]
    fn migration_does_not_overwrite_existing_database() {
        let dir = tempdir().unwrap();
        let legacy = dir.path().join("cache");
        let data = dir.path().join("data");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(legacy.join("uploads.db"), b"legacy-db").unwrap();
        fs::write(legacy.join("uploads.db-wal"), b"legacy-wal").unwrap();
        fs::write(legacy.join("uploads.db-shm"), b"legacy-shm").unwrap();
        fs::write(legacy.join("steam_games.json"), b"legacy-steam").unwrap();
        fs::write(data.join("uploads.db"), b"current-db").unwrap();
        fs::write(data.join("steam_games.json"), b"current-steam").unwrap();

        migrate_legacy_data(&legacy, &data).unwrap();

        assert_eq!(fs::read(data.join("uploads.db")).unwrap(), b"current-db");
        assert_eq!(
            fs::read(data.join("steam_games.json")).unwrap(),
            b"current-steam"
        );
        assert!(!data.join("uploads.db-wal").exists());
        assert!(!data.join("uploads.db-shm").exists());
        assert_eq!(fs::read(legacy.join("uploads.db")).unwrap(), b"legacy-db");
        assert_eq!(
            fs::read(legacy.join("uploads.db-wal")).unwrap(),
            b"legacy-wal"
        );
    }

    #[test]
    fn migration_retries_when_database_was_moved_without_companions() {
        let dir = tempdir().unwrap();
        let legacy = dir.path().join("cache");
        let data = dir.path().join("data");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(legacy.join("uploads.db"), b"database").unwrap();
        // Simulate an earlier interrupted migration that already moved the WAL.
        fs::write(data.join("uploads.db-wal"), b"write-ahead-log").unwrap();

        migrate_legacy_data(&legacy, &data).unwrap();

        assert_eq!(fs::read(data.join("uploads.db")).unwrap(), b"database");
        assert_eq!(
            fs::read(data.join("uploads.db-wal")).unwrap(),
            b"write-ahead-log"
        );
        assert!(!legacy.join("uploads.db").exists());
    }

    #[test]
    fn migration_is_noop_when_legacy_directory_is_absent() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data");
        migrate_legacy_data(&dir.path().join("missing"), &data).unwrap();
        assert!(!data.exists());
    }
}
