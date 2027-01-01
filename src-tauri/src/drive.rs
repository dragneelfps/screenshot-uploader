use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, LOCATION, RETRY_AFTER};
use reqwest::{Client, Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::time::sleep;
use tokio_util::io::ReaderStream;
use url::Url;

use crate::config;
use crate::credentials::{CredentialStore, OAuthToken};
use crate::oauth::{self, OAuthError};
use crate::oauth_config::ResolvedClient;

const GOOGLE_API: &str = "https://www.googleapis.com";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const STREAM_CHUNK_SIZE: usize = 256 * 1024;
const PROGRESS_STEP_BYTES: u64 = 256 * 1024;
const MAX_SESSION_RESTARTS: usize = 3;
const INLINE_RETRIES: u32 = 3;
const MAX_INLINE_BACKOFF: Duration = Duration::from_secs(8);

#[derive(Debug, Error, Clone)]
pub enum DriveError {
    #[error("{0}")]
    Transient(String),
    #[error("{message}")]
    RateLimited {
        message: String,
        retry_after: Option<Duration>,
        daily: bool,
    },
    #[error("{0}")]
    AuthRequired(String),
    #[error("{0}")]
    QuotaExceeded(String),
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Blocked(String),
    #[error("{message}")]
    Permanent {
        message: String,
        status: Option<u16>,
    },
}

impl DriveError {
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Permanent {
                status: Some(404),
                ..
            }
        )
    }

    fn is_session_expired(&self) -> bool {
        matches!(
            self,
            Self::Permanent {
                status: Some(400 | 404),
                ..
            }
        )
    }
}

impl From<OAuthError> for DriveError {
    fn from(value: OAuthError) -> Self {
        match value {
            OAuthError::AuthRequired(message) => Self::AuthRequired(message),
            OAuthError::Transient(message) => Self::Transient(message),
            OAuthError::ClientConfig(message) => Self::Config(message),
        }
    }
}

/// Called with `(bytes_uploaded, bytes_total)` as the request body is streamed.
pub type UploadProgress = Arc<dyn Fn(u64, u64) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct UploadRequest {
    pub local_path: PathBuf,
    /// Path below the configured Drive root. Ordinary folders use the local
    /// relative path; Steam maps `<AppID>/screenshots/<file>` to
    /// `<Game Name> [AppID]/<file>`.
    pub remote_relative_path: String,
    pub remote_root: String,
    pub remote_file_id: String,
}

#[derive(Debug, Clone)]
pub struct UploadResult {
    pub remote_file_id: String,
}

pub struct DriveClient {
    http: Client,
    oauth: ResolvedClient,
    credentials: Arc<CredentialStore>,
    credential_key: String,
    token: Mutex<OAuthToken>,
    refresh_lock: Mutex<()>,
    folders: Mutex<HashMap<String, String>>,
}

impl DriveClient {
    pub fn new(
        http: Client,
        oauth: ResolvedClient,
        token: OAuthToken,
        credential_key: String,
        credentials: Arc<CredentialStore>,
    ) -> Self {
        Self {
            http,
            oauth,
            credentials,
            credential_key,
            token: Mutex::new(token),
            refresh_lock: Mutex::new(()),
            folders: Mutex::new(HashMap::new()),
        }
    }

    pub async fn test(&self) -> Result<(), DriveError> {
        let url = files_url(None, &[("pageSize", "1"), ("fields", "files(id)")]);
        self.request_json(Method::GET, &url, None).await.map(|_| ())
    }

