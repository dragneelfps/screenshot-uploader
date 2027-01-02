//! Custom `gallery://` protocol used to display local screenshots in the
//! Gallery. Files are served by their upload ID, never by an arbitrary path.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use tauri::http::{HeaderMap, Response, StatusCode, Uri, header};

use crate::files;
use crate::service::Service;

const APP_ORIGINS: [&str; 3] = [
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];
const DEV_ORIGINS: [&str; 2] = ["http://127.0.0.1:1420", "http://localhost:1420"];
const THUMB_WIDTH: u32 = 640;
const THUMB_HEIGHT: u32 = 400;
const THUMB_MAX_DIMENSION: u32 = 16_384;
const THUMB_CACHE_DIR: &str = "gallery_thumbs";
pub const THUMBNAIL_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const THUMBNAIL_CACHE_MAX_AGE_DAYS: u64 = 30;
pub const THUMBNAIL_CACHE_MAX_AGE: Duration =
    Duration::from_secs(THUMBNAIL_CACHE_MAX_AGE_DAYS * 24 * 60 * 60);
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThumbnailPruneStats {
    pub removed: u64,
    pub freed_bytes: u64,
}

/// Gallery requests are only accepted from the app's own webview origins.
/// Localhost dev origins are allowed only in debug builds.
fn is_allowed_gallery_origin(origin: &str, allow_dev: bool) -> bool {
    APP_ORIGINS
        .iter()
        .chain(DEV_ORIGINS.iter().filter(|_| allow_dev))
        .any(|allowed| allowed.eq_ignore_ascii_case(origin))
}

fn url_origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    let mut origin = format!(
        "{}://{}",
        url.scheme().to_ascii_lowercase(),
        host.to_ascii_lowercase()
    );
    if let Some(port) = url.port() {
        origin.push_str(&format!(":{port}"));
    }
    Some(origin)
}

fn request_origin_allowed(headers: &HeaderMap, allow_dev: bool) -> bool {
    for value in headers.get_all(header::ORIGIN) {
        let Ok(origin) = value.to_str() else {
            return false;
        };
        if !is_allowed_gallery_origin(origin.trim(), allow_dev) {
            return false;
        }
    }
    for value in headers.get_all(header::REFERER) {
        let Ok(referer) = value.to_str() else {
            return false;
        };
        let Some(origin) = url_origin(referer) else {
            return false;
        };
        if !is_allowed_gallery_origin(&origin, allow_dev) {
            return false;
        }
    }
    true
}

pub fn asset_response(service: &Service, uri: &Uri, headers: &HeaderMap) -> Response<Vec<u8>> {
    if !request_origin_allowed(headers, cfg!(debug_assertions)) {
        return text_error(StatusCode::FORBIDDEN, "origin not allowed");
    }
    let Some(id) = uri
        .path()
        .trim_matches('/')
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
    else {
        return text_error(StatusCode::BAD_REQUEST, "invalid gallery asset id");
    };

    let local_path = match service.uploads.upload_local_path(id) {
        Ok(Some(path)) => path,
        _ => return text_error(StatusCode::NOT_FOUND, "gallery item not found"),
    };
    let path = files::clean_path(Path::new(&local_path));
    let Some(format) = crate::formats::format_for_path(&path) else {
        return text_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported image format",
        );
    };
    let wants_thumbnail = uri
        .query()
        .is_some_and(|query| query.split('&').any(|part| part == "thumb=1"));
    if wants_thumbnail || !format.webview_renderable {
        // Never fall back to full-resolution original bytes when a thumbnail
        // cannot be decoded: the browser fallback UI handles the error response
        // without loading an unrenderable or unexpectedly large file.
        return match thumbnail_bytes(service, id, &path) {
            Some(bytes) => image_response(bytes, "image/jpeg"),
            None => text_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "image preview could not be decoded",
            ),
        };
    }
    let Ok(bytes) = fs::read(&path) else {
        return text_error(StatusCode::NOT_FOUND, "image file is unavailable");
    };
    image_response(bytes, format.content_type)
}

fn image_response(bytes: Vec<u8>, content_type: &'static str) -> Response<Vec<u8>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        // Screenshots are private local files. Preventing WebView disk caching
        // keeps copies out of the browser cache; thumbnails have their own cache.
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .header("referrer-policy", "no-referrer")
        .body(bytes)
        .unwrap_or_else(|_| text_error(StatusCode::INTERNAL_SERVER_ERROR, "response error"))
}

