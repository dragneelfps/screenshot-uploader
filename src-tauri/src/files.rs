use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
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

/// Returns the slash-separated relative path only when every path component
/// below `root` exists and none of them is a symlink. Watcher events use this
/// so intermediate symlinked directories cannot escape the watched root either.
pub fn safe_relative_path(root: &Path, candidate: &Path) -> Option<String> {
    let rel = relative_path(root, candidate)?;
    let mut current = root.to_path_buf();
    for component in Path::new(&rel).components() {
        current.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&current).ok()?;
        if metadata.file_type().is_symlink() {
            return None;
        }
    }
    Some(rel)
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

pub fn modified_ns(metadata: &fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_nanos()).ok())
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

const IMAGE_HEADER_LEN: usize = 32;
const JPEG_READ_BUFFER: usize = 4 * 1024;
const JPEG_SCAN_CAP: u64 = 512 * 1024;
pub(crate) const IMAGE_MAX_DIMENSION: u32 = 16_384;
pub(crate) const IMAGE_MAX_ALLOC_BYTES: u64 = 384 * 1024 * 1024;

/// Decoding limits shared by every server-side image decode or dimension
/// probe. The dimension cap rejects absurd headers before decoding starts;
/// the allocation cap keeps full-resolution decodes bounded while still
/// allowing large multi-monitor screenshots.
pub(crate) fn image_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(IMAGE_MAX_DIMENSION);
    limits.max_image_height = Some(IMAGE_MAX_DIMENSION);
    limits.max_alloc = Some(IMAGE_MAX_ALLOC_BYTES);
    limits
}

/// Reads just enough of an image header to determine its pixel dimensions.
/// Supports PNG, JPEG, GIF, BMP, and WebP without decoding the full image.
/// Non-JPEG formats need at most the first 32 bytes; JPEG markers are scanned
/// incrementally, skipping segment payloads up to a bounded cap for malformed
/// files.
pub fn image_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; IMAGE_HEADER_LEN];
    let read = read_prefix(&mut file, &mut header)?;
    let data = &header[..read];
    if let Some(dimensions) = parse_image_dimensions(data) {
        return Some(dimensions);
    }
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        let mut reader = BufReader::with_capacity(JPEG_READ_BUFFER, file);
        reader.seek(SeekFrom::Start(2)).ok()?;
        return jpeg_dimensions_stream(&mut reader);
    }
    if crate::formats::format_for_path(path)
        .is_some_and(|format| format.content_type == "image/tiff")
    {
        let mut reader = image::ImageReader::open(path)
            .ok()?
            .with_guessed_format()
            .ok()?;
        reader.limits(image_decode_limits());
        let (width, height) = reader.into_dimensions().ok()?;
        return (width > 0 && height > 0).then_some((width, height));
    }
    None
}