    pub async fn upload(
        &self,
        request: &UploadRequest,
        on_progress: UploadProgress,
    ) -> Result<UploadResult, DriveError> {
        let metadata = tokio::fs::metadata(&request.local_path)
            .await
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    DriveError::Permanent {
                        message: format!(
                            "source file no longer exists: {}",
                            request.local_path.display()
                        ),
                        status: None,
                    }
                } else {
                    DriveError::Transient(format!("access {}: {err}", request.local_path.display()))
                }
            })?;
        if !metadata.is_file() {
            return Err(DriveError::Permanent {
                message: format!(
                    "source path is not a regular file: {}",
                    request.local_path.display()
                ),
                status: None,
            });
        }
        let size = metadata.len();
        let mime_type = mime_type_for_path(&request.local_path);
        let normalized = request.remote_relative_path.replace('\\', "/");
        let (dir, name) = match normalized.rsplit_once('/') {
            Some((dir, name)) => (dir, name),
            None => ("", normalized.as_str()),
        };
        if name.is_empty() {
            return Err(DriveError::Permanent {
                message: format!("invalid relative path: {}", request.remote_relative_path),
                status: None,
            });
        }

        let folder_id = self.destination_folder(&request.remote_root, dir).await?;
        let mut remote_id = request.remote_file_id.clone();
        if remote_id.is_empty() {
            remote_id = self.find_file(&folder_id, name).await?;
        }

        let mut use_update = !remote_id.is_empty();
        let mut restarts = 0usize;
        loop {
            let start = if use_update {
                self.start_session(&remote_id, name, mime_type, size).await
            } else {
                self.start_session_for_create(&folder_id, name, mime_type, size)
                    .await
            };
            let session = match start {
                Ok(session) => session,
                Err(err) if use_update && err.is_not_found() => {
                    // The previously recorded file was deleted in Drive. Recreate it below.
                    use_update = false;
                    continue;
                }
                Err(err) => return Err(err),
            };
            match self
                .put_upload(
                    &session,
                    &request.local_path,
                    size,
                    mime_type,
                    Arc::clone(&on_progress),
                )
                .await
            {
                Ok(result) => return Ok(result),
                Err(err) if err.is_session_expired() => {
                    if restarts >= MAX_SESSION_RESTARTS {
                        return Err(DriveError::Transient(format!(
                            "Google Drive upload session expired repeatedly: {err}"
                        )));
                    }
                    // A resumable session can expire or be invalidated; start a new one.
                    restarts += 1;
                    tracing::debug!(
                        path = %request.local_path.display(),
                        restart = restarts,
                        error = %err,
                        "restarting Google Drive upload session"
                    );
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Resolves the configured remote root folder in Google Drive, creating it
    /// when it does not exist yet, and returns its browser URL.
    pub async fn folder_link(&self, remote_root: &str) -> Result<String, DriveError> {
        let folder_id = self.destination_folder(remote_root, "").await?;
        Ok(drive_folder_url(&folder_id))
    }

    async fn access_token(&self, rejected: Option<&str>) -> Result<String, DriveError> {
        if rejected.is_none() {
            let token = self.token.lock().await;
            if !token.needs_refresh() {
                return Ok(token.access_token.clone());
            }
        }
        let _refresh_guard = self.refresh_lock.lock().await;
        {
            let token = self.token.lock().await;
            let rejected_is_current =
                rejected.is_some_and(|rejected| token.access_token == rejected);
            if !token.needs_refresh() && !rejected_is_current {
                return Ok(token.access_token.clone());
            }
        }
        let refresh_token = self.token.lock().await.refresh_token.clone();
        let mut updated = oauth::refresh_access_token(&self.http, &self.oauth, &refresh_token)
            .await
            .map_err(DriveError::from)?;
        {
            let mut token = self.token.lock().await;
            if updated.refresh_token.is_empty() {
                updated.refresh_token = token.refresh_token.clone();
            }
            *token = updated.clone();
        }
        self.credentials
            .save(&self.credential_key, &updated)
            .map_err(|err| {
                DriveError::Transient(format!("save refreshed Google credentials: {err}"))
            })?;
        Ok(updated.access_token.clone())
    }

    async fn request_json(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, HeaderMap, Value), DriveError> {
        let mut rejected: Option<String> = None;
        let mut unauthorized_retried = false;
        let mut retries: u32 = 0;
        loop {
            let token = self.access_token(rejected.as_deref()).await?;
            let mut builder = self.http.request(method.clone(), url).bearer_auth(&token);
            if let Some(body) = body {
                builder = builder.json(body);
            }
            let response = match builder.send().await {
                Ok(response) => response,
                Err(err) => {
                    let error =
                        DriveError::Transient(format!("Google Drive request failed: {err}"));
                    if let Some(delay) = inline_retry_delay(&error, retries) {
                        retries += 1;
                        sleep(delay).await;
                        continue;
                    }
                    return Err(error);
                }
            };
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = match response.bytes().await {
                Ok(bytes) => bytes,
                Err(err) => {
                    let error = DriveError::Transient(format!("read Google Drive response: {err}"));
                    if let Some(delay) = inline_retry_delay(&error, retries) {
                        retries += 1;
                        sleep(delay).await;
                        continue;
                    }
                    return Err(error);
                }
            };
            if status == StatusCode::UNAUTHORIZED && !unauthorized_retried {
                unauthorized_retried = true;
                rejected = Some(token);
                continue;
            }
            if !status.is_success() {
                let error = classify_response(status, &headers, &bytes);
                if let Some(delay) = inline_retry_delay(&error, retries) {
                    retries += 1;
                    sleep(delay).await;
                    continue;
                }
                return Err(error);
            }
            let value = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).map_err(|err| {
                    DriveError::Transient(format!("decode Google Drive response: {err}"))
                })?
            };
            return Ok((status, headers, value));
        }
    }

    async fn start_session(
        &self,
        remote_id: &str,
        name: &str,
        mime_type: &str,
        size: u64,
    ) -> Result<String, DriveError> {
        let url = upload_url(Some(remote_id));
        let metadata = json!({ "name": name, "mimeType": mime_type });
        self.start_session_request(session_http_method(true), &url, &metadata, mime_type, size)
            .await
    }

    async fn start_session_for_create(
        &self,
        folder_id: &str,
        name: &str,
        mime_type: &str,
        size: u64,
    ) -> Result<String, DriveError> {
        let url = upload_url(None);
        let metadata = json!({ "name": name, "mimeType": mime_type, "parents": [folder_id] });
        self.start_session_request(session_http_method(false), &url, &metadata, mime_type, size)
            .await
    }

    async fn start_session_request(
        &self,
        method: Method,
        url: &str,
        metadata: &Value,
        mime_type: &str,
        size: u64,
    ) -> Result<String, DriveError> {
        let mut rejected: Option<String> = None;
        let mut unauthorized_retried = false;
        let mut retries: u32 = 0;
        loop {
            let token = self.access_token(rejected.as_deref()).await?;
            let response = match self
                .http
                .request(method.clone(), url)
                .bearer_auth(&token)
                .header(CONTENT_TYPE, "application/json; charset=UTF-8")
                .header("X-Upload-Content-Type", mime_type)
                .header("X-Upload-Content-Length", size.to_string())
                .json(metadata)
                .send()
                .await
            {
                Ok(response) => response,
                Err(err) => {
                    let error = DriveError::Transient(format!("start Google Drive upload: {err}"));
                    if let Some(delay) = inline_retry_delay(&error, retries) {
                        retries += 1;
                        sleep(delay).await;
                        continue;
                    }
                    return Err(error);
                }
            };
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = match response.bytes().await {
                Ok(bytes) => bytes,
                Err(err) => {
                    let error =
                        DriveError::Transient(format!("read Google Drive upload session: {err}"));
                    if let Some(delay) = inline_retry_delay(&error, retries) {
                        retries += 1;
                        sleep(delay).await;
                        continue;
                    }
                    return Err(error);
                }
            };
            if status == StatusCode::UNAUTHORIZED && !unauthorized_retried {
                unauthorized_retried = true;
                rejected = Some(token);
                continue;
            }
            if !status.is_success() {
                let error = classify_response(status, &headers, &bytes);
                if let Some(delay) = inline_retry_delay(&error, retries) {
                    retries += 1;
                    sleep(delay).await;
                    continue;
                }
                return Err(error);
            }
            let location = headers
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    DriveError::Transient(
                        "Google Drive did not return an upload session URL".into(),
                    )
                })?;
            return validate_upload_session_url(location);
        }
    }

    async fn put_upload(
        &self,
        session_url: &str,
        local_path: &Path,
        size: u64,
        mime_type: &str,
        on_progress: UploadProgress,
    ) -> Result<UploadResult, DriveError> {
        let file = tokio::fs::File::open(local_path).await.map_err(|err| {
            DriveError::Transient(format!("open {}: {err}", local_path.display()))
        })?;
        let stream = stream_with_progress(file, size, on_progress);
        let body = reqwest::Body::wrap_stream(stream);
        let response = self
            .http
            .put(session_url)
            .header(CONTENT_LENGTH, size)
            .header(CONTENT_TYPE, mime_type)
            .body(body)
            .send()
            .await
            .map_err(|err| {
                DriveError::Transient(format!("upload file data to Google Drive: {err}"))
            })?;
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.bytes().await.map_err(|err| {
            DriveError::Transient(format!("read Google Drive upload result: {err}"))
        })?;
        if !status.is_success() {
            return Err(classify_response(status, &headers, &bytes));
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
            DriveError::Transient(format!("decode Google Drive upload result: {err}"))
        })?;
        let remote_id = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                DriveError::Transient("Google Drive upload result had no file ID".into())
            })?
            .to_owned();
        let reported_size = value.get("size").and_then(json_i64);
        if let Some(reported_size) = reported_size
            && reported_size >= 0
            && reported_size as u64 != size
        {
            return Err(DriveError::Transient(format!(
                "Google Drive reported an incomplete upload: sent {size} bytes, received {reported_size}"
            )));
        }
        Ok(UploadResult {
            remote_file_id: remote_id,
        })
    }

    async fn destination_folder(
        &self,
        remote_root: &str,
        relative_dir: &str,
    ) -> Result<String, DriveError> {
        let mut segments: Vec<String> = config::normalize_remote_root(remote_root)
            .map_err(|err| DriveError::Permanent {
                message: err.to_string(),
                status: None,
            })?
            .split('/')
            .map(str::to_owned)
            .collect();
        for part in relative_dir.replace('\\', "/").split('/') {
            if !part.is_empty() && part != "." {
                segments.push(part.to_owned());
            }
        }

        // Holding this lock across folder lookups serializes directory creation,
        // preventing two upload workers from creating duplicate Drive folders.
        let mut folders = self.folders.lock().await;
        let mut parent_id = "root".to_owned();
        let mut cache_key = String::new();
        for segment in segments {
            cache_key.push('/');
            cache_key.push_str(&segment);
            if let Some(id) = folders.get(&cache_key) {
                parent_id = id.clone();
                continue;
            }
            let query = format!(
                "name = '{}' and '{}' in parents and mimeType = '{}' and trashed = false",
                escape_query(&segment),
                escape_query(&parent_id),
                FOLDER_MIME
            );
            let url = files_url(
                None,
                &[
                    ("q", query.as_str()),
                    ("pageSize", "1"),
                    ("fields", "files(id)"),
                ],
            );
            let (_, _, value) = self.request_json(Method::GET, &url, None).await?;
            let existing = value
                .get("files")
                .and_then(Value::as_array)
                .and_then(|files| files.first())
                .and_then(|file| file.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let folder_id = if let Some(id) = existing {
                id
            } else {
                let url = files_url(None, &[("fields", "id")]);
                let body =
                    json!({ "name": segment, "mimeType": FOLDER_MIME, "parents": [parent_id] });
                let (_, _, value) = self.request_json(Method::POST, &url, Some(&body)).await?;
                value
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        DriveError::Transient("Google Drive folder creation returned no ID".into())
                    })?
            };
            folders.insert(cache_key.clone(), folder_id.clone());
            parent_id = folder_id;
        }
        Ok(parent_id)
    }

    async fn find_file(&self, folder_id: &str, name: &str) -> Result<String, DriveError> {
        let query = format!(
            "name = '{}' and '{}' in parents and mimeType != '{}' and trashed = false",
            escape_query(name),
            escape_query(folder_id),
            FOLDER_MIME
        );
        let url = files_url(
            None,
            &[
                ("q", query.as_str()),
                ("pageSize", "1"),
                ("fields", "files(id)"),
            ],
        );
        let (_, _, value) = self.request_json(Method::GET, &url, None).await?;
        Ok(value
            .get("files")
            .and_then(Value::as_array)
            .and_then(|files| files.first())
            .and_then(|file| file.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }
}

fn stream_with_progress(
    file: tokio::fs::File,
    size: u64,
    on_progress: UploadProgress,
) -> impl futures_util::Stream<Item = Result<bytes::Bytes, std::io::Error>> {
    let uploaded = Arc::new(AtomicU64::new(0));
    let last_reported = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&uploaded);
    let last = Arc::clone(&last_reported);
    ReaderStream::with_capacity(file, STREAM_CHUNK_SIZE).map(move |result| {
        if let Ok(chunk) = &result {
            let sent =
                counter.fetch_add(chunk.len() as u64, Ordering::Relaxed) + chunk.len() as u64;
            let previous = last.load(Ordering::Relaxed);
            if sent == size || sent.saturating_sub(previous) >= PROGRESS_STEP_BYTES {
                last.store(sent, Ordering::Relaxed);
                on_progress(sent, size);
            }
        }
        result
    })
}

