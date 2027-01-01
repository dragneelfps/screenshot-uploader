//! NVIDIA App / GeForce Experience screenshot discovery and path mapping.
//!
//! NVIDIA stores its gallery in a user-configurable root (for example
//! `D:\Nvidia Recordings`). The current location is recorded in the overlay's
//! `UGCTracker.json` file as absolute paths for image and video captures.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::Deserialize;

pub const CONFIG_ID: &str = "nvidia-screenshots";
pub const CONFIG_NAME: &str = "NVIDIA Screenshots";

const TRACKER_RELATIVE: &str = "NVIDIA Corporation/NVIDIA Overlay/UGCTracker.json";

#[derive(Debug, Clone)]
pub struct GalleryInfo {
    pub root: PathBuf,
    /// "tracker" when discovered from UGCTracker.json, "manual" for an override.
    pub source: &'static str,
    pub image_count: usize,
}

#[derive(Debug, Deserialize)]
struct TrackerFile {
    #[serde(rename = "UGC", default)]
    ugc: Vec<TrackerEntry>,
}

#[derive(Debug, Deserialize)]
struct TrackerEntry {
    #[serde(default)]
    path: Option<String>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(rename = "profileName", default)]
    profile_name: Option<String>,
    #[serde(default)]
    date: Option<String>,
}

#[derive(Default)]
struct RootStats {
    count: usize,
    latest: Option<DateTime<Utc>>,
}

/// Resolves the NVIDIA gallery root, preferring an explicit manual override and
/// otherwise deriving it from the overlay tracker.
pub fn discover_gallery(override_root: Option<&str>) -> Result<GalleryInfo> {
    if let Some(raw) = override_root.map(str::trim).filter(|root| !root.is_empty()) {
        let root = PathBuf::from(raw);
        if !root.is_dir() {
            bail!("NVIDIA gallery folder was not found at {}", root.display());
        }
        let root = fs::canonicalize(&root)
            .map(strip_verbatim_prefix)
            .unwrap_or(root);
        return Ok(GalleryInfo {
            root,
            source: "manual",
            image_count: 0,
        });
    }

    let tracker = tracker_path()?;
    let (root, image_count) = discover_from_tracker(&tracker)?;
    Ok(GalleryInfo {
        root,
        source: "tracker",
        image_count,
    })
}

pub fn tracker_path() -> Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            anyhow::anyhow!("NVIDIA gallery detection requires LOCALAPPDATA on Windows")
        })?;
    let primary = local.join(TRACKER_RELATIVE);
    if primary.is_file() {
        return Ok(primary);
    }
    // Be tolerant of minor layout differences between NVIDIA App versions.
    for relative in [
        "NVIDIA Corporation/NVIDIA App/UGCTracker.json",
        "NVIDIA Corporation/NVIDIA GeForce Experience/UGCTracker.json",
    ] {
        let candidate = local.join(relative);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!(
        "NVIDIA gallery tracker was not found at {}. Choose the NVIDIA gallery folder manually.",
        primary.display()
    )
}

fn discover_from_tracker(tracker_path: &Path) -> Result<(PathBuf, usize)> {
    let tracker = read_tracker_with_retry(tracker_path)?;
    infer_gallery_root(&tracker.ugc).ok_or_else(|| {
        anyhow::anyhow!(
            "could not determine the NVIDIA gallery folder from {}",
            tracker_path.display()
        )
    })
}