fn thumbnail_bytes(service: &Service, id: i64, path: &Path) -> Option<Vec<u8>> {
    let metadata = fs::metadata(path).ok()?;
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let cache_dir = thumbnail_cache_dir(&service.paths.data_dir);
    let cache_path = cache_dir.join(format!("{id}-{modified_ms}-{}.jpg", metadata.len()));
    if let Ok(bytes) = fs::read(&cache_path) {
        return Some(bytes);
    }

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(THUMB_MAX_DIMENSION);
    limits.max_image_height = Some(THUMB_MAX_DIMENSION);
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let mut reader = reader;
    reader.limits(limits);
    let image = reader.decode().ok()?;
    // JPEG encoding requires RGB data; alpha/16-bit decoded formats (GIF, WebP,
    // TIFF, PNG with alpha) must be flattened first.
    let thumbnail = image.thumbnail(THUMB_WIDTH, THUMB_HEIGHT).to_rgb8();
    let mut bytes = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut bytes, 82);
    image::ImageEncoder::write_image(
        encoder,
        thumbnail.as_raw(),
        thumbnail.width(),
        thumbnail.height(),
        image::ColorType::Rgb8.into(),
    )
    .ok()?;

    if fs::create_dir_all(&cache_dir).is_ok() {
        let temp = cache_dir.join(format!(
            ".{id}-{}.tmp",
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let written = fs::write(&temp, &bytes).is_ok();
        let renamed = written && fs::rename(&temp, &cache_path).is_ok();
        if !renamed {
            let _ = fs::remove_file(&temp);
        } else {
            remove_superseded_thumbnails(&cache_dir, id, &cache_path);
        }
    }
    Some(bytes)
}

pub fn thumbnail_cache_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(THUMB_CACHE_DIR)
}

fn filename_job_id(name: &str) -> Option<i64> {
    let name = name.strip_prefix('.').unwrap_or(name);
    let (id, _) = name.split_once('-')?;
    id.parse::<i64>().ok().filter(|id| *id > 0)
}

fn thumbnail_job_id(name: &str) -> Option<i64> {
    if name.starts_with('.') || !name.ends_with(".jpg") {
        return None;
    }
    filename_job_id(name)
}

fn remove_superseded_thumbnails(cache_dir: &Path, job_id: i64, keep: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let keep_name = keep.file_name();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name() == keep_name || !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if filename_job_id(name) == Some(job_id) {
            let _ = fs::remove_file(path);
        }
    }
}

/// Removes all cached thumbnails belonging to the given upload job IDs.
/// Returns the number of files removed.
pub fn remove_thumbnails_for_jobs(data_dir: &Path, job_ids: &HashSet<i64>) -> u64 {
    if job_ids.is_empty() {
        return 0;
    }
    let dir = thumbnail_cache_dir(data_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if filename_job_id(name).is_some_and(|id| job_ids.contains(&id))
            && fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Deletes every file in the thumbnail cache directory. Missing cache
/// directories are treated as empty.
pub fn clear_thumbnail_cache(data_dir: &Path) -> Result<(u64, u64)> {
    let dir = thumbnail_cache_dir(data_dir);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
    };
    let mut removed = 0u64;
    let mut freed = 0u64;
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).with_context(|| format!("stat {}", path.display()))?;
        if metadata.is_dir() {
            fs::remove_dir_all(&path).with_context(|| format!("remove {}", path.display()))?;
        } else {
            fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        }
        removed += 1;
        freed = freed.saturating_add(metadata.len());
    }
    Ok((removed, freed))
}

/// Prunes temporary, malformed, orphaned, expired, and least-recently-used
/// thumbnails so the cache stays within its configured size and age limits.
pub fn prune_thumbnail_cache(
    data_dir: &Path,
    valid_job_ids: &HashSet<i64>,
    now: SystemTime,
) -> ThumbnailPruneStats {
    prune_thumbnail_cache_with_limits(
        &thumbnail_cache_dir(data_dir),
        valid_job_ids,
        THUMBNAIL_CACHE_MAX_BYTES,
        THUMBNAIL_CACHE_MAX_AGE,
        now,
    )
}

