use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    fs::canonicalize(root).context("resolve watched folder")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHashes {
    pub sha256: String,
    pub md5: String,
}

/// Removes Windows' verbatim `\\?\` prefix so paths can be opened or shown
/// by native applications and the webview.
pub fn modified_ms(metadata: &fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as i64)
}

pub fn clean_path(path: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(raw) = path.to_string_lossy().strip_prefix(r"\\?\") {
            return PathBuf::from(raw);
        }
    }
    path.to_path_buf()
}

/// Reads just enough of an image header to determine its pixel dimensions.
/// Supports PNG, JPEG, GIF, BMP, and WebP without decoding the full image.
pub fn image_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(512 * 1024)
        .read_to_end(&mut data)
        .ok()?;
    parse_image_dimensions(&data)
}

fn parse_image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() >= 24 && data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let width = u32::from_be_bytes(data[16..20].try_into().ok()?);
        let height = u32::from_be_bytes(data[20..24].try_into().ok()?);
        return (width > 0 && height > 0).then_some((width, height));
    }
    if data.len() >= 10 && (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        let width = u16::from_le_bytes(data[6..8].try_into().ok()?) as u32;
        let height = u16::from_le_bytes(data[8..10].try_into().ok()?) as u32;
        return (width > 0 && height > 0).then_some((width, height));
    }
    if data.len() >= 26 && data.starts_with(b"BM") {
        let width = i32::from_le_bytes(data[18..22].try_into().ok()?).unsigned_abs();
        let height = i32::from_le_bytes(data[22..26].try_into().ok()?).unsigned_abs();
        return (width > 0 && height > 0).then_some((width, height));
    }
    if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 {
        return jpeg_dimensions(data);
    }
    if data.len() >= 30 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        match &data[12..16] {
            b"VP8X" => {
                let width = 1 + u32::from_le_bytes([data[24], data[25], data[26], 0]);
                let height = 1 + u32::from_le_bytes([data[27], data[28], data[29], 0]);
                return (width > 0 && height > 0).then_some((width, height));
            }
            b"VP8 " if data.len() >= 30 => {
                let width = (u16::from_le_bytes(data[26..28].try_into().ok()?) & 0x3FFF) as u32;
                let height = (u16::from_le_bytes(data[28..30].try_into().ok()?) & 0x3FFF) as u32;
                return (width > 0 && height > 0).then_some((width, height));
            }
            b"VP8L" if data.len() >= 25 && data[20] == 0x2F => {
                let bits = u32::from_le_bytes(data[21..25].try_into().ok()?);
                let width = 1 + (bits & 0x3FFF);
                let height = 1 + ((bits >> 14) & 0x3FFF);
                return (width > 0 && height > 0).then_some((width, height));
            }
            _ => {}
        }
    }
    None
}

fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut index = 2usize;
    while index + 1 < data.len() {
        if data[index] != 0xFF {
            index += 1;
            continue;
        }
        while index < data.len() && data[index] == 0xFF {
            index += 1;
        }
        if index >= data.len() {
            break;
        }
        let marker = data[index];
        index += 1;
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA || index + 1 >= data.len() {
            break;
        }
        let length = u16::from_be_bytes([data[index], data[index + 1]]) as usize;
        if length < 2 || index + length > data.len() {
            break;
        }
        if matches!(
            marker,
            0xC0 | 0xC1
                | 0xC2
                | 0xC3
                | 0xC5
                | 0xC6
                | 0xC7
                | 0xC9
                | 0xCA
                | 0xCB
                | 0xCD
                | 0xCE
                | 0xCF
        ) {
            if length >= 7 {
                let height = u16::from_be_bytes([data[index + 3], data[index + 4]]) as u32;
                let width = u16::from_be_bytes([data[index + 5], data[index + 6]]) as u32;
                return (width > 0 && height > 0).then_some((width, height));
            }
            return None;
        }
        index += length;
    }
    None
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
            Err(err) => {
                let relative = err
                    .path()
                    .and_then(|path| relative_path(&root, path))
                    .unwrap_or_else(|| ".".to_owned());
                let detail = err
                    .io_error()
                    .map(|error| format!("{:?}", error.kind()))
                    .unwrap_or_else(|| "filesystem walk error".to_owned());
                tracing::warn!(path = %relative, error = %detail, "walking folder for upload candidates");
            }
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
            include_existing: true,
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
    fn reads_image_dimensions_from_headers() {
        let root = tempdir().unwrap();

        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&1920u32.to_be_bytes());
        png[20..24].copy_from_slice(&1080u32.to_be_bytes());
        let png_path = root.path().join("image.png");
        fs::write(&png_path, png).unwrap();
        assert_eq!(image_dimensions(&png_path), Some((1920, 1080)));

        let mut jpeg = vec![0u8; 22];
        jpeg[..2].copy_from_slice(&[0xFF, 0xD8]);
        jpeg[2] = 0xFF;
        jpeg[3] = 0xC0;
        jpeg[4..6].copy_from_slice(&17u16.to_be_bytes());
        jpeg[6] = 8;
        jpeg[7..9].copy_from_slice(&2160u16.to_be_bytes());
        jpeg[9..11].copy_from_slice(&3840u16.to_be_bytes());
        let jpeg_path = root.path().join("image.jpg");
        fs::write(&jpeg_path, jpeg).unwrap();
        assert_eq!(image_dimensions(&jpeg_path), Some((3840, 2160)));

        let mut gif = vec![0u8; 16];
        gif[..6].copy_from_slice(b"GIF89a");
        gif[6..8].copy_from_slice(&320u16.to_le_bytes());
        gif[8..10].copy_from_slice(&200u16.to_le_bytes());
        let gif_path = root.path().join("image.gif");
        fs::write(&gif_path, gif).unwrap();
        assert_eq!(image_dimensions(&gif_path), Some((320, 200)));

        let invalid = root.path().join("invalid.png");
        fs::write(&invalid, b"not an image").unwrap();
        assert_eq!(image_dimensions(&invalid), None);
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