/// NVIDIA may hold or rewrite the tracker briefly while saving a capture. Retry
/// a couple of times before surfacing a read/decode error to the UI.
fn read_tracker_with_retry(tracker_path: &Path) -> Result<TrackerFile> {
    for attempt in 0..3 {
        match read_tracker(tracker_path) {
            Ok(tracker) => return Ok(tracker),
            Err(err) if attempt < 2 => {
                tracing::debug!(
                    path = %tracker_path.display(),
                    attempt,
                    error = %err,
                    "NVIDIA gallery tracker is not readable yet; retrying"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("the retry loop returns on every iteration")
}

fn read_tracker(tracker_path: &Path) -> Result<TrackerFile> {
    let text = fs::read_to_string(tracker_path)
        .with_context(|| format!("read NVIDIA gallery tracker {}", tracker_path.display()))?;
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("decode NVIDIA gallery tracker {}", tracker_path.display()))
}

fn infer_gallery_root(entries: &[TrackerEntry]) -> Option<(PathBuf, usize)> {
    let mut roots: BTreeMap<PathBuf, RootStats> = BTreeMap::new();
    for entry in entries {
        if !entry
            .kind
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("image"))
        {
            continue;
        }
        let Some(root) = entry_gallery_root(entry) else {
            continue;
        };
        let stats = roots.entry(root).or_default();
        stats.count += 1;
        let captured = entry
            .date
            .as_deref()
            .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
            .map(|date| date.with_timezone(&Utc));
        if let Some(captured) = captured
            && stats.latest.is_none_or(|latest| captured > latest)
        {
            stats.latest = Some(captured);
        }
    }

    // Prefer the root of the most recent screenshot. If a gallery was moved,
    // old entries may still point at the old folder; recency identifies the
    // folder NVIDIA is currently writing to. Count breaks ties.
    roots
        .into_iter()
        .max_by(|(left_root, left), (right_root, right)| {
            let left_key = (
                left.latest.unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
                left.count,
            );
            let right_key = (
                right.latest.unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
                right.count,
            );
            left_key
                .cmp(&right_key)
                .then_with(|| right_root.cmp(left_root))
        })
        .map(|(root, stats)| (root, stats.count))
}

fn entry_gallery_root(entry: &TrackerEntry) -> Option<PathBuf> {
    let file_path = PathBuf::from(entry.path.as_deref()?);
    let profile = entry.profile_name.as_deref().map(str::trim).unwrap_or("");
    let mut root: Option<PathBuf> = None;
    if !profile.is_empty() {
        // Typical layout: <gallery root>/<profile name>/<screenshot>.
        // Walk ancestors so nested output directories still resolve correctly.
        for ancestor in file_path.ancestors().skip(1) {
            let matches_profile = ancestor
                .file_name()
                .map(|name| name.to_string_lossy().eq_ignore_ascii_case(profile))
                .unwrap_or(false);
            if matches_profile {
                if let Some(parent) = ancestor.parent() {
                    root = Some(parent.to_path_buf());
                }
                break;
            }
        }
    }
    let root = root.or_else(|| file_path.parent()?.parent().map(PathBuf::from))?;
    if !root.is_dir() {
        return None;
    }
    Some(
        fs::canonicalize(&root)
            .map(strip_verbatim_prefix)
            .unwrap_or(root),
    )
}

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

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty() && segment != "." && segment != ".."
}

fn image_extension(path: &str) -> bool {
    Path::new(path)
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|ext| matches!(ext.as_str(), "png" | "jpg" | "jpeg"))
}

/// Files directly inside the gallery root are ignored; captures must live in a
/// profile folder (`<profile>/<image>` or deeper).
pub fn is_gallery_image(relative_path: &str) -> bool {
    let normalized = relative_path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    parts.len() >= 2 && parts.iter().all(|part| valid_segment(part)) && image_extension(&normalized)
}

/// Any non-hidden directory below the gallery root is a profile directory or a
/// nested folder inside one.
pub fn is_gallery_directory(relative_path: &str) -> bool {
    let normalized = relative_path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    !parts.is_empty() && parts.iter().all(|part| valid_segment(part))
}