fn prune_thumbnail_cache_with_limits(
    dir: &Path,
    valid_job_ids: &HashSet<i64>,
    max_bytes: u64,
    max_age: Duration,
    now: SystemTime,
) -> ThumbnailPruneStats {
    let Ok(entries) = fs::read_dir(dir) else {
        return ThumbnailPruneStats::default();
    };
    let mut stats = ThumbnailPruneStats::default();
    let mut retained: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let size = metadata.len();
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        let expired = now.duration_since(modified).is_ok_and(|age| age > max_age);
        let orphan = thumbnail_job_id(name).is_none_or(|id| !valid_job_ids.contains(&id));
        if expired || orphan {
            if fs::remove_file(&path).is_ok() {
                stats.removed += 1;
                stats.freed_bytes = stats.freed_bytes.saturating_add(size);
            }
            continue;
        }
        retained.push((path, size, modified));
    }

    let mut total_bytes: u64 = retained.iter().map(|(_, size, _)| *size).sum();
    if total_bytes > max_bytes {
        retained.sort_by(|left, right| left.2.cmp(&right.2).then_with(|| left.0.cmp(&right.0)));
        for (path, size, _) in retained {
            if total_bytes <= max_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(size);
                stats.removed += 1;
                stats.freed_bytes = stats.freed_bytes.saturating_add(size);
            }
        }
    }
    stats
}

