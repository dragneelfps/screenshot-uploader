use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use glob::Pattern;
use md5::Md5;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::config::{Config, IntegrationKind};

const SKIPPED_DIRS: &[&str] = &[".git", ".hg", ".svn", "node_modules"];

pub struct FileFilter {
    extensions: HashSet<String>,
    excludes: Vec<Pattern>,
    integration: Option<IntegrationKind>,
}

impl FileFilter {
    pub fn new(cfg: &Config) -> Self {
        Self {
            extensions: cfg
                .include_extensions
                .iter()
                .map(|ext| ext.to_lowercase())
                .collect(),
            excludes: cfg
                .exclude_patterns
                .iter()
                .filter_map(|pattern| Pattern::new(pattern).ok())
                .collect(),
            integration: cfg.integration,
        }
    }

    pub fn matches(&self, relative: &str, is_dir: bool) -> bool {
        let relative = relative.trim_start_matches('/');
        if relative.is_empty() || relative == "." {
            return false;
        }
        if relative.split('/').any(|part| part.starts_with('.')) {
            return false;
        }
        let base = relative.rsplit('/').next().unwrap_or(relative);
        if is_dir {
            return match self.integration {
                Some(IntegrationKind::Steam) => crate::steam::is_layout_directory(relative),
                Some(IntegrationKind::Nvidia) => crate::nvidia::is_gallery_directory(relative),
                None => {
                    if SKIPPED_DIRS.contains(&base) {
                        false
                    } else {
                        !self
                            .excludes
                            .iter()
                            .any(|pattern| pattern.matches(relative))
                    }
                }
            };
        }
        match self.integration {
            Some(IntegrationKind::Steam) if !crate::steam::is_screenshot_file(relative) => {
                return false;
            }
            Some(IntegrationKind::Nvidia) if !crate::nvidia::is_gallery_image(relative) => {
                return false;
            }
            _ => {}
        }
        let ext = Path::new(relative)
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if !self.extensions.contains(&ext) {
            return false;
        }
        !self
            .excludes
            .iter()
            .any(|pattern| pattern.matches(relative) || pattern.matches(base))
    }
}

/// Returns a slash-separated path relative to root, or None when candidate is
/// outside the root or refers to the root itself.
pub fn relative_path(root: &Path, candidate: &Path) -> Option<String> {
    let rel = candidate.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    Some(rel.to_string_lossy().replace('\\', "/"))
}

pub fn canonical_root(root: &Path) -> Result<PathBuf> {
    fs::canonicalize(root).with_context(|| format!("resolve folder {}", root.display()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHashes {
    pub sha256: String,
    pub md5: String,
}

pub fn hash_file(path: &Path) -> Result<FileHashes> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut sha256 = Sha256::new();
    let mut md5 = Md5::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("read {}", path.display()))?;
        if read == 0 {
            break;
        }
        sha256.update(&buffer[..read]);
        md5.update(&buffer[..read]);
    }
    Ok(FileHashes {
        sha256: hex::encode(sha256.finalize()),
        md5: hex::encode(md5.finalize()),
    })
}

/// Hashes only files that have had time to settle and whose size and mtime do
/// not change during the read. Reconciliation scans use this to avoid racing
/// active writers; the watcher handles recent files with its own stability check.
pub fn fingerprint_if_stable(path: &Path, min_age: Duration) -> Result<Option<FileHashes>> {
    let before = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if !before.is_file() {
        return Ok(None);
    }
    if let Ok(modified) = before.modified()
        && let Ok(age) = SystemTime::now().duration_since(modified)
        && age < min_age
    {
        return Ok(None);
    }
    let fingerprint = hash_file(path)?;
    let after = fs::metadata(path).with_context(|| format!("restat {}", path.display()))?;
    if after.len() != before.len() || after.modified().ok() != before.modified().ok() {
        return Ok(None);
    }
    Ok(Some(fingerprint))
}

/// Recursively visits accepted files without following symlinks. Errors below
/// the root are logged and skipped so one unreadable directory cannot stop a scan.
pub fn walk_files<F>(
    root: &Path,
    filter: &FileFilter,
    cancel: &AtomicBool,
    mut on_file: F,
) -> Result<()>
where
    F: FnMut(PathBuf, String),
{
    let root = canonical_root(root)?;
    let walker = WalkDir::new(&root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_symlink() {
                return false;
            }
            if entry.file_type().is_dir() {
                return relative_path(&root, entry.path())
                    .map(|rel| filter.matches(&rel, true))
                    .unwrap_or(false);
            }
            true
        });
    for entry in walker {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match entry {
            Ok(entry) => {
                if !entry.file_type().is_file() {
                    continue;
                }
                let Some(rel) = relative_path(&root, entry.path()) else {
                    continue;
                };
                if filter.matches(&rel, false) {
                    on_file(entry.into_path(), rel);
                }
            }
            Err(err) => tracing::warn!(error = %err, "walking folder for upload candidates"),
        }
    }
    Ok(())
}