/// Maps `<profile>/<tail>` to `<sanitized profile>/<tail>` below the Drive
/// `NVIDIA Screenshots` root.
pub fn remote_relative_path(relative_path: &str) -> Option<String> {
    if !is_gallery_image(relative_path) {
        return None;
    }
    let normalized = relative_path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    let (profile, tail) = parts.split_first()?;
    let profile = crate::steam::sanitize_game_name(profile).unwrap_or_else(|| "NVIDIA".to_owned());
    Some(format!("{profile}/{}", tail.join("/")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn write_tracker(path: &Path, entries: serde_json::Value) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let tracker = json!({ "UGC": entries, "apps": [] });
        fs::write(path, serde_json::to_vec_pretty(&tracker).unwrap()).unwrap();
    }

    #[test]
    fn tracker_infers_custom_gallery_root_and_ignores_videos() {
        let base = tempdir().unwrap();
        let root = base.path().join("Nvidia Recordings");
        let profile = root.join("The Witcher 3");
        fs::create_dir_all(&profile).unwrap();
        let image = profile.join("The Witcher 3 Screenshot 2026.07.25 - 01.28.52.07.png");
        fs::write(&image, b"image").unwrap();
        let video = profile.join("The Witcher 3 2026.07.25 - 01.28.52.07.mp4");
        fs::write(&video, b"video").unwrap();

        let tracker = base.path().join("UGCTracker.json");
        write_tracker(
            &tracker,
            json!([
                {
                    "path": image.to_string_lossy(),
                    "type": "image",
                    "profileName": "The Witcher 3",
                    "date": "2026-07-24T20:01:52Z"
                },
                {
                    "path": video.to_string_lossy(),
                    "type": "video",
                    "profileName": "The Witcher 3",
                    "date": "2026-07-25T20:01:52Z"
                }
            ]),
        );

        let (discovered, count) = discover_from_tracker(&tracker).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            discovered,
            fs::canonicalize(&root).map(strip_verbatim_prefix).unwrap()
        );
    }

    #[test]
    fn newest_image_root_wins_when_tracker_contains_old_and_new_locations() {
        let base = tempdir().unwrap();
        let old_root = base.path().join("Old Gallery");
        let new_root = base.path().join("New Gallery");
        fs::create_dir_all(old_root.join("Old Game")).unwrap();
        fs::create_dir_all(new_root.join("Desktop")).unwrap();
        fs::create_dir_all(new_root.join("New Game")).unwrap();

        let tracker = base.path().join("UGCTracker.json");
        write_tracker(
            &tracker,
            json!([
                {
                    "path": old_root.join("Old Game").join("one.png").to_string_lossy(),
                    "type": "image",
                    "profileName": "Old Game",
                    "date": "2026-01-01T10:00:00Z"
                },
                {
                    "path": old_root.join("Old Game").join("two.png").to_string_lossy(),
                    "type": "image",
                    "profileName": "Old Game",
                    "date": "2026-01-02T10:00:00Z"
                },
                {
                    "path": new_root.join("Desktop").join("Desktop Screenshot 2026.07.03 - 17.36.14.64.png").to_string_lossy(),
                    "type": "image",
                    "profileName": "Desktop",
                    "date": "2026-07-03T12:06:15Z"
                },
                {
                    "path": new_root.join("New Game").join("shot.png").to_string_lossy(),
                    "type": "image",
                    "profileName": "New Game",
                    "date": "2026-06-01T12:00:00Z"
                }
            ]),
        );

        let (discovered, count) = discover_from_tracker(&tracker).unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            discovered,
            fs::canonicalize(&new_root)
                .map(strip_verbatim_prefix)
                .unwrap()
        );
    }

    #[test]
    fn corrupt_or_video_only_tracker_is_an_error() {
        let base = tempdir().unwrap();
        let tracker = base.path().join("UGCTracker.json");
        fs::write(&tracker, "{not json").unwrap();
        assert!(discover_from_tracker(&tracker).is_err());

        write_tracker(
            &tracker,
            json!([{ "path": "D:\\Nvidia Recordings\\Desktop\\clip.mp4", "type": "video", "profileName": "Desktop" }]),
        );
        assert!(discover_from_tracker(&tracker).is_err());
    }

    #[test]
    fn manual_override_takes_precedence() {
        let base = tempdir().unwrap();
        let root = base.path().join("Custom NVIDIA");
        fs::create_dir_all(&root).unwrap();
        let info = discover_gallery(Some(&root.to_string_lossy())).unwrap();
        assert_eq!(info.source, "manual");
        assert_eq!(
            info.root,
            fs::canonicalize(&root).map(strip_verbatim_prefix).unwrap()
        );
        assert!(discover_gallery(Some(&base.path().join("missing").to_string_lossy())).is_err());
    }

    #[test]
    fn maps_profile_paths_and_rejects_root_level_or_non_images() {
        assert!(is_gallery_image(
            "The Witcher 3/The Witcher 3 Screenshot 2026.07.25 - 01.28.52.07.png"
        ));
        assert!(is_gallery_image("The Witcher 3/Sub Dir/capture.PNG"));
        assert!(is_gallery_image("Baldur's Gate 3/shot.jpg"));
        assert!(!is_gallery_image("stray.png"));
        assert!(!is_gallery_image("Desktop/clip.mp4"));
        assert!(!is_gallery_image("Desktop/notes.txt"));
        assert!(!is_gallery_image("../Desktop/escape.png"));
        assert!(!is_gallery_image("Desktop/../escape.png"));

        assert!(is_gallery_directory("The Witcher 3"));
        assert!(is_gallery_directory("The Witcher 3/Sub Dir"));
        assert!(!is_gallery_directory("The Witcher 3/../escape"));

        assert_eq!(
            remote_relative_path(
                "The Witcher 3/The Witcher 3 Screenshot 2026.07.25 - 01.28.52.07.png"
            )
            .as_deref(),
            Some("The Witcher 3/The Witcher 3 Screenshot 2026.07.25 - 01.28.52.07.png")
        );
        assert_eq!(
            remote_relative_path("A:B Game/Sub/shot.png").as_deref(),
            Some("A-B Game/Sub/shot.png")
        );
        assert_eq!(
            remote_relative_path("Baldur's Gate 3/shot.jpg").as_deref(),
            Some("Baldur's Gate 3/shot.jpg")
        );
        assert_eq!(
            remote_relative_path("ゲーム/スクリーンショット.png").as_deref(),
            Some("ゲーム/スクリーンショット.png")
        );
        assert_eq!(remote_relative_path("stray.png"), None);
    }
}