fn mime_type_for_path(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());
    match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("tif" | "tiff") => "image/tiff",
        Some("heic") => "image/heic",
        Some("heif") => "image/heif",
        Some("avif") => "image/avif",
        _ => "application/octet-stream",
    }
}

fn session_http_method(is_update: bool) -> Method {
    if is_update {
        Method::PATCH
    } else {
        Method::POST
    }
}

fn validate_upload_session_url(location: &str) -> Result<String, DriveError> {
    let url = Url::parse(location).map_err(|err| {
        DriveError::Transient(format!(
            "Google Drive returned an invalid upload session URL: {err}"
        ))
    })?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https" || !(host == "googleapis.com" || host.ends_with(".googleapis.com")) {
        return Err(DriveError::Transient(format!(
            "Google Drive returned an unexpected upload session host: {host}"
        )));
    }
    Ok(url.to_string())
}

fn files_url(file_id: Option<&str>, query: &[(&str, &str)]) -> String {
    let mut url = Url::parse(&format!("{GOOGLE_API}/drive/v3/files")).expect("valid Drive API URL");
    if let Some(id) = file_id {
        url.path_segments_mut()
            .expect("Drive URL supports path segments")
            .push(id);
    }
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("supportsAllDrives", "true");
        pairs.append_pair("includeItemsFromAllDrives", "true");
        for (key, value) in query {
            pairs.append_pair(key, value);
        }
    }
    url.to_string()
}