/// Collects accepted files already present below a directory. Used when a new
/// directory appears after its initial contents were written.
pub fn collect_files(
    root: &Path,
    directory: &Path,
    filter: &FileFilter,
    cancel: &AtomicBool,
) -> Vec<(PathBuf, String)> {
    let root = match canonical_root(root) {
        Ok(root) => root,
        Err(_) => return Vec::new(),
    };
    let directory = match fs::canonicalize(directory) {
        Ok(dir) => dir,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for entry in WalkDir::new(&directory).follow_links(false) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(rel) = relative_path(&root, entry.path()) else {
            continue;
        };
        if filter.matches(&rel, false) {
            out.push((entry.into_path(), rel));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tempfile::tempdir;

    fn config() -> Config {
        Config {
            id: "cfg".into(),
            name: "Test".into(),
            local_root: String::new(),
            provider: "google-drive".into(),
            remote_root: "Screenshots".into(),
            enabled: true,
            include_extensions: vec![".png".into(), ".jpg".into()],
            exclude_patterns: vec!["private/*".into(), "*.draft.png".into()],
            account_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            integration: None,
        }
    }

    #[test]
    fn filter_applies_extensions_exclusions_and_hidden_paths() {
        let filter = FileFilter::new(&config());
        assert!(filter.matches("screenshot.png", false));
        assert!(filter.matches("nested/photo.JPG", false));
        assert!(!filter.matches("notes.txt", false));
        assert!(!filter.matches("private/photo.png", false));
        assert!(!filter.matches("one.draft.png", false));
        assert!(!filter.matches(".hidden/photo.png", false));
        assert!(filter.matches("nested", true));
        assert!(!filter.matches("node_modules", true));
    }

    #[test]
    fn steam_filter_accepts_only_screenshot_layouts() {
        let mut cfg = config();
        cfg.integration = Some(IntegrationKind::Steam);
        cfg.include_extensions = vec![".jpg".into(), ".png".into()];
        cfg.exclude_patterns.clear();
        let filter = FileFilter::new(&cfg);
        assert!(filter.matches("730", true));
        assert!(filter.matches("730/screenshots", true));
        assert!(filter.matches("730/screenshots/sub", true));
        assert!(!filter.matches("730/other", true));
        assert!(!filter.matches("steamapps", true));

        assert!(filter.matches("730/screenshots/20260101_1.jpg", false));
        assert!(filter.matches("730/screenshots/sub/20260101_1.png", false));
        assert!(!filter.matches("730/screenshots/notes.txt", false));
        assert!(!filter.matches("730/other/20260101_1.jpg", false));
        assert!(!filter.matches("steamapps/appmanifest_730.acf", false));
    }

    #[test]
    fn nvidia_filter_accepts_profile_images_only() {
        let mut cfg = config();
        cfg.integration = Some(IntegrationKind::Nvidia);
        cfg.include_extensions = vec![".png".into(), ".jpg".into(), ".jpeg".into()];
        cfg.exclude_patterns.clear();
        let filter = FileFilter::new(&cfg);

        assert!(filter.matches("The Witcher 3", true));
        assert!(filter.matches("The Witcher 3/Sub Dir", true));
        assert!(filter.matches("The Witcher 3/screenshot.png", false));
        assert!(filter.matches("The Witcher 3/Sub Dir/capture.JPG", false));
        assert!(!filter.matches("stray.png", false));
        assert!(!filter.matches("Desktop/clip.mp4", false));
        assert!(!filter.matches("Desktop/notes.txt", false));
        assert!(!filter.matches(".hidden", true));
        assert!(!filter.matches("Desktop/.hidden.png", false));
    }

    #[test]
    fn walk_finds_nested_images_only() {
        let root = tempdir().unwrap();
        for rel in [
            "one.png",
            "nested/two.jpg",
            "nested/deeper/three.png",
            "notes.txt",
            "private/secret.png",
        ] {
            let path = root.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"x").unwrap();
        }
        let cfg = config();
        let mut found = Vec::new();
        walk_files(
            root.path(),
            &FileFilter::new(&cfg),
            &AtomicBool::new(false),
            |_, rel| found.push(rel),
        )
        .unwrap();
        found.sort();
        assert_eq!(
            found,
            vec!["nested/deeper/three.png", "nested/two.jpg", "one.png"]
        );
    }

    #[test]
    fn hashes_change_with_content() {
        let root = tempdir().unwrap();
        let path = root.path().join("image.png");
        fs::write(&path, b"first").unwrap();
        let first = hash_file(&path).unwrap();
        fs::write(&path, b"second").unwrap();
        let second = hash_file(&path).unwrap();
        assert_ne!(first.sha256, second.sha256);
        assert_ne!(first.md5, second.md5);
        assert_eq!(first.sha256.len(), 64);
        assert_eq!(first.md5.len(), 32);
    }

    #[test]
    fn stable_fingerprint_skips_recent_files() {
        let root = tempdir().unwrap();
        let path = root.path().join("image.png");
        fs::write(&path, b"content").unwrap();
        assert!(
            fingerprint_if_stable(&path, Duration::from_secs(3600))
                .unwrap()
                .is_none()
        );
        thread::sleep(Duration::from_millis(30));
        let fingerprint = fingerprint_if_stable(&path, Duration::from_secs(0)).unwrap();
        assert!(fingerprint.is_some());
    }
}
