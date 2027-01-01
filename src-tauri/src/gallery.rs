//! Custom `gallery://` protocol used to display local screenshots in the
//! Gallery. Files are served by their upload ID, never by an arbitrary path.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use image::codecs::jpeg::JpegEncoder;
use tauri::http::{Response, StatusCode, Uri, header};

use crate::files;
use crate::service::Service;

const THUMB_WIDTH: u32 = 640;
const THUMB_HEIGHT: u32 = 400;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub fn asset_response(service: &Service, uri: &Uri) -> Response<Vec<u8>> {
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
    let Some(content_type) = content_type_for(&path) else {
        return text_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported image format",
        );
    };
    let wants_thumbnail = uri
        .query()
        .is_some_and(|query| query.split('&').any(|part| part == "thumb=1"));
    if wants_thumbnail && let Some(bytes) = thumbnail_bytes(service, id, &path) {
        return image_response(bytes, "image/jpeg");
    }
    let Ok(bytes) = fs::read(&path) else {
        return text_error(StatusCode::NOT_FOUND, "image file is unavailable");
    };
    image_response(bytes, content_type)
}

fn image_response(bytes: Vec<u8>, content_type: &'static str) -> Response<Vec<u8>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header("x-content-type-options", "nosniff")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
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
    let cache_dir = service.paths.data_dir.join("gallery_thumbs");
    let cache_path = cache_dir.join(format!("{id}-{modified_ms}-{}.jpg", metadata.len()));
    if let Ok(bytes) = fs::read(&cache_path) {
        return Some(bytes);
    }

    let image = image::open(path).ok()?;
    let thumbnail = image.thumbnail(THUMB_WIDTH, THUMB_HEIGHT);
    let mut bytes = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut bytes, 82);
    image::ImageEncoder::write_image(
        encoder,
        thumbnail.as_bytes(),
        thumbnail.width(),
        thumbnail.height(),
        thumbnail.color().into(),
    )
    .ok()?;

    if fs::create_dir_all(&cache_dir).is_ok() {
        let temp = cache_dir.join(format!(
            ".{id}-{}.tmp",
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        if fs::write(&temp, &bytes).is_ok() && fs::rename(&temp, &cache_path).is_err() {
            let _ = fs::remove_file(&temp);
        }
    }
    Some(bytes)
}

fn text_error(status: StatusCode, message: &'static str) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(message.as_bytes().to_vec())
        .expect("build gallery error response")
}

fn content_type_for(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_string_lossy().to_lowercase();
    match extension.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "tif" | "tiff" => Some("image/tiff"),
        "heic" | "heif" => Some("image/heic"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::AppPaths;
    use tempfile::tempdir;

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
        let response = asset_response(&service, &uri);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/jpeg"
        );
        assert_eq!(response.body(), &first);
        let second = thumbnail_bytes(&service, job_id, &source).unwrap();
        assert_eq!(first, second);
        let decoded = image::load_from_memory(&first).unwrap();
        assert!(decoded.width() <= THUMB_WIDTH);
        assert!(decoded.height() <= THUMB_HEIGHT);
    }
}