fn drive_folder_url(folder_id: &str) -> String {
    format!("https://drive.google.com/drive/folders/{folder_id}")
}

fn upload_url(file_id: Option<&str>) -> String {
    let mut url =
        Url::parse(&format!("{GOOGLE_API}/upload/drive/v3/files")).expect("valid Drive upload URL");
    if let Some(id) = file_id {
        url.path_segments_mut()
            .expect("Drive URL supports path segments")
            .push(id);
    }
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("uploadType", "resumable");
        pairs.append_pair("supportsAllDrives", "true");
        pairs.append_pair("fields", "id,size");
    }
    url.to_string()
}

fn escape_query(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

fn json_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

#[derive(Debug, Deserialize)]
struct ApiErrorEnvelope {
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    message: Option<String>,
    #[serde(default)]
    errors: Vec<ApiErrorItem>,
    #[serde(default)]
    details: Vec<ApiErrorItem>,
}

#[derive(Debug, Deserialize)]
struct ApiErrorItem {
    reason: Option<String>,
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let seconds = (date.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds();
    (seconds > 0).then(|| Duration::from_secs(seconds as u64))
}

fn inline_retry_delay(error: &DriveError, retries: u32) -> Option<Duration> {
    if retries >= INLINE_RETRIES {
        return None;
    }
    let base = Duration::from_millis(250u64.saturating_mul(1u64 << retries.min(5)))
        .min(MAX_INLINE_BACKOFF);
    match error {
        DriveError::RateLimited {
            retry_after,
            daily: false,
            ..
        } => Some(
            retry_after
                .unwrap_or(base)
                .clamp(Duration::from_millis(250), Duration::from_secs(30)),
        ),
        DriveError::Transient(_) => Some(base),
        _ => None,
    }
}

fn classify_response(status: StatusCode, headers: &HeaderMap, bytes: &[u8]) -> DriveError {
    let mut message = String::new();
    let mut reasons: Vec<String> = Vec::new();
    if let Ok(envelope) = serde_json::from_slice::<ApiErrorEnvelope>(bytes)
        && let Some(error) = envelope.error
    {
        message = error.message.unwrap_or_default();
        reasons = error
            .errors
            .into_iter()
            .chain(error.details)
            .filter_map(|item| item.reason)
            .collect();
    }
    if message.is_empty() {
        message = status
            .canonical_reason()
            .unwrap_or("request failed")
            .to_owned();
    }
    let reasons_include = |needle: &str| reasons.iter().any(|reason| reason == needle);
    let retry_after = parse_retry_after(headers);
    let code = status.as_u16();
    match code {
        401 => {
            DriveError::AuthRequired(format!("Google Drive authorization is required: {message}"))
        }
        403 => {
            if reasons_include("dailyLimitExceeded") {
                DriveError::RateLimited {
                    message: format!(
                        "Google Drive daily upload quota exceeded: {message}. Retry after midnight Pacific Time or click Retry queue."
                    ),
                    retry_after: None,
                    daily: true,
                }
            } else if reasons_include("rateLimitExceeded")
                || reasons_include("userRateLimitExceeded")
            {
                DriveError::RateLimited {
                    message: format!("Google Drive rate limit: {message}"),
                    retry_after,
                    daily: false,
                }
            } else if reasons_include("storageQuotaExceeded") {
                DriveError::QuotaExceeded(format!("Google Drive storage is full: {message}"))
            } else if reasons_include("accessNotConfigured") || reasons_include("SERVICE_DISABLED")
            {
                DriveError::Config(format!(
                    "Google Drive API is not enabled for this application's Google Cloud project: {message}"
                ))
            } else if reasons_include("domainPolicy") {
                DriveError::Blocked(format!(
                    "Google Drive access is blocked by Google Workspace policy: {message}"
                ))
            } else {
                DriveError::Permanent {
                    message: format!("Google Drive rejected the request ({code}): {message}"),
                    status: Some(code),
                }
            }
        }
        429 => DriveError::RateLimited {
            message: format!("Google Drive rate limit ({code}): {message}"),
            retry_after,
            daily: false,
        },
        408 => DriveError::Transient(format!(
            "Google Drive request timed out ({code}): {message}"
        )),
        500..=599 => DriveError::Transient(format!(
            "Google Drive is temporarily unavailable ({code}): {message}"
        )),
        400 | 404 => DriveError::Permanent {
            message: format!("Google Drive rejected the upload ({code}): {message}"),
            status: Some(code),
        },
        _ => DriveError::Transient(format!("Google Drive request failed ({code}): {message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_google_errors() {
        let headers = HeaderMap::new();
        let auth = classify_response(StatusCode::UNAUTHORIZED, &headers, b"{}");
        assert!(matches!(auth, DriveError::AuthRequired(_)));

        let quota = classify_response(
            StatusCode::FORBIDDEN,
            &headers,
            br#"{"error":{"message":"storage full","errors":[{"reason":"storageQuotaExceeded"}]}}"#,
        );
        assert!(matches!(quota, DriveError::QuotaExceeded(_)));

        let rate = classify_response(
            StatusCode::FORBIDDEN,
            &headers,
            br#"{"error":{"message":"slow down","errors":[{"reason":"userRateLimitExceeded"}]}}"#,
        );
        assert!(matches!(rate, DriveError::RateLimited { daily: false, .. }));

        let daily = classify_response(
            StatusCode::FORBIDDEN,
            &headers,
            br#"{"error":{"message":"daily","errors":[{"reason":"dailyLimitExceeded"}]}}"#,
        );
        assert!(matches!(daily, DriveError::RateLimited { daily: true, .. }));

        let missing = classify_response(StatusCode::NOT_FOUND, &headers, b"{}");
        assert!(missing.is_not_found());

        let down = classify_response(StatusCode::SERVICE_UNAVAILABLE, &headers, b"{}");
        assert!(matches!(down, DriveError::Transient(_)));
    }

    #[test]
    fn classifies_non_auth_403_reasons_without_asking_for_reconnect() {
        let headers = HeaderMap::new();
        let policy = classify_response(
            StatusCode::FORBIDDEN,
            &headers,
            br#"{"error":{"message":"blocked","errors":[{"reason":"domainPolicy"}]}}"#,
        );
        assert!(matches!(policy, DriveError::Blocked(_)));

        let disabled = classify_response(
            StatusCode::FORBIDDEN,
            &headers,
            br#"{"error":{"message":"disabled","details":[{"reason":"SERVICE_DISABLED"}]}}"#,
        );
        assert!(matches!(disabled, DriveError::Config(_)));

        let forbidden = classify_response(
            StatusCode::FORBIDDEN,
            &headers,
            br#"{"error":{"message":"no access","errors":[{"reason":"insufficientFilePermissions"}]}}"#,
        );
        assert!(matches!(
            forbidden,
            DriveError::Permanent {
                status: Some(403),
                ..
            }
        ));
    }

    #[test]
    fn parses_retry_after_on_rate_limits() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "7".parse().unwrap());
        let rate = classify_response(StatusCode::TOO_MANY_REQUESTS, &headers, b"{}");
        match rate {
            DriveError::RateLimited {
                retry_after,
                daily: false,
                ..
            } => assert_eq!(retry_after, Some(Duration::from_secs(7))),
            other => panic!("unexpected classification: {other:?}"),
        }
    }

    #[test]
    fn infers_image_mime_types() {
        assert_eq!(mime_type_for_path(Path::new("shot.PNG")), "image/png");
        assert_eq!(mime_type_for_path(Path::new("shot.jpg")), "image/jpeg");
        assert_eq!(mime_type_for_path(Path::new("shot.webp")), "image/webp");
        assert_eq!(
            mime_type_for_path(Path::new("shot.bin")),
            "application/octet-stream"
        );
    }

    #[test]
    fn validates_upload_session_hosts() {
        assert!(
            validate_upload_session_url(
                "https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&upload_id=x"
            )
            .is_ok()
        );
        assert!(validate_upload_session_url("http://www.googleapis.com/upload").is_err());
        assert!(validate_upload_session_url("https://evil.example/upload").is_err());
    }

    #[test]
    fn json_sizes_support_strings_and_numbers() {
        assert_eq!(json_i64(&json!("1234")), Some(1234));
        assert_eq!(json_i64(&json!(1234)), Some(1234));
    }

    #[tokio::test]
    async fn progress_reports_each_chunk_up_to_the_total_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("screenshot.bin");
        let data = vec![7u8; 70_000];
        std::fs::write(&path, &data).unwrap();
        let updates = Arc::new(std::sync::Mutex::new(Vec::<(u64, u64)>::new()));
        let update_sink = Arc::clone(&updates);
        let on_progress: UploadProgress = Arc::new(move |sent, total| {
            update_sink.lock().unwrap().push((sent, total));
        });
        let file = tokio::fs::File::open(&path).await.unwrap();
        let mut stream = Box::pin(stream_with_progress(file, data.len() as u64, on_progress));
        let mut bytes_read = 0usize;
        while let Some(chunk) = stream.next().await {
            bytes_read += chunk.unwrap().len();
        }
        assert_eq!(bytes_read, data.len());

        let updates = updates.lock().unwrap();
        assert!(!updates.is_empty());
        assert!(updates.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert!(updates.iter().all(|(_, total)| *total == data.len() as u64));
        assert_eq!(
            updates.last().copied(),
            Some((data.len() as u64, data.len() as u64))
        );
    }

    #[test]
    fn escape_query_handles_quotes_and_backslashes() {
        assert_eq!(escape_query("Bob's \\ file"), "Bob\\'s \\\\ file");
    }

    #[test]
    fn updates_start_resumable_sessions_with_patch() {
        assert_eq!(session_http_method(true), Method::PATCH);
        assert_eq!(session_http_method(false), Method::POST);
    }

    #[test]
    fn builds_drive_folder_browser_url() {
        assert_eq!(
            drive_folder_url("folder-id_123"),
            "https://drive.google.com/drive/folders/folder-id_123"
        );
    }
}
