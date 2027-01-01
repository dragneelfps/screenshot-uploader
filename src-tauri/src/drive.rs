use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use futures_util::StreamExt;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, LOCATION};
use reqwest::{Client, Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;
use url::Url;

use crate::config;
use crate::credentials::{CredentialStore, OAuthToken};
use crate::oauth::{self, OAuthError};
use crate::oauth_config::ResolvedClient;

const GOOGLE_API: &str = "https://www.googleapis.com";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

#[derive(Debug, Error, Clone)]
pub enum DriveError {
    #[error("{0}")]
    Transient(String),
    #[error("{0}")]
    AuthRequired(String),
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
}

impl From<OAuthError> for DriveError {
    fn from(value: OAuthError) -> Self {
        match value {
            OAuthError::AuthRequired(message) => Self::AuthRequired(message),
            OAuthError::Transient(message) => Self::Transient(message),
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

        if !remote_id.is_empty() {
            match self.start_session(&remote_id, name, size).await {
                Ok(session) => {
                    return self
                        .put_upload(
                            &session,
                            &request.local_path,
                            size,
                            Arc::clone(&on_progress),
                        )
                        .await;
                }
                Err(err) if err.is_not_found() => {
                    // The previously recorded file was deleted in Drive. Recreate it below.
                }
                Err(err) => return Err(err),
            }
        }

        let session = self
            .start_session_for_create(&folder_id, name, size)
            .await?;
        self.put_upload(&session, &request.local_path, size, on_progress)
            .await
    }

    /// Resolves the configured remote root folder in Google Drive, creating it
    /// when it does not exist yet, and returns its browser URL.
    pub async fn folder_link(&self, remote_root: &str) -> Result<String, DriveError> {
        let folder_id = self.destination_folder(remote_root, "").await?;
        Ok(drive_folder_url(&folder_id))
    }

    async fn access_token(&self, force_refresh: bool) -> Result<String, DriveError> {
        if !force_refresh {
            let token = self.token.lock().await;
            if !token.needs_refresh() {
                return Ok(token.access_token.clone());
            }
        }
        let _refresh_guard = self.refresh_lock.lock().await;
        if !force_refresh {
            let token = self.token.lock().await;
            if !token.needs_refresh() {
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
        let _ = self.credentials.save(&self.credential_key, &updated);
        Ok(updated.access_token.clone())
    }

    async fn request_json(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, HeaderMap, Value), DriveError> {
        for attempt in 0..2 {
            let token = self.access_token(attempt > 0).await?;
            let mut builder = self.http.request(method.clone(), url).bearer_auth(token);
            if let Some(body) = body {
                builder = builder.json(body);
            }
            let response = builder.send().await.map_err(|err| {
                DriveError::Transient(format!("Google Drive request failed: {err}"))
            })?;
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = response.bytes().await.map_err(|err| {
                DriveError::Transient(format!("read Google Drive response: {err}"))
            })?;
            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                continue;
            }
            if !status.is_success() {
                return Err(classify_http(status, &bytes));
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
        Err(DriveError::AuthRequired(
            "Google Drive rejected the refreshed access token".into(),
        ))
    }

    async fn start_session(
        &self,
        remote_id: &str,
        name: &str,
        size: u64,
    ) -> Result<String, DriveError> {
        let url = upload_url(Some(remote_id));
        let metadata = json!({ "name": name });
        self.start_session_request(&url, &metadata, size).await
    }

    async fn start_session_for_create(
        &self,
        folder_id: &str,
        name: &str,
        size: u64,
    ) -> Result<String, DriveError> {
        let url = upload_url(None);
        let metadata = json!({ "name": name, "parents": [folder_id] });
        self.start_session_request(&url, &metadata, size).await
    }

    async fn start_session_request(
        &self,
        url: &str,
        metadata: &Value,
        size: u64,
    ) -> Result<String, DriveError> {
        for attempt in 0..2 {
            let token = self.access_token(attempt > 0).await?;
            let response = self
                .http
                .post(url)
                .bearer_auth(token)
                .header(CONTENT_TYPE, "application/json; charset=UTF-8")
                .header("X-Upload-Content-Type", "application/octet-stream")
                .header("X-Upload-Content-Length", size.to_string())
                .json(metadata)
                .send()
                .await
                .map_err(|err| {
                    DriveError::Transient(format!("start Google Drive upload: {err}"))
                })?;
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = response.bytes().await.map_err(|err| {
                DriveError::Transient(format!("read Google Drive upload session: {err}"))
            })?;
            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                continue;
            }
            if !status.is_success() {
                return Err(classify_http(status, &bytes));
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
            return Ok(location.to_owned());
        }
        Err(DriveError::AuthRequired(
            "Google Drive rejected the refreshed access token".into(),
        ))
    }

    async fn put_upload(
        &self,
        session_url: &str,
        local_path: &Path,
        size: u64,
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
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(body)
            .send()
            .await
            .map_err(|err| {
                DriveError::Transient(format!("upload file data to Google Drive: {err}"))
            })?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| {
            DriveError::Transient(format!("read Google Drive upload result: {err}"))
        })?;
        if !status.is_success() {
            return Err(classify_http(status, &bytes));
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
    let counter = Arc::clone(&uploaded);
    ReaderStream::new(file).map(move |result| {
        if let Ok(chunk) = &result {
            let sent =
                counter.fetch_add(chunk.len() as u64, Ordering::Relaxed) + chunk.len() as u64;
            on_progress(sent, size);
        }
        result
    })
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
}

#[derive(Debug, Deserialize)]
struct ApiErrorItem {
    reason: Option<String>,
}

fn classify_http(status: StatusCode, bytes: &[u8]) -> DriveError {
    let mut message = String::new();
    let mut reasons: Vec<String> = Vec::new();
    if let Ok(envelope) = serde_json::from_slice::<ApiErrorEnvelope>(bytes)
        && let Some(error) = envelope.error
    {
        message = error.message.unwrap_or_default();
        reasons = error
            .errors
            .into_iter()
            .filter_map(|item| item.reason)
            .collect();
    }
    if message.is_empty() {
        message = status
            .canonical_reason()
            .unwrap_or("request failed")
            .to_owned();
    }
    let code = status.as_u16();
    match code {
        401 => {
            DriveError::AuthRequired(format!("Google Drive authorization is required: {message}"))
        }
        403 => {
            if reasons.iter().any(|r| {
                matches!(
                    r.as_str(),
                    "rateLimitExceeded" | "userRateLimitExceeded" | "dailyLimitExceeded"
                )
            }) {
                DriveError::Transient(format!("Google Drive rate limit: {message}"))
            } else if reasons.iter().any(|r| r == "storageQuotaExceeded") {
                DriveError::Permanent {
                    message: format!("Google Drive storage is full: {message}"),
                    status: Some(code),
                }
            } else {
                DriveError::AuthRequired(format!("Google Drive permission denied: {message}"))
            }
        }
        408 | 429 => DriveError::Transient(format!(
            "Google Drive is temporarily rate limited ({code}): {message}"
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
        let auth = classify_http(StatusCode::UNAUTHORIZED, b"{}");
        assert!(matches!(auth, DriveError::AuthRequired(_)));

        let quota = classify_http(
            StatusCode::FORBIDDEN,
            br#"{"error":{"message":"storage full","errors":[{"reason":"storageQuotaExceeded"}]}}"#,
        );
        assert!(matches!(
            quota,
            DriveError::Permanent {
                status: Some(403),
                ..
            }
        ));

        let rate = classify_http(
            StatusCode::FORBIDDEN,
            br#"{"error":{"message":"slow down","errors":[{"reason":"userRateLimitExceeded"}]}}"#,
        );
        assert!(matches!(rate, DriveError::Transient(_)));

        let missing = classify_http(StatusCode::NOT_FOUND, b"{}");
        assert!(missing.is_not_found());

        let down = classify_http(StatusCode::SERVICE_UNAVAILABLE, b"{}");
        assert!(matches!(down, DriveError::Transient(_)));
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
    fn builds_drive_folder_browser_url() {
        assert_eq!(
            drive_folder_url("folder-id_123"),
            "https://drive.google.com/drive/folders/folder-id_123"
        );
    }
}
