use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Result, anyhow};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;

const LOG_FILE_PREFIX: &str = "app";
const LOG_FILE_SUFFIX: &str = "log";
const LOG_MAX_FILES: usize = 7;
const LEGACY_LOG_FILE: &str = "app.log";

pub fn init(log_dir: &Path) -> Result<()> {
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(LOG_FILE_PREFIX)
        .filename_suffix(LOG_FILE_SUFFIX)
        .max_log_files(LOG_MAX_FILES)
        .build(log_dir)
        .map_err(|err| anyhow!("initialize log appender: {err}"))?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    // The guard flushes buffered logs on process exit. Leaking it keeps the
    // writer alive for the lifetime of this desktop process.
    Box::leak(Box::new(guard));

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .try_init()
        .map_err(|err| anyhow!("initialize logging: {err}"))?;
    Ok(())
}

/// Returns the most recent daily log file, falling back to the legacy
/// non-rotating `app.log` path when no rotated files exist yet.
pub fn latest_log_file(log_dir: &Path) -> PathBuf {
    let fallback = log_dir.join(LEGACY_LOG_FILE);
    let Ok(entries) = fs::read_dir(log_dir) else {
        return fallback;
    };
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let rotated = name.starts_with("app.") && name.ends_with(".log");
        if name != LEGACY_LOG_FILE && !rotated {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if newest
            .as_ref()
            .is_none_or(|(current, _)| modified >= *current)
        {
            newest = Some((modified, path));
        }
    }
    newest.map(|(_, path)| path).unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn latest_log_file_chooses_newest_daily_rotation() {
        let dir = tempdir().unwrap();
        let legacy = dir.path().join("app.log");
        let older = dir.path().join("app.2026-01-01.log");
        let newer = dir.path().join("app.2026-01-02.log");
        let unrelated = dir.path().join("notes.txt");
        fs::write(&legacy, b"legacy").unwrap();
        fs::write(&older, b"older").unwrap();
        fs::write(&newer, b"newer").unwrap();
        fs::write(&unrelated, b"other").unwrap();
        let now = SystemTime::now();
        for (path, age) in [
            (&legacy, Duration::from_secs(300)),
            (&older, Duration::from_secs(200)),
            (&newer, Duration::from_secs(100)),
            (&unrelated, Duration::from_secs(1)),
        ] {
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(now - age))
                .unwrap();
        }
        assert_eq!(latest_log_file(dir.path()), newer);
    }

    #[test]
    fn latest_log_file_falls_back_when_empty() {
        let dir = tempdir().unwrap();
        assert_eq!(latest_log_file(dir.path()), dir.path().join("app.log"));
    }
}