fn text_error(status: StatusCode, message: &'static str) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .header("referrer-policy", "no-referrer")
        .body(message.as_bytes().to_vec())
        .expect("build gallery error response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::AppPaths;
    use tempfile::tempdir;

    fn write_with_mtime(path: &Path, bytes: &[u8], modified: SystemTime) {
        fs::write(path, bytes).unwrap();
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }

    #[test]
    fn creates_cached_jpeg_thumbnails() {
        let dir = tempdir().unwrap();
        let service = Service::new(
            AppPaths::from_roots(dir.path().join("config"), dir.path().join("data")).unwrap(),
        )
        .unwrap();
        let source = dir.path().join("shot.png");
        let image = image::RgbImage::from_fn(1400, 900, |x, y| {
            image::Rgb([(x % 255) as u8, (y % 255) as u8, 120])
        });
        image.save(&source).unwrap();

        service
            .uploads
            .enqueue(
                "cfg",
                source.to_string_lossy().as_ref(),
                "shot.png",
                "fp",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let job_id = service.uploads.gallery_records(1).unwrap()[0].id;

        let first = thumbnail_bytes(&service, job_id, &source).unwrap();
        assert!(first.starts_with(&[0xFF, 0xD8]));
        assert!(
            service
                .paths
                .data_dir
                .join("gallery_thumbs")
                .read_dir()
                .unwrap()
                .next()
                .is_some()
        );
        let uri = format!("http://gallery.localhost/{job_id}?thumb=1")
            .parse::<Uri>()
            .unwrap();
        let response = asset_response(&service, &uri, &HeaderMap::new());
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/jpeg"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(
            response.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(
            response.headers().get("referrer-policy").unwrap(),
            "no-referrer"
        );
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
        assert_eq!(response.body(), &first);
        let full_uri = format!("http://gallery.localhost/{job_id}")
            .parse::<Uri>()
            .unwrap();
        let full_response = asset_response(&service, &full_uri, &HeaderMap::new());
        assert_eq!(
            full_response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let second = thumbnail_bytes(&service, job_id, &source).unwrap();
        assert_eq!(first, second);
        let decoded = image::load_from_memory(&first).unwrap();
        assert!(decoded.width() <= THUMB_WIDTH);
        assert!(decoded.height() <= THUMB_HEIGHT);
    }

    #[test]
    fn creates_jpeg_thumbnails_for_every_supported_format() {
        let dir = tempdir().unwrap();
        let service = Service::new(
            AppPaths::from_roots(dir.path().join("config"), dir.path().join("data")).unwrap(),
        )
        .unwrap();
        for extension in ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"] {
            let relative = format!("shot.{extension}");
            let source = dir.path().join(&relative);
            image::RgbImage::from_fn(320, 200, |x, y| {
                image::Rgb([(x % 255) as u8, (y % 255) as u8, 90])
            })
            .save(&source)
            .unwrap();
            service
                .uploads
                .enqueue(
                    "cfg",
                    source.to_string_lossy().as_ref(),
                    &relative,
                    &relative,
                    "md5",
                    "",
                    "Screenshots",
                )
                .unwrap();
            let job_id = service
                .uploads
                .gallery_records(100)
                .unwrap()
                .into_iter()
                .find(|record| record.relative_path == relative)
                .unwrap()
                .id;
            let uri = format!("http://gallery.localhost/{job_id}?thumb=1")
                .parse::<Uri>()
                .unwrap();
            let response = asset_response(&service, &uri, &HeaderMap::new());
            assert_eq!(response.status(), StatusCode::OK, "format {extension}");
            assert_eq!(
                response.headers().get(header::CONTENT_TYPE).unwrap(),
                "image/jpeg",
                "format {extension}"
            );
            assert!(
                response.body().starts_with(&[0xFF, 0xD8]),
                "format {extension}"
            );
            let decoded = image::load_from_memory(response.body()).unwrap();
            assert!(decoded.width() <= THUMB_WIDTH);
            assert!(decoded.height() <= THUMB_HEIGHT);

            let full_uri = format!("http://gallery.localhost/{job_id}")
                .parse::<Uri>()
                .unwrap();
            let full_response = asset_response(&service, &full_uri, &HeaderMap::new());
            assert_eq!(full_response.status(), StatusCode::OK);
            let expected_type = if extension.starts_with("tif") {
                "image/jpeg"
            } else {
                crate::formats::format_for_path(&source)
                    .unwrap()
                    .content_type
            };
            assert_eq!(
                full_response.headers().get(header::CONTENT_TYPE).unwrap(),
                expected_type,
                "full response format {extension}"
            );
        }
    }

    #[test]
    fn thumbnail_requests_fail_instead_of_serving_full_originals() {
        let dir = tempdir().unwrap();
        let service = Service::new(
            AppPaths::from_roots(dir.path().join("config"), dir.path().join("data")).unwrap(),
        )
        .unwrap();

        let heic = dir.path().join("shot.heic");
        fs::write(&heic, b"heic-original-bytes").unwrap();
        service
            .uploads
            .enqueue(
                "cfg",
                heic.to_string_lossy().as_ref(),
                "shot.heic",
                "heic",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let heic_id = service
            .uploads
            .gallery_records(100)
            .unwrap()
            .into_iter()
            .find(|record| record.relative_path == "shot.heic")
            .unwrap()
            .id;
        let uri = format!("http://gallery.localhost/{heic_id}?thumb=1")
            .parse::<Uri>()
            .unwrap();
        let response = asset_response(&service, &uri, &HeaderMap::new());
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_ne!(response.body(), b"heic-original-bytes");

        let corrupt = dir.path().join("corrupt.png");
        fs::write(&corrupt, b"not-a-png").unwrap();
        service
            .uploads
            .enqueue(
                "cfg",
                corrupt.to_string_lossy().as_ref(),
                "corrupt.png",
                "corrupt",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let corrupt_id = service
            .uploads
            .gallery_records(100)
            .unwrap()
            .into_iter()
            .find(|record| record.relative_path == "corrupt.png")
            .unwrap()
            .id;
        let uri = format!("http://gallery.localhost/{corrupt_id}?thumb=1")
            .parse::<Uri>()
            .unwrap();
        let response = asset_response(&service, &uri, &HeaderMap::new());
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response.body(), b"image preview could not be decoded");

        let oversized = dir.path().join("wide.png");
        image::RgbImage::from_pixel(THUMB_MAX_DIMENSION + 1, 1, image::Rgb([1, 2, 3]))
            .save(&oversized)
            .unwrap();
        service
            .uploads
            .enqueue(
                "cfg",
                oversized.to_string_lossy().as_ref(),
                "wide.png",
                "wide",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let oversized_id = service
            .uploads
            .gallery_records(100)
            .unwrap()
            .into_iter()
            .find(|record| record.relative_path == "wide.png")
            .unwrap()
            .id;
        let uri = format!("http://gallery.localhost/{oversized_id}?thumb=1")
            .parse::<Uri>()
            .unwrap();
        let response = asset_response(&service, &uri, &HeaderMap::new());
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn failed_thumbnails_are_not_cached_and_can_be_retried_after_write() {
        let dir = tempdir().unwrap();
        let service = Service::new(
            AppPaths::from_roots(dir.path().join("config"), dir.path().join("data")).unwrap(),
        )
        .unwrap();
        let source = dir.path().join("partial.png");
        fs::write(&source, b"still-being-written").unwrap();
        service
            .uploads
            .enqueue(
                "cfg",
                source.to_string_lossy().as_ref(),
                "partial.png",
                "partial",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let job_id = service.uploads.gallery_records(1).unwrap()[0].id;
        let cache_dir = thumbnail_cache_dir(&service.paths.data_dir);
        let uri = format!("http://gallery.localhost/{job_id}?thumb=1")
            .parse::<Uri>()
            .unwrap();

        let first = asset_response(&service, &uri, &HeaderMap::new());
        assert_eq!(first.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            !cache_dir.exists() || fs::read_dir(&cache_dir).unwrap().next().is_none(),
            "failed thumbnails must not create cache entries"
        );

        // Once the file is complete, the same job ID succeeds because failures
        // were never cached in the first place.
        image::RgbImage::from_fn(640, 360, |x, y| {
            image::Rgb([(x % 255) as u8, (y % 255) as u8, 42])
        })
        .save(&source)
        .unwrap();
        let retried = asset_response(&service, &uri, &HeaderMap::new());
        assert_eq!(retried.status(), StatusCode::OK);
        assert!(retried.body().starts_with(&[0xFF, 0xD8]));
        assert!(cache_dir.read_dir().unwrap().next().is_some());
    }

    #[test]
    fn gallery_requests_validate_origin_and_referer() {
        let dir = tempdir().unwrap();
        let service = Service::new(
            AppPaths::from_roots(dir.path().join("config"), dir.path().join("data")).unwrap(),
        )
        .unwrap();
        let source = dir.path().join("shot.png");
        image::RgbImage::from_pixel(64, 48, image::Rgb([10, 20, 30]))
            .save(&source)
            .unwrap();
        service
            .uploads
            .enqueue(
                "cfg",
                source.to_string_lossy().as_ref(),
                "shot.png",
                "fp",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let job_id = service.uploads.gallery_records(1).unwrap()[0].id;
        let uri = format!("http://gallery.localhost/{job_id}?thumb=1")
            .parse::<Uri>()
            .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, "http://tauri.localhost".parse().unwrap());
        let response = asset_response(&service, &uri, &headers);
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );

        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, "tauri://localhost".parse().unwrap());
        assert_eq!(
            asset_response(&service, &uri, &headers).status(),
            StatusCode::OK
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            header::REFERER,
            format!("tauri://localhost/index.html?job={job_id}")
                .parse()
                .unwrap(),
        );
        assert_eq!(
            asset_response(&service, &uri, &headers).status(),
            StatusCode::OK
        );

        for origin in [
            "https://evil.example",
            "null",
            "http://tauri.localhost.evil.example",
            "http://127.0.0.1:9999",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ORIGIN, origin.parse().unwrap());
            let response = asset_response(&service, &uri, &headers);
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "origin {origin}");
            assert!(
                response
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none()
            );
            assert_eq!(
                response.headers().get("referrer-policy").unwrap(),
                "no-referrer"
            );
            assert_eq!(
                response.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            header::REFERER,
            "https://evil.example/page".parse().unwrap(),
        );
        assert_eq!(
            asset_response(&service, &uri, &headers).status(),
            StatusCode::FORBIDDEN
        );

        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, "http://tauri.localhost".parse().unwrap());
        headers.insert(header::REFERER, "https://evil.example/".parse().unwrap());
        assert_eq!(
            asset_response(&service, &uri, &headers).status(),
            StatusCode::FORBIDDEN
        );

        assert!(is_allowed_gallery_origin("http://127.0.0.1:1420", true));
        assert!(!is_allowed_gallery_origin("http://127.0.0.1:1420", false));
        assert!(is_allowed_gallery_origin("tauri://localhost", false));
        assert!(!is_allowed_gallery_origin("https://evil.example", true));
    }

    #[test]
    fn writing_a_new_thumbnail_removes_superseded_files_and_temps() {
        let dir = tempdir().unwrap();
        let service = Service::new(
            AppPaths::from_roots(dir.path().join("config"), dir.path().join("data")).unwrap(),
        )
        .unwrap();
        let source = dir.path().join("shot.png");
        image::RgbImage::from_pixel(200, 120, image::Rgb([10, 20, 30]))
            .save(&source)
            .unwrap();
        service
            .uploads
            .enqueue(
                "cfg",
                source.to_string_lossy().as_ref(),
                "shot.png",
                "fp",
                "md5",
                "",
                "Screenshots",
            )
            .unwrap();
        let job_id = service.uploads.gallery_records(1).unwrap()[0].id;
        let cache_dir = thumbnail_cache_dir(&service.paths.data_dir);
        fs::create_dir_all(&cache_dir).unwrap();
        let superseded = cache_dir.join(format!("{job_id}-1-1.jpg"));
        let unrelated = cache_dir.join("999-1-1.jpg");
        let temp = cache_dir.join(format!(".{job_id}-99.tmp"));
        fs::write(&superseded, b"old").unwrap();
        fs::write(&unrelated, b"other").unwrap();
        fs::write(&temp, b"partial").unwrap();

        let bytes = thumbnail_bytes(&service, job_id, &source).unwrap();
        assert!(!bytes.is_empty());
        assert!(!superseded.exists());
        assert!(!temp.exists());
        assert!(unrelated.exists());
        let current = cache_dir.join(format!(
            "{job_id}-{}-{}.jpg",
            fs::metadata(&source)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
            fs::metadata(&source).unwrap().len()
        ));
        assert!(current.exists());
    }

    #[test]
    fn pruning_removes_temporary_orphaned_and_expired_thumbnails() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let cache_dir = thumbnail_cache_dir(&data_dir);
        fs::create_dir_all(&cache_dir).unwrap();
        let now = SystemTime::now();
        let recent = now - Duration::from_secs(60);
        let old = now - THUMBNAIL_CACHE_MAX_AGE - Duration::from_secs(60);
        write_with_mtime(&cache_dir.join("1-10-3.jpg"), b"valid", recent);
        write_with_mtime(&cache_dir.join("2-10-3.jpg"), b"orphan", recent);
        write_with_mtime(&cache_dir.join("3-10-3.jpg"), b"expired", old);
        write_with_mtime(&cache_dir.join(".1-1.tmp"), b"temp", recent);
        write_with_mtime(&cache_dir.join("not-a-thumb.jpg"), b"bad", recent);

        let valid = HashSet::from([1, 3]);
        let stats = prune_thumbnail_cache(&data_dir, &valid, now);
        assert_eq!(stats.removed, 4);
        assert!(cache_dir.join("1-10-3.jpg").exists());
        assert!(!cache_dir.join("2-10-3.jpg").exists());
        assert!(!cache_dir.join("3-10-3.jpg").exists());
        assert!(!cache_dir.join(".1-1.tmp").exists());
        assert!(!cache_dir.join("not-a-thumb.jpg").exists());
    }

    #[test]
    fn pruning_enforces_size_cap_by_removing_oldest_thumbnails() {
        let dir = tempdir().unwrap();
        let cache_dir = dir.path().join("gallery_thumbs");
        fs::create_dir_all(&cache_dir).unwrap();
        let now = SystemTime::now();
        let day = Duration::from_secs(24 * 60 * 60);
        write_with_mtime(&cache_dir.join("1-1-1.jpg"), &[1u8; 100], now - day * 3);
        write_with_mtime(&cache_dir.join("2-1-1.jpg"), &[2u8; 100], now - day * 2);
        write_with_mtime(&cache_dir.join("3-1-1.jpg"), &[3u8; 100], now - day);
        let valid = HashSet::from([1, 2, 3]);

        let stats = prune_thumbnail_cache_with_limits(
            &cache_dir,
            &valid,
            150,
            THUMBNAIL_CACHE_MAX_AGE,
            now,
        );
        assert_eq!(stats.removed, 2);
        assert_eq!(stats.freed_bytes, 200);
        assert!(!cache_dir.join("1-1-1.jpg").exists());
        assert!(!cache_dir.join("2-1-1.jpg").exists());
        assert!(cache_dir.join("3-1-1.jpg").exists());
    }

    #[test]
    fn removing_job_thumbnails_only_touches_matching_jobs() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let cache_dir = thumbnail_cache_dir(&data_dir);
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(cache_dir.join("1-10-3.jpg"), b"one").unwrap();
        fs::write(cache_dir.join("10-10-3.jpg"), b"ten").unwrap();
        fs::write(cache_dir.join(".1-2.tmp"), b"temp").unwrap();
        fs::write(cache_dir.join("2-10-3.jpg"), b"two").unwrap();

        let removed = remove_thumbnails_for_jobs(&data_dir, &HashSet::from([1]));
        assert_eq!(removed, 2);
        assert!(!cache_dir.join("1-10-3.jpg").exists());
        assert!(!cache_dir.join(".1-2.tmp").exists());
        assert!(cache_dir.join("10-10-3.jpg").exists());
        assert!(cache_dir.join("2-10-3.jpg").exists());

        let (cleared, freed) = clear_thumbnail_cache(&data_dir).unwrap();
        assert_eq!(cleared, 2);
        assert_eq!(freed, 6);
        assert_eq!(fs::read_dir(&cache_dir).unwrap().count(), 0);
        assert_eq!(clear_thumbnail_cache(&data_dir).unwrap(), (0, 0));
    }
}