fn read_prefix(file: &mut File, buffer: &mut [u8]) -> Option<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(filled)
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
    if data.len() >= 30 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        match &data[12..16] {
            b"VP8X" => {
                let width = 1 + u32::from_le_bytes([data[24], data[25], data[26], 0]);
                let height = 1 + u32::from_le_bytes([data[27], data[28], data[29], 0]);
                return (width > 0 && height > 0).then_some((width, height));
            }
            b"VP8 " => {
                let width = (u16::from_le_bytes(data[26..28].try_into().ok()?) & 0x3FFF) as u32;
                let height = (u16::from_le_bytes(data[28..30].try_into().ok()?) & 0x3FFF) as u32;
                return (width > 0 && height > 0).then_some((width, height));
            }
            b"VP8L" if data[20] == 0x2F => {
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

fn jpeg_dimensions_stream(reader: &mut (impl Read + Seek)) -> Option<(u32, u32)> {
    let mut scanned = 2u64;
    loop {
        let mut byte = [0u8; 1];
        reader.read_exact(&mut byte).ok()?;
        scanned += 1;
        if scanned > JPEG_SCAN_CAP {
            return None;
        }
        if byte[0] != 0xFF {
            continue;
        }
        let marker = loop {
            let mut next = [0u8; 1];
            reader.read_exact(&mut next).ok()?;
            scanned += 1;
            if scanned > JPEG_SCAN_CAP {
                return None;
            }
            if next[0] == 0xFF {
                continue;
            }
            break next[0];
        };
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        let mut length_bytes = [0u8; 2];
        reader.read_exact(&mut length_bytes).ok()?;
        scanned += 2;
        if scanned > JPEG_SCAN_CAP {
            return None;
        }
        let length = u16::from_be_bytes(length_bytes) as usize;
        if length < 2 {
            return None;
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
            if length < 7 {
                return None;
            }
            let mut segment = [0u8; 5];
            reader.read_exact(&mut segment).ok()?;
            scanned += 5;
            if scanned > JPEG_SCAN_CAP {
                return None;
            }
            let height = u16::from_be_bytes([segment[1], segment[2]]) as u32;
            let width = u16::from_be_bytes([segment[3], segment[4]]) as u32;
            return (width > 0 && height > 0).then_some((width, height));
        }
        let skip = (length - 2) as u64;
        scanned += skip;
        if scanned > JPEG_SCAN_CAP {
            return None;
        }
        reader.seek(SeekFrom::Current(skip as i64)).ok()?;
    }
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StableFingerprint {
    pub sha256: String,
    pub md5: String,
    pub size: i64,
    pub modified_ns: Option<i64>,
}

/// Hashes only files that have had time to settle and whose size and mtime do
/// not change during the read. Reconciliation scans use this to avoid racing
/// active writers; the watcher handles recent files with its own stability check.
pub fn fingerprint_if_stable(path: &Path, min_age: Duration) -> Result<Option<StableFingerprint>> {
    // Use symlink_metadata so links pointing outside the watched folder are
    // never treated as regular files (and never hashed).
    let before = fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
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
    let after = fs::symlink_metadata(path).with_context(|| format!("restat {}", path.display()))?;
    if !after.is_file()
        || after.len() != before.len()
        || after.modified().ok() != before.modified().ok()
    {
        return Ok(None);
    }
    Ok(Some(StableFingerprint {
        sha256: fingerprint.sha256,
        md5: fingerprint.md5,
        size: after.len() as i64,
        modified_ns: modified_ns(&after),
    }))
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
    // Reject symlinked directory events before canonicalizing, and verify the
    // resolved directory is still contained by the canonical watched root.
    let Ok(directory_meta) = fs::symlink_metadata(directory) else {
        return Vec::new();
    };
    if !directory_meta.is_dir() {
        return Vec::new();
    }
    let root = match canonical_root(root) {
        Ok(root) => root,
        Err(_) => return Vec::new(),
    };
    let directory = match fs::canonicalize(directory) {
        Ok(dir) => dir,
        Err(_) => return Vec::new(),
    };
    if !directory.starts_with(&root) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for entry in WalkDir::new(&directory)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || !entry.file_type().is_symlink())
    {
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

        let mut bmp = vec![0u8; 26];
        bmp[..2].copy_from_slice(b"BM");
        bmp[18..22].copy_from_slice(&800i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-600i32).to_le_bytes());
        let bmp_path = root.path().join("image.bmp");
        fs::write(&bmp_path, bmp).unwrap();
        assert_eq!(image_dimensions(&bmp_path), Some((800, 600)));

        let mut webp = vec![0u8; 30];
        webp[..4].copy_from_slice(b"RIFF");
        webp[8..12].copy_from_slice(b"WEBP");
        webp[12..16].copy_from_slice(b"VP8X");
        let width_minus_one = 1280u32 - 1;
        let height_minus_one = 720u32 - 1;
        webp[24..27].copy_from_slice(&width_minus_one.to_le_bytes()[..3]);
        webp[27..30].copy_from_slice(&height_minus_one.to_le_bytes()[..3]);
        let webp_path = root.path().join("image.webp");
        fs::write(&webp_path, webp).unwrap();
        assert_eq!(image_dimensions(&webp_path), Some((1280, 720)));

        let tiff_path = root.path().join("image.tiff");
        image::RgbImage::from_pixel(640, 480, image::Rgb([10, 20, 30]))
            .save(&tiff_path)
            .unwrap();
        assert_eq!(image_dimensions(&tiff_path), Some((640, 480)));

        let invalid = root.path().join("invalid.png");
        fs::write(&invalid, b"not an image").unwrap();
        assert_eq!(image_dimensions(&invalid), None);
    }

    #[test]
    fn decode_limits_bound_dimensions_and_allocation() {
        let limits = image_decode_limits();
        assert_eq!(limits.max_image_width, Some(IMAGE_MAX_DIMENSION));
        assert_eq!(limits.max_image_height, Some(IMAGE_MAX_DIMENSION));
        assert_eq!(limits.max_alloc, Some(IMAGE_MAX_ALLOC_BYTES));
    }

    #[test]
    fn dimensions_reject_oversized_tiff() {
        let root = tempdir().unwrap();
        let path = root.path().join("wide.tiff");
        image::RgbImage::from_pixel(IMAGE_MAX_DIMENSION + 1, 1, image::Rgb([1, 2, 3]))
            .save(&path)
            .unwrap();
        assert_eq!(image_dimensions(&path), None);
    }

    fn jpeg_with_padding_before_sof(padding: usize) -> Vec<u8> {
        let mut data = vec![0xFF, 0xD8];
        let mut remaining = padding;
        while remaining > 0 {
            let payload = remaining.min(65_533 - 2);
            let length = (payload + 2) as u16;
            data.extend_from_slice(&[0xFF, 0xE1]);
            data.extend_from_slice(&length.to_be_bytes());
            data.resize(data.len() + payload, 0);
            remaining -= payload;
        }
        data.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        data.extend_from_slice(&2160u16.to_be_bytes());
        data.extend_from_slice(&3840u16.to_be_bytes());
        data.extend_from_slice(&[0u8; 10]);
        data
    }

    #[test]
    fn jpeg_header_scan_skips_large_padding_and_bounds_malformed_files() {
        let root = tempdir().unwrap();

        let padded = root.path().join("padded.jpg");
        fs::write(&padded, jpeg_with_padding_before_sof(128 * 1024)).unwrap();
        assert_eq!(image_dimensions(&padded), Some((3840, 2160)));

        let oversized = root.path().join("oversized.jpg");
        fs::write(&oversized, jpeg_with_padding_before_sof(600 * 1024)).unwrap();
        assert_eq!(image_dimensions(&oversized), None);

        let truncated = root.path().join("truncated.jpg");
        fs::write(&truncated, [0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08]).unwrap();
        assert_eq!(image_dimensions(&truncated), None);

        let bad_length = root.path().join("bad-length.jpg");
        fs::write(
            &bad_length,
            [0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x00, 0x00, 0x00],
        )
        .unwrap();
        assert_eq!(image_dimensions(&bad_length), None);

        let empty = root.path().join("empty.jpg");
        fs::write(&empty, []).unwrap();
        assert_eq!(image_dimensions(&empty), None);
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
    fn walk_collect_and_fingerprint_skip_symlinks() {
        let outside = tempdir().unwrap();
        let outside_file = outside.path().join("secret.png");
        fs::write(&outside_file, b"secret").unwrap();
        let outside_dir = outside.path().join("folder");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("nested.png"), b"secret").unwrap();

        let root = tempdir().unwrap();
        fs::write(root.path().join("real.png"), b"real").unwrap();
        let canonical_root = canonical_root(root.path()).unwrap();
        let file_link = canonical_root.join("link.png");
        let has_file_link = create_symlink(&outside_file, &file_link);
        let dir_link = canonical_root.join("linked");
        let has_dir_link = create_symlink(&outside_dir, &dir_link);
        if !has_file_link && !has_dir_link {
            return;
        }

        let filter = FileFilter::new(&config());
        let stop = AtomicBool::new(false);
        let mut walked = Vec::new();
        walk_files(root.path(), &filter, &stop, |_, rel| walked.push(rel)).unwrap();
        assert_eq!(walked, vec!["real.png"]);

        let collected: Vec<String> = collect_files(root.path(), root.path(), &filter, &stop)
            .into_iter()
            .map(|(_, rel)| rel)
            .collect();
        assert_eq!(collected, vec!["real.png"]);

        if has_file_link {
            assert!(
                fingerprint_if_stable(&file_link, Duration::from_secs(0))
                    .unwrap()
                    .is_none()
            );
            assert!(collect_files(root.path(), &file_link, &filter, &stop).is_empty());
        }
        if has_dir_link {
            assert!(collect_files(root.path(), &dir_link, &filter, &stop).is_empty());
        }
    }
}
