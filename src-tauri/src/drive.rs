use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, LOCATION, RETRY_AFTER};
use reqwest::{Client, Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::time::sleep;
use url::Url;

use crate::config;
use crate::credentials::{CredentialStore, OAuthToken};
use crate::oauth::{self, OAuthError};
use crate::oauth_config::ResolvedClient;
use crate::store::UploadStore;

const DEFAULT_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const DEFAULT_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
const DEFAULT_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const MULTIPART_LIMIT: u64 = 5 * 1024 * 1024;
const RESUMABLE_CHUNK_SIZE: usize = 4 * 1024 * 1024;
const MAX_SESSION_RESTARTS: usize = 3;
const INLINE_RETRIES: u32 = 3;
const MAX_INLINE_BACKOFF: Duration = Duration::from_secs(8);
const UPLOAD_FIELDS: &str = "id,size,md5Checksum,mimeType";
const ABOUT_FIELDS: &str = "user(displayName,emailAddress,permissionId),storageQuota(limit,usage)";
const APP_MANAGED_KEY: &str = "su_managed";
const APP_CONFIG_KEY: &str = "su_config";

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
                status: Some(400 | 404 | 410),
                ..
            }
        )
    }

    fn is_conflict(&self) -> bool {
        matches!(
            self,
            Self::Permanent {
                status: Some(409),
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
    pub job_id: i64,
    pub config_id: String,
    pub local_md5: String,
    pub pregenerated_id: String,
    pub session_uri: String,
    pub session_size: u64,
    pub session_remote_id: String,
    pub lease_id: i64,
}

#[derive(Debug, Clone)]
pub struct UploadResult {
    pub remote_file_id: String,
}

#[derive(Debug, Clone)]
struct FolderCacheEntry {
    parent_id: String,
    name: String,
    folder_id: String,
}

#[derive(Debug, Clone)]
struct ResolvedDestination {
    folder_id: String,
    path: Vec<FolderCacheEntry>,
}

#[derive(Debug, Clone)]
pub struct AboutInfo {
    pub display_name: Option<String>,
    pub email_address: Option<String>,
    pub permission_id: Option<String>,
    pub storage_limit: Option<u64>,
    pub storage_usage: Option<u64>,
}

enum SessionStatus {
    Complete(Value),
    Incomplete(u64),
    Expired,
}

pub struct DriveClient {
    http: Client,
    oauth: ResolvedClient,
    credentials: Arc<CredentialStore>,
    credential_key: String,
    token: Mutex<OAuthToken>,
    refresh_lock: Mutex<()>,
    api_base: String,
    upload_base: String,
    token_endpoint: String,
    store: Option<Arc<UploadStore>>,
    folder_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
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
            api_base: DEFAULT_API_BASE.to_owned(),
            upload_base: DEFAULT_UPLOAD_BASE.to_owned(),
            token_endpoint: DEFAULT_TOKEN_ENDPOINT.to_owned(),
            store: None,
            folder_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_store(mut self, store: Arc<UploadStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// Replaces the cached token with the latest credential stored for this
    /// key, serialized against any in-flight refresh so a reload cannot
    /// overwrite a newer refreshed token with stale data.
    #[cfg(test)]
    pub(crate) async fn cached_token_for_test(&self) -> OAuthToken {
        self.token.lock().await.clone()
    }

    pub async fn sync_token_from_store(&self) -> Result<(), DriveError> {
        let _refresh_guard = self.refresh_lock.lock().await;
        let loaded = self
            .credentials
            .load_async(&self.credential_key)
            .await
            .map_err(|err| DriveError::Transient(format!("load Google credentials: {err}")))?;
        if let Some(token) = loaded {
            let mut current = self.token.lock().await;
            if *current != token {
                *current = token;
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn with_endpoints(
        mut self,
        api_base: impl Into<String>,
        upload_base: impl Into<String>,
        token_endpoint: impl Into<String>,
    ) -> Self {
        self.api_base = api_base.into();
        self.upload_base = upload_base.into();
        self.token_endpoint = token_endpoint.into();
        self
    }

    pub async fn test(&self) -> Result<AboutInfo, DriveError> {
        self.about().await
    }

    pub async fn about(&self) -> Result<AboutInfo, DriveError> {
        let url = api_url(&self.api_base, "about", &[("fields", ABOUT_FIELDS)]);
        let (_, _, value) = self.request_json(Method::GET, &url, None).await?;
        let user = value.get("user");
        let quota = value.get("storageQuota");
        Ok(AboutInfo {
            display_name: user
                .and_then(|item| item.get("displayName"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            email_address: user
                .and_then(|item| item.get("emailAddress"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            permission_id: user
                .and_then(|item| item.get("permissionId"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            storage_limit: quota.and_then(|item| item.get("limit")).and_then(json_u64),
            storage_usage: quota.and_then(|item| item.get("usage")).and_then(json_u64),
        })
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
        let modified = metadata.modified().ok();
        let mime_type = mime_type_for_path(&request.local_path);
        let local_md5 = if request.local_md5.is_empty() {
            crate::files::hash_file(&request.local_path)
                .map_err(|err| DriveError::Transient(format!("hash source file: {err}")))?
                .md5
        } else {
            request.local_md5.clone()
        };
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

        let mut destination = self
            .resolve_destination_folder(&request.remote_root, dir)
            .await?;
        let mut use_update = !request.remote_file_id.is_empty();
        let mut remote_id = request.remote_file_id.clone();
        if use_update {
            match self.get_file_metadata(&remote_id).await {
                Ok(existing) => {
                    if metadata_matches(&existing, size, &local_md5) {
                        on_progress(size, size);
                        verify_local_unchanged(&request.local_path, size, modified).await?;
                        return Ok(UploadResult {
                            remote_file_id: remote_id,
                        });
                    }
                }
                Err(err) if err.is_not_found() => {
                    use_update = false;
                    remote_id.clear();
                }
                Err(err) => return Err(err),
            }
        }

        let pregenerated = if use_update {
            String::new()
        } else if request.pregenerated_id.is_empty() {
            let id = self.generate_id().await?;
            self.persist_pregenerated(request.job_id, request.lease_id, &id)?;
            id
        } else {
            request.pregenerated_id.clone()
        };

        let session_matches_mode = if use_update {
            request.session_remote_id == remote_id
        } else {
            request.session_remote_id.is_empty()
        };
        if !request.session_uri.is_empty() && request.session_size == size && session_matches_mode {
            match self
                .resume_existing_session(
                    request.job_id,
                    request.lease_id,
                    &request.session_uri,
                    &request.local_path,
                    mime_type,
                    size,
                    &local_md5,
                    Arc::clone(&on_progress),
                )
                .await
            {
                Ok(Some(result)) => {
                    verify_local_unchanged(&request.local_path, size, modified).await?;
                    return Ok(result);
                }
                Ok(None) => {
                    tracing::debug!(
                        job = request.job_id,
                        "persisted Google Drive upload session expired"
                    );
                }
                Err(err) => return Err(err),
            }
        } else if !request.session_uri.is_empty() {
            self.clear_persisted_session(request.job_id, request.lease_id)?;
        }

        let mut folder_retried = false;
        let upload_result = loop {
            let folder_id = &destination.folder_id;
            let result = if size <= MULTIPART_LIMIT {
                self.multipart_upload(
                    request,
                    use_update,
                    &remote_id,
                    folder_id,
                    name,
                    mime_type,
                    size,
                    &local_md5,
                    &pregenerated,
                )
                .await
            } else {
                self.resumable_upload(
                    request,
                    use_update,
                    &remote_id,
                    folder_id,
                    name,
                    mime_type,
                    size,
                    &local_md5,
                    &pregenerated,
                    Arc::clone(&on_progress),
                )
                .await
            };
            match result {
                Err(err) if !use_update && err.is_not_found() && !folder_retried => {
                    folder_retried = true;
                    tracing::debug!(
                        job = request.job_id,
                        remote_root = %request.remote_root,
                        error = %err,
                        "cached Google Drive destination folder is missing; re-resolving"
                    );
                    self.invalidate_folder_cache(&destination.path)?;
                    destination = self
                        .resolve_destination_folder(&request.remote_root, dir)
                        .await?;
                }
                other => break other,
            }
        };
        let result = match upload_result {
            Ok(result) => result,
            Err(err) if !use_update && err.is_conflict() => {
                self.recover_conflict(&pregenerated, size, &local_md5)
                    .await?
            }
            Err(err) => return Err(err),
        };
        verify_local_unchanged(&request.local_path, size, modified).await?;
        on_progress(size, size);
        Ok(result)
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
        let mut updated = oauth::refresh_access_token_at(
            &self.http,
            &self.oauth,
            &refresh_token,
            &self.token_endpoint,
        )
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
            .save_async(&self.credential_key, &updated)
            .await
            .map_err(|err| {
                DriveError::Transient(format!("save refreshed Google credentials: {err}"))
            })?;
        if let Some(account_id) = self.credential_key.strip_prefix("account:")
            && !account_id.is_empty()
            && let Some(store) = &self.store
            && let Err(err) = store.mark_account_connected(account_id)
        {
            tracing::warn!(
                error = %err,
                "reset Google account authentication status after token refresh"
            );
        }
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

    async fn generate_id(&self) -> Result<String, DriveError> {
        let url = api_url(
            &self.api_base,
            "files/generateIds",
            &[("count", "1"), ("space", "drive")],
        );
        let (_, _, value) = self.request_json(Method::GET, &url, None).await?;
        value
            .get("ids")
            .and_then(Value::as_array)
            .and_then(|ids| ids.first())
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| DriveError::Transient("Google Drive did not return a file ID".into()))
    }

    async fn get_file_metadata(&self, file_id: &str) -> Result<Value, DriveError> {
        let url = files_get_url(&self.api_base, file_id, UPLOAD_FIELDS);
        let (_, _, value) = self.request_json(Method::GET, &url, None).await?;
        Ok(value)
    }

    async fn recover_conflict(
        &self,
        pregenerated_id: &str,
        expected_size: u64,
        expected_md5: &str,
    ) -> Result<UploadResult, DriveError> {
        let existing = self.get_file_metadata(pregenerated_id).await?;
        if metadata_matches(&existing, expected_size, expected_md5) {
            return Ok(UploadResult {
                remote_file_id: pregenerated_id.to_owned(),
            });
        }
        Err(DriveError::Permanent {
            message: format!(
                "Google Drive file ID {pregenerated_id} already exists with different content"
            ),
            status: Some(409),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn multipart_upload(
        &self,
        request: &UploadRequest,
        use_update: bool,
        remote_id: &str,
        folder_id: &str,
        name: &str,
        mime_type: &str,
        size: u64,
        local_md5: &str,
        pregenerated_id: &str,
    ) -> Result<UploadResult, DriveError> {
        let file_bytes = tokio::fs::read(&request.local_path).await.map_err(|err| {
            DriveError::Transient(format!(
                "read {} for upload: {err}",
                request.local_path.display()
            ))
        })?;
        if file_bytes.len() as u64 != size {
            return Err(DriveError::Transient(
                "source file changed while preparing upload".into(),
            ));
        }
        let metadata = file_metadata(
            name,
            mime_type,
            &request.config_id,
            if use_update { None } else { Some(folder_id) },
            if use_update {
                None
            } else {
                Some(pregenerated_id)
            },
        );
        let boundary = format!("su_{}", uuid::Uuid::new_v4().simple());
        let metadata_bytes = serde_json::to_vec(&metadata)
            .map_err(|err| DriveError::Transient(format!("encode file metadata: {err}")))?;
        let mut body = Vec::with_capacity(file_bytes.len() + metadata_bytes.len() + 512);
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(&metadata_bytes);
        body.extend_from_slice(
            format!("\r\n--{boundary}\r\nContent-Type: {mime_type}\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&file_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let body = bytes::Bytes::from(body);
        let url = upload_url(
            &self.upload_base,
            if use_update { Some(remote_id) } else { None },
            "multipart",
        );
        let content_type = format!("multipart/related; boundary={boundary}");
        let mut rejected: Option<String> = None;
        let mut unauthorized_retried = false;
        let mut retries: u32 = 0;
        loop {
            let token = self.access_token(rejected.as_deref()).await?;
            let method = session_http_method(use_update);
            let response = match self
                .http
                .request(method, &url)
                .bearer_auth(&token)
                .header(CONTENT_TYPE, &content_type)
                .header(CONTENT_LENGTH, body.len())
                .body(body.clone())
                .send()
                .await
            {
                Ok(response) => response,
                Err(err) => {
                    let error = DriveError::Transient(format!("Google Drive upload failed: {err}"));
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
                        DriveError::Transient(format!("read Google Drive upload result: {err}"));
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
            let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
                DriveError::Transient(format!("decode Google Drive upload result: {err}"))
            })?;
            return verify_uploaded_file(&value, size, local_md5);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn resumable_upload(
        &self,
        request: &UploadRequest,
        use_update: bool,
        remote_id: &str,
        folder_id: &str,
        name: &str,
        mime_type: &str,
        size: u64,
        local_md5: &str,
        pregenerated_id: &str,
        on_progress: UploadProgress,
    ) -> Result<UploadResult, DriveError> {
        let mut restarts = 0usize;
        loop {
            let session_uri = self
                .start_resumable_session(
                    request,
                    use_update,
                    remote_id,
                    folder_id,
                    name,
                    mime_type,
                    size,
                    pregenerated_id,
                )
                .await?;
            self.persist_session(
                request.job_id,
                request.lease_id,
                &session_uri,
                size,
                if use_update { remote_id } else { "" },
            )?;
            match self
                .upload_chunks(
                    &session_uri,
                    &request.local_path,
                    mime_type,
                    size,
                    local_md5,
                    0,
                    Arc::clone(&on_progress),
                )
                .await
            {
                Ok(result) => return Ok(result),
                Err(err) if err.is_session_expired() => {
                    let _ = self.clear_persisted_session(request.job_id, request.lease_id);
                    if restarts >= MAX_SESSION_RESTARTS {
                        return Err(DriveError::Transient(format!(
                            "Google Drive upload session expired repeatedly: {err}"
                        )));
                    }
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

    #[allow(clippy::too_many_arguments)]
    async fn start_resumable_session(
        &self,
        request: &UploadRequest,
        use_update: bool,
        remote_id: &str,
        folder_id: &str,
        name: &str,
        mime_type: &str,
        size: u64,
        pregenerated_id: &str,
    ) -> Result<String, DriveError> {
        let metadata = file_metadata(
            name,
            mime_type,
            &request.config_id,
            if use_update { None } else { Some(folder_id) },
            if use_update {
                None
            } else {
                Some(pregenerated_id)
            },
        );
        let url = upload_url(
            &self.upload_base,
            if use_update { Some(remote_id) } else { None },
            "resumable",
        );
        self.start_session_request(
            session_http_method(use_update),
            &url,
            &metadata,
            mime_type,
            size,
        )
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
            return validate_upload_session_url(location, &self.upload_base);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn resume_existing_session(
        &self,
        job_id: i64,
        lease_id: i64,
        session_url: &str,
        local_path: &Path,
        mime_type: &str,
        size: u64,
        expected_md5: &str,
        on_progress: UploadProgress,
    ) -> Result<Option<UploadResult>, DriveError> {
        match self.query_session(session_url, size).await? {
            SessionStatus::Complete(value) => {
                verify_uploaded_file(&value, size, expected_md5).map(Some)
            }
            SessionStatus::Expired => {
                let _ = self.clear_persisted_session(job_id, lease_id);
                Ok(None)
            }
            SessionStatus::Incomplete(offset) => {
                on_progress(offset.min(size), size);
                match self
                    .upload_chunks(
                        session_url,
                        local_path,
                        mime_type,
                        size,
                        expected_md5,
                        offset,
                        on_progress,
                    )
                    .await
                {
                    Ok(result) => Ok(Some(result)),
                    Err(err) if err.is_session_expired() => {
                        let _ = self.clear_persisted_session(job_id, lease_id);
                        Ok(None)
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_chunks(
        &self,
        session_url: &str,
        local_path: &Path,
        mime_type: &str,
        size: u64,
        expected_md5: &str,
        mut offset: u64,
        on_progress: UploadProgress,
    ) -> Result<UploadResult, DriveError> {
        let mut recoveries: u32 = 0;
        loop {
            if offset >= size {
                match self.query_session(session_url, size).await? {
                    SessionStatus::Complete(value) => {
                        return verify_uploaded_file(&value, size, expected_md5);
                    }
                    SessionStatus::Incomplete(next) if next < size => {
                        offset = next;
                        continue;
                    }
                    SessionStatus::Incomplete(_) | SessionStatus::Expired => {
                        return Err(session_expired_error());
                    }
                }
            }
            let end = (offset + RESUMABLE_CHUNK_SIZE as u64).min(size);
            let chunk_len = (end - offset) as usize;
            let chunk = read_file_range(local_path, offset, chunk_len).await?;
            if chunk.len() != chunk_len {
                return Err(DriveError::Transient(
                    "source file changed during upload".into(),
                ));
            }
            let response = match self
                .http
                .put(session_url)
                .header(CONTENT_LENGTH, chunk_len)
                .header(CONTENT_TYPE, mime_type)
                .header(
                    "Content-Range",
                    format!("bytes {}-{}/{}", offset, end - 1, size),
                )
                .body(chunk)
                .send()
                .await
            {
                Ok(response) => response,
                Err(err) => {
                    let error =
                        DriveError::Transient(format!("upload file data to Google Drive: {err}"));
                    if recoveries >= INLINE_RETRIES {
                        return Err(error);
                    }
                    recoveries += 1;
                    if let Some(delay) = inline_retry_delay(&error, recoveries - 1) {
                        sleep(delay).await;
                    }
                    match self.query_session(session_url, size).await? {
                        SessionStatus::Complete(value) => {
                            return verify_uploaded_file(&value, size, expected_md5);
                        }
                        SessionStatus::Incomplete(next) => {
                            offset = next;
                            on_progress(offset.min(size), size);
                            continue;
                        }
                        SessionStatus::Expired => return Err(session_expired_error()),
                    }
                }
            };
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = response.bytes().await.map_err(|err| {
                DriveError::Transient(format!("read Google Drive upload result: {err}"))
            })?;
            if status.is_success() {
                let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
                    DriveError::Transient(format!("decode Google Drive upload result: {err}"))
                })?;
                return verify_uploaded_file(&value, size, expected_md5);
            }
            if status.as_u16() == 308 {
                if let Some(next) = range_next_offset(&headers) {
                    offset = next;
                    on_progress(offset.min(size), size);
                    continue;
                }
                match self.query_session(session_url, size).await? {
                    SessionStatus::Complete(value) => {
                        return verify_uploaded_file(&value, size, expected_md5);
                    }
                    SessionStatus::Incomplete(next) => {
                        offset = next;
                        on_progress(offset.min(size), size);
                        continue;
                    }
                    SessionStatus::Expired => return Err(session_expired_error()),
                }
            }
            let error = classify_response(status, &headers, &bytes);
            if matches!(
                error,
                DriveError::Transient(_) | DriveError::RateLimited { .. }
            ) && recoveries < INLINE_RETRIES
            {
                recoveries += 1;
                if let Some(delay) = inline_retry_delay(&error, recoveries - 1) {
                    sleep(delay).await;
                }
                match self.query_session(session_url, size).await? {
                    SessionStatus::Complete(value) => {
                        return verify_uploaded_file(&value, size, expected_md5);
                    }
                    SessionStatus::Incomplete(next) => {
                        offset = next;
                        on_progress(offset.min(size), size);
                        continue;
                    }
                    SessionStatus::Expired => return Err(session_expired_error()),
                }
            }
            return Err(error);
        }
    }

    async fn query_session(
        &self,
        session_url: &str,
        size: u64,
    ) -> Result<SessionStatus, DriveError> {
        let response = self
            .http
            .put(session_url)
            .header(CONTENT_LENGTH, 0)
            .header("Content-Range", format!("bytes */{size}"))
            .send()
            .await
            .map_err(|err| {
                DriveError::Transient(format!("query Google Drive upload status: {err}"))
            })?;
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.bytes().await.map_err(|err| {
            DriveError::Transient(format!("read Google Drive upload status: {err}"))
        })?;
        match status.as_u16() {
            200 | 201 => {
                let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
                    DriveError::Transient(format!("decode Google Drive upload status: {err}"))
                })?;
                Ok(SessionStatus::Complete(value))
            }
            308 => Ok(SessionStatus::Incomplete(
                range_next_offset(&headers).unwrap_or(0),
            )),
            400 | 404 | 410 => Ok(SessionStatus::Expired),
            _ => Err(classify_response(status, &headers, &bytes)),
        }
    }

    async fn destination_folder(
        &self,
        remote_root: &str,
        relative_dir: &str,
    ) -> Result<String, DriveError> {
        Ok(self
            .resolve_destination_folder(remote_root, relative_dir)
            .await?
            .folder_id)
    }

    async fn resolve_destination_folder(
        &self,
        remote_root: &str,
        relative_dir: &str,
    ) -> Result<ResolvedDestination, DriveError> {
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

        let mut retried = false;
        loop {
            let mut parent_id = "root".to_owned();
            let mut path = Vec::with_capacity(segments.len());
            let mut missing = None;
            for segment in &segments {
                match self.ensure_folder(&parent_id, segment).await {
                    Ok(folder_id) => {
                        path.push(FolderCacheEntry {
                            parent_id: parent_id.clone(),
                            name: segment.clone(),
                            folder_id: folder_id.clone(),
                        });
                        parent_id = folder_id;
                    }
                    Err(err) if err.is_not_found() && !retried => {
                        missing = Some(err);
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
            if let Some(err) = missing {
                retried = true;
                tracing::debug!(
                    remote_root = %remote_root,
                    relative_dir = %relative_dir,
                    error = %err,
                    "cached Google Drive folder is missing; re-resolving path"
                );
                self.invalidate_folder_cache(&path)?;
                continue;
            }
            return Ok(ResolvedDestination {
                folder_id: parent_id,
                path,
            });
        }
    }

    fn cached_folder(&self, parent_id: &str, name: &str) -> Result<Option<String>, DriveError> {
        let Some(store) = &self.store else {
            return Ok(None);
        };
        store
            .folder_cache_get(&self.credential_key, parent_id, name)
            .map_err(|err| DriveError::Transient(format!("load folder cache: {err}")))
    }

    fn invalidate_folder_cache(&self, path: &[FolderCacheEntry]) -> Result<(), DriveError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        for entry in path {
            store
                .folder_cache_delete_if(
                    &self.credential_key,
                    &entry.parent_id,
                    &entry.name,
                    &entry.folder_id,
                )
                .map_err(|err| DriveError::Transient(format!("invalidate folder cache: {err}")))?;
        }
        Ok(())
    }

    async fn ensure_folder(&self, parent_id: &str, name: &str) -> Result<String, DriveError> {
        if let Some(id) = self.cached_folder(parent_id, name)? {
            return Ok(id);
        }
        let lock_key = format!("{}:{parent_id}:{name}", self.credential_key);
        let lock = if let Some(store) = &self.store {
            store.folder_lock(&lock_key)
        } else {
            let mut locks = self.folder_locks.lock().await;
            locks
                .entry(lock_key)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        if let Some(id) = self.cached_folder(parent_id, name)? {
            return Ok(id);
        }
        let managed_query = format!(
            "name = '{}' and '{}' in parents and mimeType = '{}' and trashed = false and \
             appProperties has {{ key='{}' and value='1' }}",
            escape_query(name),
            escape_query(parent_id),
            FOLDER_MIME,
            APP_MANAGED_KEY
        );
        let url = files_list_url(
            &self.api_base,
            &[
                ("q", managed_query.as_str()),
                ("pageSize", "1"),
                ("fields", "files(id)"),
            ],
        );
        let (_, _, value) = self.request_json(Method::GET, &url, None).await?;
        let mut existing = value
            .get("files")
            .and_then(Value::as_array)
            .and_then(|files| files.first())
            .and_then(|file| file.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if existing.is_none() {
            // Legacy folders created before appProperties tagging are still app-visible
            // under drive.file; adopt them instead of creating duplicates on upgrade.
            let legacy_query = format!(
                "name = '{}' and '{}' in parents and mimeType = '{}' and trashed = false",
                escape_query(name),
                escape_query(parent_id),
                FOLDER_MIME
            );
            let legacy_url = files_list_url(
                &self.api_base,
                &[
                    ("q", legacy_query.as_str()),
                    ("pageSize", "1"),
                    ("fields", "files(id)"),
                ],
            );
            let (_, _, legacy) = self.request_json(Method::GET, &legacy_url, None).await?;
            existing = legacy
                .get("files")
                .and_then(Value::as_array)
                .and_then(|files| files.first())
                .and_then(|file| file.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(id) = &existing {
                let metadata_url =
                    api_url(&self.api_base, &format!("files/{id}"), &[("fields", "id")]);
                let metadata = json!({
                    "appProperties": { APP_MANAGED_KEY: "1", APP_CONFIG_KEY: self.credential_key }
                });
                self.request_json(Method::PATCH, &metadata_url, Some(&metadata))
                    .await?;
            }
        }
        if let Some(id) = existing {
            self.persist_folder_cache(parent_id, name, &id)?;
            return Ok(id);
        }
        let pregenerated = self.generate_id().await?;
        let url = api_url(&self.api_base, "files", &[("fields", "id")]);
        let body = json!({
            "id": pregenerated,
            "name": name,
            "mimeType": FOLDER_MIME,
            "parents": [parent_id],
            "appProperties": { APP_MANAGED_KEY: "1", APP_CONFIG_KEY: self.credential_key }
        });
        let folder_id = match self.request_json(Method::POST, &url, Some(&body)).await {
            Ok((_, _, value)) => value
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    DriveError::Transient("Google Drive folder creation returned no ID".into())
                })?,
            Err(err) if err.is_conflict() => {
                self.get_file_metadata(&pregenerated).await?;
                pregenerated
            }
            Err(err) => return Err(err),
        };
        self.persist_folder_cache(parent_id, name, &folder_id)?;
        Ok(folder_id)
    }

    fn persist_folder_cache(
        &self,
        parent_id: &str,
        name: &str,
        folder_id: &str,
    ) -> Result<(), DriveError> {
        if let Some(store) = &self.store {
            store
                .folder_cache_put(&self.credential_key, parent_id, name, folder_id)
                .map_err(|err| DriveError::Transient(format!("save folder cache: {err}")))?;
        }
        Ok(())
    }

    fn persist_pregenerated(&self, job_id: i64, lease_id: i64, id: &str) -> Result<(), DriveError> {
        if job_id > 0
            && let Some(store) = &self.store
        {
            let stored = store
                .set_pregenerated_id(job_id, lease_id, id)
                .map_err(|err| DriveError::Transient(format!("save upload ID: {err}")))?;
            if !stored {
                return Err(DriveError::Transient("upload job was superseded".into()));
            }
        }
        Ok(())
    }

    fn persist_session(
        &self,
        job_id: i64,
        lease_id: i64,
        session_uri: &str,
        size: u64,
        remote_id: &str,
    ) -> Result<(), DriveError> {
        if job_id > 0
            && let Some(store) = &self.store
        {
            let stored = store
                .set_session(job_id, lease_id, session_uri, size, remote_id)
                .map_err(|err| DriveError::Transient(format!("save upload session: {err}")))?;
            if !stored {
                return Err(DriveError::Transient("upload job was superseded".into()));
            }
        }
        Ok(())
    }

    fn clear_persisted_session(&self, job_id: i64, lease_id: i64) -> Result<(), DriveError> {
        if job_id > 0
            && let Some(store) = &self.store
        {
            let cleared = store
                .clear_session(job_id, lease_id)
                .map_err(|err| DriveError::Transient(format!("clear upload session: {err}")))?;
            if !cleared {
                return Err(DriveError::Transient("upload job was superseded".into()));
            }
        }
        Ok(())
    }
}

fn session_expired_error() -> DriveError {
    DriveError::Permanent {
        message: "Google Drive upload session expired".into(),
        status: Some(404),
    }
}

async fn read_file_range(path: &Path, offset: u64, length: usize) -> Result<Vec<u8>, DriveError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut buffer = vec![0u8; length];
        let mut filled = 0usize;
        while filled < length {
            let read = file.read(&mut buffer[filled..])?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        buffer.truncate(filled);
        Ok(buffer)
    })
    .await
    .map_err(|err| DriveError::Transient(format!("read upload chunk task failed: {err}")))?
    .map_err(|err| DriveError::Transient(format!("read upload chunk: {err}")))
}

async fn verify_local_unchanged(
    path: &Path,
    size: u64,
    modified: Option<std::time::SystemTime>,
) -> Result<(), DriveError> {
    let current = tokio::fs::metadata(path).await.map_err(|err| {
        DriveError::Transient(format!("re-stat {} after upload: {err}", path.display()))
    })?;
    if !current.is_file() || current.len() != size || current.modified().ok() != modified {
        return Err(DriveError::Transient(
            "source file changed while uploading; upload will be retried".into(),
        ));
    }
    Ok(())
}

fn metadata_matches(value: &Value, expected_size: u64, expected_md5: &str) -> bool {
    let size_matches = value
        .get("size")
        .and_then(json_u64)
        .is_some_and(|size| size == expected_size);
    let md5_matches = value
        .get("md5Checksum")
        .and_then(Value::as_str)
        .is_some_and(|md5| !expected_md5.is_empty() && md5.eq_ignore_ascii_case(expected_md5));
    size_matches && md5_matches
}

fn verify_uploaded_file(
    value: &Value,
    expected_size: u64,
    expected_md5: &str,
) -> Result<UploadResult, DriveError> {
    let remote_id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| DriveError::Transient("Google Drive upload result had no file ID".into()))?
        .to_owned();
    let reported_size = value.get("size").and_then(json_u64);
    if reported_size != Some(expected_size) {
        return Err(DriveError::Transient(format!(
            "Google Drive reported an incomplete upload: sent {expected_size} bytes, received {reported_size:?}"
        )));
    }
    if !expected_md5.is_empty() {
        let reported_md5 = value
            .get("md5Checksum")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if reported_md5.is_empty() {
            return Err(DriveError::Transient(
                "Google Drive upload result had no md5Checksum".into(),
            ));
        }
        if !reported_md5.eq_ignore_ascii_case(expected_md5) {
            return Err(DriveError::Transient(format!(
                "Google Drive checksum mismatch: expected {expected_md5}, received {reported_md5}"
            )));
        }
    }
    Ok(UploadResult {
        remote_file_id: remote_id,
    })
}

fn range_next_offset(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get("range")?.to_str().ok()?.trim();
    let rest = value.strip_prefix("bytes=")?;
    let end = rest.split('-').nth(1)?.trim();
    let end: u64 = end.parse().ok()?;
    Some(end + 1)
}

fn file_metadata(
    name: &str,
    mime_type: &str,
    config_id: &str,
    folder_id: Option<&str>,
    pregenerated_id: Option<&str>,
) -> Value {
    let mut metadata = json!({
        "name": name,
        "mimeType": mime_type,
        "appProperties": { APP_MANAGED_KEY: "1", APP_CONFIG_KEY: config_id }
    });
    if let Some(folder_id) = folder_id {
        metadata["parents"] = json!([folder_id]);
    }
    if let Some(pregenerated_id) = pregenerated_id {
        metadata["id"] = json!(pregenerated_id);
    }
    metadata
}

fn mime_type_for_path(path: &Path) -> &'static str {
    crate::formats::format_for_path(path)
        .map(|format| format.content_type)
        .unwrap_or("application/octet-stream")
}

fn session_http_method(is_update: bool) -> Method {
    if is_update {
        Method::PATCH
    } else {
        Method::POST
    }
}

fn validate_upload_session_url(location: &str, upload_base: &str) -> Result<String, DriveError> {
    let url = Url::parse(location).map_err(|err| {
        DriveError::Transient(format!(
            "Google Drive returned an invalid upload session URL: {err}"
        ))
    })?;
    let host = url.host_str().unwrap_or_default();
    let google_host =
        url.scheme() == "https" && (host == "googleapis.com" || host.ends_with(".googleapis.com"));
    let same_origin = Url::parse(upload_base).ok().is_some_and(|base| {
        base.scheme() == url.scheme()
            && base.host_str() == url.host_str()
            && base.port_or_known_default() == url.port_or_known_default()
    });
    if !google_host && !same_origin {
        return Err(DriveError::Transient(format!(
            "Google Drive returned an unexpected upload session host: {host}"
        )));
    }
    Ok(url.to_string())
}

fn api_url(base: &str, path: &str, query: &[(&str, &str)]) -> String {
    let mut url = Url::parse(&format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    ))
    .expect("valid Drive API URL");
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in query {
            pairs.append_pair(key, value);
        }
    }
    url.to_string()
}

fn files_get_url(api_base: &str, file_id: &str, fields: &str) -> String {
    let mut url = Url::parse(&format!(
        "{}/files/{}",
        api_base.trim_end_matches('/'),
        file_id
    ))
    .expect("valid Drive API URL");
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("supportsAllDrives", "true");
        pairs.append_pair("fields", fields);
    }
    url.to_string()
}

fn files_list_url(api_base: &str, query: &[(&str, &str)]) -> String {
    let mut url = Url::parse(&format!("{}/files", api_base.trim_end_matches('/')))
        .expect("valid Drive API URL");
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

fn upload_url(upload_base: &str, file_id: Option<&str>, upload_type: &str) -> String {
    let mut url = Url::parse(&format!("{}/files", upload_base.trim_end_matches('/')))
        .expect("valid Drive upload URL");
    if let Some(id) = file_id {
        url.path_segments_mut()
            .expect("Drive URL supports path segments")
            .push(id);
    }
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("uploadType", upload_type);
        pairs.append_pair("supportsAllDrives", "true");
        pairs.append_pair("fields", UPLOAD_FIELDS);
    }
    url.to_string()
}

fn escape_query(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

fn json_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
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
    let reasons_include_any =
        |needles: &[&str]| needles.iter().any(|needle| reasons_include(needle));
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
            } else if reasons_include_any(&[
                "insufficientFilePermissions",
                "appNotAuthorizedToFile",
            ]) {
                DriveError::Blocked(format!(
                    "Google Drive folder access is blocked: {message}. Check that the destination folder is accessible to this Google account or choose another remote root."
                ))
            } else if reasons_include_any(&[
                "myDriveHierarchyDepthLimitExceeded",
                "numChildrenInNonRootLimitExceeded",
                "activeItemCreationLimitExceeded",
                "teamDriveFileLimitExceeded",
                "teamDriveHierarchyTooDeep",
                "teamDriveMembershipLimitExceeded",
                "sharedDriveFileLimitExceeded",
                "sharedDriveHierarchyTooDeep",
                "fileLimitExceeded",
            ]) {
                DriveError::Blocked(format!(
                    "Google Drive folder structure limit reached: {message}. Choose a shallower destination folder, change the remote root, or remove folders in Google Drive."
                ))
            } else {
                DriveError::Permanent {
                    message: format!("Google Drive rejected the request ({code}): {message}"),
                    status: Some(code),
                }
            }
        }
        409 => DriveError::Permanent {
            message: format!("Google Drive conflict ({code}): {message}"),
            status: Some(code),
        },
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
        400 | 404 | 410 => DriveError::Permanent {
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
        assert!(matches!(forbidden, DriveError::Blocked(_)));

        let unmanaged = classify_response(
            StatusCode::FORBIDDEN,
            &headers,
            br#"{"error":{"message":"not authorized","errors":[{"reason":"appNotAuthorizedToFile"}]}}"#,
        );
        assert!(matches!(unmanaged, DriveError::Blocked(_)));
    }

    #[test]
    fn classifies_structural_folder_limits_as_blocked() {
        let headers = HeaderMap::new();
        for reason in [
            "myDriveHierarchyDepthLimitExceeded",
            "numChildrenInNonRootLimitExceeded",
            "activeItemCreationLimitExceeded",
            "teamDriveFileLimitExceeded",
            "sharedDriveFileLimitExceeded",
        ] {
            let from_errors = classify_response(
                StatusCode::FORBIDDEN,
                &headers,
                format!(r#"{{"error":{{"message":"limit","errors":[{{"reason":"{reason}"}}]}}}}"#)
                    .as_bytes(),
            );
            assert!(
                matches!(from_errors, DriveError::Blocked(ref message) if message.contains("folder structure limit")),
                "{reason}: {from_errors:?}"
            );
            let from_details = classify_response(
                StatusCode::FORBIDDEN,
                &headers,
                format!(r#"{{"error":{{"message":"limit","details":[{{"reason":"{reason}"}}]}}}}"#)
                    .as_bytes(),
            );
            assert!(
                matches!(from_details, DriveError::Blocked(ref message) if message.contains("folder structure limit")),
                "{reason} details: {from_details:?}"
            );
        }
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
        assert_eq!(mime_type_for_path(Path::new("shot.gif")), "image/gif");
        assert_eq!(mime_type_for_path(Path::new("shot.webp")), "image/webp");
        assert_eq!(mime_type_for_path(Path::new("shot.bmp")), "image/bmp");
        assert_eq!(mime_type_for_path(Path::new("shot.tif")), "image/tiff");
        assert_eq!(
            mime_type_for_path(Path::new("shot.heic")),
            "application/octet-stream"
        );
        assert_eq!(
            mime_type_for_path(Path::new("shot.bin")),
            "application/octet-stream"
        );
    }

    #[test]
    fn validates_upload_session_hosts() {
        assert!(
            validate_upload_session_url(
                "https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&upload_id=x",
                DEFAULT_UPLOAD_BASE,
            )
            .is_ok()
        );
        assert!(
            validate_upload_session_url(
                "http://127.0.0.1:9999/upload/drive/v3/files?upload_id=x",
                "http://127.0.0.1:9999/upload/drive/v3",
            )
            .is_ok()
        );
        assert!(
            validate_upload_session_url("http://www.googleapis.com/upload", DEFAULT_UPLOAD_BASE)
                .is_err()
        );
        assert!(
            validate_upload_session_url("https://evil.example/upload", DEFAULT_UPLOAD_BASE)
                .is_err()
        );
    }

    #[test]
    fn updates_start_resumable_sessions_with_patch() {
        assert_eq!(session_http_method(true), Method::PATCH);
        assert_eq!(session_http_method(false), Method::POST);
    }

    #[test]
    fn json_sizes_support_strings_and_numbers() {
        assert_eq!(json_u64(&json!("1234")), Some(1234));
        assert_eq!(json_u64(&json!(1234)), Some(1234));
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

    #[test]
    fn verifies_upload_size_and_checksum() {
        let value = json!({"id":"f1","size":"5","md5Checksum":"abc"});
        assert_eq!(
            verify_uploaded_file(&value, 5, "abc")
                .unwrap()
                .remote_file_id,
            "f1"
        );
        assert!(verify_uploaded_file(&value, 4, "abc").is_err());
        assert!(verify_uploaded_file(&value, 5, "def").is_err());
        assert!(metadata_matches(&value, 5, "ABC"));
    }

    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug, Clone)]
    struct MockRequest {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    impl MockRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .get(&name.to_ascii_lowercase())
                .map(String::as_str)
        }
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl MockResponse {
        fn json(status: u16, value: Value) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: serde_json::to_vec(&value).unwrap(),
            }
        }

        fn empty(status: u16) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: Vec::new(),
            }
        }

        fn header(mut self, name: &str, value: impl Into<String>) -> Self {
            self.headers.push((name.to_owned(), value.into()));
            self
        }
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer.windows(4).position(|window| window == b"\r\n\r\n")
    }

    async fn read_mock_request(stream: &mut tokio::net::TcpStream) -> Option<MockRequest> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end;
        loop {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = find_header_end(&buffer) {
                header_end = position;
                break;
            }
            if buffer.len() > 64 * 1024 {
                return None;
            }
        }
        let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let mut lines = head.lines();
        let mut request_line = lines.next()?.split_whitespace();
        let method = request_line.next()?.to_owned();
        let target = request_line.next()?.to_owned();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((key, value)) = line.split_once(':') {
                headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let body = buffer[body_start..(body_start + content_length).min(buffer.len())].to_vec();
        Some(MockRequest {
            method,
            target,
            headers,
            body,
        })
    }

    fn spawn_mock<F>(handler: F) -> (String, Arc<StdMutex<Vec<MockRequest>>>)
    where
        F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        tokio::spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let Some(request) = read_mock_request(&mut stream).await else {
                        return;
                    };
                    recorded.lock().unwrap().push(request.clone());
                    let response = handler(&request);
                    let mut head = format!(
                        "HTTP/1.1 {} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                        response.status,
                        response.body.len()
                    );
                    for (key, value) in response.headers {
                        head.push_str(&format!("{key}: {value}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&response.body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{address}"), requests)
    }

    fn test_client(base: &str, store: Arc<UploadStore>, credentials_dir: &Path) -> DriveClient {
        let credentials = Arc::new(CredentialStore::new(credentials_dir).unwrap());
        let oauth = ResolvedClient {
            client_id: "client-id".into(),
            client_secret: "client-secret".into(),
            source: "test",
        };
        let token = OAuthToken {
            access_token: "access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        };
        DriveClient::new(Client::new(), oauth, token, "cfg".into(), credentials)
            .with_store(store)
            .with_endpoints(
                format!("{base}/drive/v3"),
                format!("{base}/upload/drive/v3"),
                format!("{base}/token"),
            )
    }

    fn folder_metadata(id: &str) -> MockResponse {
        MockResponse::json(
            200,
            json!({"id": id, "mimeType": FOLDER_MIME, "trashed": false}),
        )
    }

    fn upload_metadata(id: &str, size: u64, md5: &str) -> MockResponse {
        MockResponse::json(
            200,
            json!({"id": id, "size": size.to_string(), "md5Checksum": md5, "mimeType": "image/png"}),
        )
    }

    #[tokio::test]
    async fn about_uses_about_endpoint_and_returns_account_and_storage() {
        let (base, requests) = spawn_mock(|request| {
            assert_eq!(request.method, "GET");
            assert!(request.target.starts_with("/drive/v3/about?"));
            assert!(request.target.contains("storageQuota"));
            MockResponse::json(
                200,
                json!({
                    "user": {
                        "displayName": "Ada Lovelace",
                        "emailAddress": "ada@example.com",
                        "permissionId": "perm-1"
                    },
                    "storageQuota": {"limit": "1000", "usage": "250"}
                }),
            )
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        let client = test_client(&base, store, &dir.path().join("tokens"));
        let about = client.test().await.unwrap();
        assert_eq!(about.email_address.as_deref(), Some("ada@example.com"));
        assert_eq!(about.permission_id.as_deref(), Some("perm-1"));
        assert_eq!(about.storage_limit, Some(1000));
        assert_eq!(about.storage_usage, Some(250));
        let requests = requests.lock().unwrap();
        assert!(
            requests
                .iter()
                .all(|request| !request.target.contains("pageSize"))
        );
    }

    #[tokio::test]
    async fn multipart_upload_creates_tagged_small_file() {
        let generate_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&generate_calls);
        let (base, requests) = spawn_mock(move |request| {
            if request.method == "GET" && request.target.contains("files/generateIds") {
                let index = counter.fetch_add(1, AtomicOrdering::SeqCst);
                return MockResponse::json(
                    200,
                    json!({"ids": [if index == 0 { "folder-1" } else { "file-1" }]}),
                );
            }
            if request.method == "GET" && request.target.starts_with("/drive/v3/files?") {
                return MockResponse::json(200, json!({"files": []}));
            }
            if request.method == "POST" && request.target.starts_with("/drive/v3/files?") {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["name"], "Screenshots");
                assert_eq!(body["id"], "folder-1");
                assert_eq!(body["appProperties"]["su_managed"], "1");
                return MockResponse::json(200, json!({"id": "folder-1"}));
            }
            if request.method == "POST"
                && request
                    .target
                    .starts_with("/upload/drive/v3/files?uploadType=multipart")
            {
                assert!(
                    request
                        .header("content-type")
                        .unwrap()
                        .starts_with("multipart/related; boundary=")
                );
                let body = String::from_utf8_lossy(&request.body);
                assert!(body.contains("\"id\":\"file-1\""));
                assert!(body.contains("\"parents\":[\"folder-1\"]"));
                assert!(body.contains("\"su_managed\":\"1\""));
                assert!(body.contains("\"su_config\":\"cfg\""));
                assert!(body.contains("hello"));
                return upload_metadata("file-1", 5, "5d41402abc4b2a76b9719d911017c592");
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        let client = test_client(&base, store.clone(), &dir.path().join("tokens"));
        let file = dir.path().join("shot.png");
        std::fs::write(&file, b"hello").unwrap();
        let progress = Arc::new(StdMutex::new(Vec::<(u64, u64)>::new()));
        let sink = Arc::clone(&progress);
        let on_progress: UploadProgress = Arc::new(move |sent, total| {
            sink.lock().unwrap().push((sent, total));
        });
        let request = UploadRequest {
            local_path: file,
            remote_relative_path: "shot.png".into(),
            remote_root: "Screenshots".into(),
            remote_file_id: String::new(),
            job_id: 0,
            config_id: "cfg".into(),
            local_md5: "5d41402abc4b2a76b9719d911017c592".into(),
            pregenerated_id: String::new(),
            session_uri: String::new(),
            session_size: 0,
            session_remote_id: String::new(),
            lease_id: 0,
        };
        let result = client.upload(&request, on_progress).await.unwrap();
        assert_eq!(result.remote_file_id, "file-1");
        assert_eq!(
            store
                .folder_cache_get("cfg", "root", "Screenshots")
                .unwrap()
                .as_deref(),
            Some("folder-1")
        );
        let progress = progress.lock().unwrap();
        assert_eq!(progress.last().copied(), Some((5, 5)));
        let requests = requests.lock().unwrap();
        assert!(requests.iter().any(|request| {
            request.method == "POST" && request.target.contains("uploadType=multipart")
        }));
    }

    #[tokio::test]
    async fn multipart_upload_rejects_checksum_mismatch() {
        let (base, _) = spawn_mock(|request| {
            if request.method == "GET" && request.target.contains("/files/folder-1") {
                return folder_metadata("folder-1");
            }
            if request.method == "POST" && request.target.starts_with("/upload/drive/v3/files") {
                return upload_metadata("file-1", 5, "00000000000000000000000000000000");
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        store
            .folder_cache_put("cfg", "root", "Screenshots", "folder-1")
            .unwrap();
        let client = test_client(&base, store, &dir.path().join("tokens"));
        let file = dir.path().join("shot.png");
        std::fs::write(&file, b"hello").unwrap();
        let request = UploadRequest {
            local_path: file,
            remote_relative_path: "shot.png".into(),
            remote_root: "Screenshots".into(),
            remote_file_id: String::new(),
            job_id: 0,
            config_id: "cfg".into(),
            local_md5: "5d41402abc4b2a76b9719d911017c592".into(),
            pregenerated_id: "file-1".into(),
            session_uri: String::new(),
            session_size: 0,
            session_remote_id: String::new(),
            lease_id: 0,
        };
        let error = client
            .upload(&request, Arc::new(|_, _| {}))
            .await
            .unwrap_err();
        assert!(
            matches!(error, DriveError::Transient(message) if message.contains("checksum mismatch"))
        );
    }

    #[tokio::test]
    async fn resumable_upload_follows_server_range_offsets() {
        let content = vec![7u8; 6 * 1024 * 1024];
        let dir = tempdir().unwrap();
        let file = dir.path().join("large.png");
        std::fs::write(&file, &content).unwrap();
        let md5 = crate::files::hash_file(&file).unwrap().md5;
        let expected_md5 = md5.clone();
        let (base, requests) = spawn_mock(move |request| {
            if request.method == "GET" && request.target.contains("/files/folder-1") {
                return folder_metadata("folder-1");
            }
            if request.method == "POST"
                && request
                    .target
                    .starts_with("/upload/drive/v3/files?uploadType=resumable")
            {
                let host = request.header("host").unwrap();
                return MockResponse::empty(200).header(
                    "Location",
                    format!(
                        "http://{host}/upload/drive/v3/files?uploadType=resumable&upload_id=sess"
                    ),
                );
            }
            if request.method == "PUT" {
                match request.header("content-range") {
                    Some("bytes 0-4194303/6291456") => {
                        assert_eq!(request.body.len(), 4 * 1024 * 1024);
                        return MockResponse::empty(308).header("Range", "bytes=0-2097151");
                    }
                    Some("bytes 2097152-6291455/6291456") => {
                        assert_eq!(request.body.len(), 4 * 1024 * 1024);
                        return upload_metadata("file-large", 6291456, &expected_md5);
                    }
                    other => panic!("unexpected content-range: {other:?}"),
                }
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        store
            .folder_cache_put("cfg", "root", "Screenshots", "folder-1")
            .unwrap();
        let client = test_client(&base, store, &dir.path().join("tokens"));
        let request = UploadRequest {
            local_path: file,
            remote_relative_path: "large.png".into(),
            remote_root: "Screenshots".into(),
            remote_file_id: String::new(),
            job_id: 0,
            config_id: "cfg".into(),
            local_md5: md5,
            pregenerated_id: "file-large".into(),
            session_uri: String::new(),
            session_size: 0,
            session_remote_id: String::new(),
            lease_id: 0,
        };
        let progress = Arc::new(StdMutex::new(Vec::<(u64, u64)>::new()));
        let sink = Arc::clone(&progress);
        let result = client
            .upload(
                &request,
                Arc::new(move |sent, total| sink.lock().unwrap().push((sent, total))),
            )
            .await
            .unwrap();
        assert_eq!(result.remote_file_id, "file-large");
        let requests = requests.lock().unwrap();
        let ranges: Vec<_> = requests
            .iter()
            .filter(|request| request.method == "PUT")
            .filter_map(|request| request.header("content-range").map(str::to_owned))
            .collect();
        assert_eq!(
            ranges,
            vec!["bytes 0-4194303/6291456", "bytes 2097152-6291455/6291456"]
        );
        let progress = progress.lock().unwrap();
        assert_eq!(progress.last().copied(), Some((6291456, 6291456)));
    }

    #[tokio::test]
    async fn resumes_persisted_session_after_restart() {
        let content = vec![9u8; 6 * 1024 * 1024];
        let dir = tempdir().unwrap();
        let file = dir.path().join("large.png");
        std::fs::write(&file, &content).unwrap();
        let hashes = crate::files::hash_file(&file).unwrap();
        let expected_md5 = hashes.md5.clone();
        let (base, requests) = spawn_mock(move |request| {
            if request.method == "GET" && request.target.contains("/files/folder-1") {
                return folder_metadata("folder-1");
            }
            if request.method == "PUT" {
                match request.header("content-range") {
                    Some("bytes */6291456") => {
                        assert!(request.body.is_empty());
                        return MockResponse::empty(308).header("Range", "bytes=0-2097151");
                    }
                    Some("bytes 2097152-6291455/6291456") => {
                        return upload_metadata("file-large", 6291456, &expected_md5);
                    }
                    other => panic!("unexpected content-range: {other:?}"),
                }
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        store
            .folder_cache_put("cfg", "root", "Screenshots", "folder-1")
            .unwrap();
        store
            .enqueue(
                "cfg",
                &file.to_string_lossy(),
                "large.png",
                &hashes.sha256,
                &hashes.md5,
                "account",
                "Screenshots",
            )
            .unwrap();
        let job = store
            .claim_next(&["cfg".into()], chrono::Utc::now())
            .unwrap()
            .unwrap();
        let session_uri =
            format!("{base}/upload/drive/v3/files?uploadType=resumable&upload_id=sess");
        store
            .set_pregenerated_id(job.id, job.lease_id, "file-large")
            .unwrap();
        store
            .set_session(job.id, job.lease_id, &session_uri, 6 * 1024 * 1024, "")
            .unwrap();
        let client = test_client(&base, store.clone(), &dir.path().join("tokens"));
        let request = UploadRequest {
            local_path: file,
            remote_relative_path: "large.png".into(),
            remote_root: "Screenshots".into(),
            remote_file_id: String::new(),
            job_id: job.id,
            config_id: "cfg".into(),
            local_md5: hashes.md5.clone(),
            pregenerated_id: "file-large".into(),
            session_uri,
            session_size: 6 * 1024 * 1024,
            session_remote_id: String::new(),
            lease_id: job.lease_id,
        };
        let result = client.upload(&request, Arc::new(|_, _| {})).await.unwrap();
        assert_eq!(result.remote_file_id, "file-large");
        let requests = requests.lock().unwrap();
        assert!(
            requests
                .iter()
                .all(|request| request.method != "POST" && request.method != "PATCH")
        );
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.method == "PUT")
                .count(),
            2
        );
        store.mark_success(&job, "file-large").unwrap();
        let reloaded = store
            .claim_next(&["cfg".into()], chrono::Utc::now())
            .unwrap();
        assert!(reloaded.is_none());
    }

    #[tokio::test]
    async fn conflict_recovers_with_files_get_and_verification() {
        let (base, requests) = spawn_mock(|request| {
            if request.method == "GET" && request.target.contains("/files/folder-1") {
                return folder_metadata("folder-1");
            }
            if request.method == "POST"
                && request
                    .target
                    .starts_with("/upload/drive/v3/files?uploadType=multipart")
            {
                return MockResponse::json(
                    409,
                    json!({"error": {"message": "already exists", "errors": [{"reason": "conflict"}]}}),
                );
            }
            if request.method == "GET" && request.target.starts_with("/drive/v3/files/file-1?") {
                return upload_metadata("file-1", 5, "5d41402abc4b2a76b9719d911017c592");
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        store
            .folder_cache_put("cfg", "root", "Screenshots", "folder-1")
            .unwrap();
        let client = test_client(&base, store, &dir.path().join("tokens"));
        let file = dir.path().join("shot.png");
        std::fs::write(&file, b"hello").unwrap();
        let request = UploadRequest {
            local_path: file,
            remote_relative_path: "shot.png".into(),
            remote_root: "Screenshots".into(),
            remote_file_id: String::new(),
            job_id: 0,
            config_id: "cfg".into(),
            local_md5: "5d41402abc4b2a76b9719d911017c592".into(),
            pregenerated_id: "file-1".into(),
            session_uri: String::new(),
            session_size: 0,
            session_remote_id: String::new(),
            lease_id: 0,
        };
        let result = client.upload(&request, Arc::new(|_, _| {})).await.unwrap();
        assert_eq!(result.remote_file_id, "file-1");
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.method == "POST")
                .count(),
            1
        );
        assert!(requests.iter().any(|request| {
            request.method == "GET" && request.target.starts_with("/drive/v3/files/file-1?")
        }));
    }

    #[tokio::test]
    async fn skips_update_when_remote_checksum_matches() {
        let (base, requests) = spawn_mock(|request| {
            if request.method == "GET" && request.target.contains("/files/folder-1") {
                return folder_metadata("folder-1");
            }
            if request.method == "GET" && request.target.starts_with("/drive/v3/files/file-1?") {
                return upload_metadata("file-1", 5, "5d41402abc4b2a76b9719d911017c592");
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        store
            .folder_cache_put("cfg", "root", "Screenshots", "folder-1")
            .unwrap();
        let client = test_client(&base, store, &dir.path().join("tokens"));
        let file = dir.path().join("shot.png");
        std::fs::write(&file, b"hello").unwrap();
        let request = UploadRequest {
            local_path: file,
            remote_relative_path: "shot.png".into(),
            remote_root: "Screenshots".into(),
            remote_file_id: "file-1".into(),
            job_id: 0,
            config_id: "cfg".into(),
            local_md5: "5d41402abc4b2a76b9719d911017c592".into(),
            pregenerated_id: String::new(),
            session_uri: String::new(),
            session_size: 0,
            session_remote_id: String::new(),
            lease_id: 0,
        };
        let result = client.upload(&request, Arc::new(|_, _| {})).await.unwrap();
        assert_eq!(result.remote_file_id, "file-1");
        let requests = requests.lock().unwrap();
        assert!(requests.iter().all(|request| request.method == "GET"));
        assert!(
            !requests
                .iter()
                .any(|request| request.target.contains("/upload/"))
        );
    }

    #[tokio::test]
    async fn refresh_uses_injected_token_endpoint() {
        let (base, requests) = spawn_mock(|request| {
            if request.method == "POST" && request.target == "/token" {
                let body = String::from_utf8_lossy(&request.body);
                assert!(body.contains("grant_type=refresh_token"));
                assert!(body.contains("refresh_token=refresh"));
                return MockResponse::json(
                    200,
                    json!({
                        "access_token": "new-access",
                        "expires_in": 3600,
                        "token_type": "Bearer"
                    }),
                );
            }
            if request.method == "GET" && request.target.starts_with("/drive/v3/about?") {
                assert_eq!(request.header("authorization"), Some("Bearer new-access"));
                return MockResponse::json(
                    200,
                    json!({
                        "user": {"emailAddress": "ada@example.com", "permissionId": "perm-1"},
                        "storageQuota": {"limit": "100", "usage": "10"}
                    }),
                );
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        let credentials = Arc::new(CredentialStore::new(dir.path().join("tokens")).unwrap());
        let oauth = ResolvedClient {
            client_id: "client-id".into(),
            client_secret: "client-secret".into(),
            source: "test",
        };
        let token = OAuthToken {
            access_token: "old-access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: chrono::DateTime::UNIX_EPOCH,
        };
        let client = DriveClient::new(Client::new(), oauth, token, "cfg".into(), credentials)
            .with_store(store)
            .with_endpoints(
                format!("{base}/drive/v3"),
                format!("{base}/upload/drive/v3"),
                format!("{base}/token"),
            );
        let about = client.test().await.unwrap();
        assert_eq!(about.email_address.as_deref(), Some("ada@example.com"));
        let requests = requests.lock().unwrap();
        assert!(
            requests
                .iter()
                .any(|request| request.method == "POST" && request.target == "/token")
        );
    }

    #[tokio::test]
    async fn shared_client_refreshes_once_for_concurrent_requests() {
        let refreshes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&refreshes);
        let (base, _) = spawn_mock(move |request| {
            if request.method == "POST" && request.target == "/token" {
                counter.fetch_add(1, AtomicOrdering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                return MockResponse::json(
                    200,
                    json!({"access_token": "new-access", "expires_in": 3600}),
                );
            }
            if request.method == "GET" && request.target.starts_with("/drive/v3/about?") {
                assert_eq!(request.header("authorization"), Some("Bearer new-access"));
                return MockResponse::json(
                    200,
                    json!({
                        "user": {"emailAddress": "ada@example.com"},
                        "storageQuota": {"limit": "100", "usage": "10"}
                    }),
                );
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        store
            .upsert_account(&crate::store::AccountRecord {
                permission_id: "perm-1".into(),
                email: "ada@example.com".into(),
                display_name: "Ada".into(),
                auth_status: "auth_required".into(),
                storage_limit: None,
                storage_usage: None,
            })
            .unwrap();
        let credentials = Arc::new(CredentialStore::new(dir.path().join("tokens")).unwrap());
        let oauth = ResolvedClient {
            client_id: "client-id".into(),
            client_secret: "client-secret".into(),
            source: "test",
        };
        let token = OAuthToken {
            access_token: "old-access".into(),
            token_type: "Bearer".into(),
            refresh_token: "refresh".into(),
            expires_at: chrono::DateTime::UNIX_EPOCH,
        };
        let client = Arc::new(
            DriveClient::new(
                Client::new(),
                oauth,
                token,
                "account:perm-1".into(),
                credentials.clone(),
            )
            .with_store(store.clone())
            .with_endpoints(
                format!("{base}/drive/v3"),
                format!("{base}/upload/drive/v3"),
                format!("{base}/token"),
            ),
        );
        let (first, second) = tokio::join!(client.test(), client.test());
        assert!(first.is_ok());
        assert!(second.is_ok());
        assert_eq!(refreshes.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            credentials
                .load("account:perm-1")
                .unwrap()
                .unwrap()
                .access_token,
            "new-access"
        );
        assert_eq!(store.list_accounts().unwrap()[0].auth_status, "connected");
    }

    #[tokio::test]
    async fn concurrent_workers_create_one_folder() {
        let create_count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&create_count);
        let (base, requests) = spawn_mock(move |request| {
            if request.method == "GET" && request.target.contains("files/generateIds") {
                return MockResponse::json(200, json!({"ids": ["folder-new"]}));
            }
            if request.method == "GET" && request.target.starts_with("/drive/v3/files?") {
                return MockResponse::json(200, json!({"files": []}));
            }
            if request.method == "POST" && request.target.starts_with("/drive/v3/files?") {
                std::thread::sleep(Duration::from_millis(50));
                counter.fetch_add(1, AtomicOrdering::SeqCst);
                return MockResponse::json(200, json!({"id": "folder-new"}));
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        let client_a = test_client(&base, store.clone(), &dir.path().join("tokens-a"));
        let client_b = test_client(&base, store, &dir.path().join("tokens-b"));
        let (a, b) = tokio::join!(
            client_a.destination_folder("Screenshots", ""),
            client_b.destination_folder("Screenshots", "")
        );
        assert_eq!(a.unwrap(), "folder-new");
        assert_eq!(b.unwrap(), "folder-new");
        assert_eq!(create_count.load(AtomicOrdering::SeqCst), 1);
        let requests = requests.lock().unwrap();
        assert!(
            requests
                .iter()
                .all(|request| !request.target.contains("/files/folder-new")),
            "cache hit under the lock must not verify the folder over the network"
        );
    }

    #[tokio::test]
    async fn cached_folder_resolution_is_local_only() {
        let (base, requests) = spawn_mock(|request| {
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        store
            .folder_cache_put("cfg", "root", "Screenshots", "folder-root")
            .unwrap();
        store
            .folder_cache_put("cfg", "folder-root", "Games", "folder-games")
            .unwrap();
        store
            .folder_cache_put("cfg", "folder-games", "Sub", "folder-sub")
            .unwrap();
        let client = test_client(&base, store, &dir.path().join("tokens"));
        let (a, b) = tokio::join!(
            client.destination_folder("Screenshots", "Games"),
            client.destination_folder("Screenshots", "Games\\Sub")
        );
        assert_eq!(a.unwrap(), "folder-games");
        assert_eq!(b.unwrap(), "folder-sub");
        assert!(requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_cached_folder_is_re_resolved_and_upload_retried_once() {
        let (base, requests) = spawn_mock(|request| {
            if request.method == "GET" && request.target.contains("files/generateIds") {
                return MockResponse::json(200, json!({"ids": ["folder-new"]}));
            }
            if request.method == "GET" && request.target.starts_with("/drive/v3/files?") {
                return MockResponse::json(200, json!({"files": []}));
            }
            if request.method == "POST" && request.target.starts_with("/drive/v3/files?") {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["name"], "Screenshots");
                assert_eq!(body["id"], "folder-new");
                assert_eq!(body["parents"][0], "root");
                return MockResponse::json(200, json!({"id": "folder-new"}));
            }
            if request.method == "POST"
                && request
                    .target
                    .starts_with("/upload/drive/v3/files?uploadType=multipart")
            {
                let body = String::from_utf8_lossy(&request.body);
                if body.contains("\"parents\":[\"folder-old\"]") {
                    return MockResponse::json(
                        404,
                        json!({"error": {"message": "parent folder not found"}}),
                    );
                }
                assert!(body.contains("\"parents\":[\"folder-new\"]"));
                return upload_metadata("file-1", 5, "5d41402abc4b2a76b9719d911017c592");
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        store
            .folder_cache_put("cfg", "root", "Screenshots", "folder-old")
            .unwrap();
        let client = test_client(&base, store.clone(), &dir.path().join("tokens"));
        let file = dir.path().join("shot.png");
        std::fs::write(&file, b"hello").unwrap();
        let request = UploadRequest {
            local_path: file,
            remote_relative_path: "shot.png".into(),
            remote_root: "Screenshots".into(),
            remote_file_id: String::new(),
            job_id: 0,
            config_id: "cfg".into(),
            local_md5: "5d41402abc4b2a76b9719d911017c592".into(),
            pregenerated_id: "file-1".into(),
            session_uri: String::new(),
            session_size: 0,
            session_remote_id: String::new(),
            lease_id: 0,
        };
        let result = client.upload(&request, Arc::new(|_, _| {})).await.unwrap();
        assert_eq!(result.remote_file_id, "file-1");
        assert_eq!(
            store
                .folder_cache_get("cfg", "root", "Screenshots")
                .unwrap()
                .as_deref(),
            Some("folder-new")
        );
        let requests = requests.lock().unwrap();
        let uploads: Vec<_> = requests
            .iter()
            .filter(|request| {
                request.method == "POST"
                    && request
                        .target
                        .starts_with("/upload/drive/v3/files?uploadType=multipart")
            })
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .collect();
        assert_eq!(uploads.len(), 2);
        assert!(uploads[0].contains("\"parents\":[\"folder-old\"]"));
        assert!(uploads[1].contains("\"parents\":[\"folder-new\"]"));
        assert!(
            requests
                .iter()
                .all(|request| !request.target.contains("/files/folder-old")),
            "cache hit must not verify the old folder over the network"
        );
        assert_eq!(
            requests
                .iter()
                .filter(|request| {
                    request.method == "POST" && request.target.starts_with("/drive/v3/files?")
                })
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn missing_cached_parent_during_resolution_is_recovered() {
        let (base, requests) = spawn_mock(|request| {
            if request.method == "GET" && request.target.starts_with("/drive/v3/files?") {
                if request.target.contains("folder-old") {
                    return MockResponse::json(
                        404,
                        json!({"error": {"message": "parent folder not found"}}),
                    );
                }
                if request.target.contains("Screenshots") {
                    return MockResponse::json(200, json!({"files": [{"id": "folder-root-new"}]}));
                }
                if request.target.contains("Games") {
                    return MockResponse::json(200, json!({"files": [{"id": "folder-game-new"}]}));
                }
            }
            panic!("unexpected request: {} {}", request.method, request.target);
        });
        let dir = tempdir().unwrap();
        let store = Arc::new(UploadStore::open(dir.path().join("uploads.db")).unwrap());
        store
            .folder_cache_put("cfg", "root", "Screenshots", "folder-old")
            .unwrap();
        let client = test_client(&base, store.clone(), &dir.path().join("tokens"));
        let id = client
            .destination_folder("Screenshots", "Games")
            .await
            .unwrap();
        assert_eq!(id, "folder-game-new");
        assert_eq!(
            store
                .folder_cache_get("cfg", "root", "Screenshots")
                .unwrap()
                .as_deref(),
            Some("folder-root-new")
        );
        assert_eq!(
            store
                .folder_cache_get("cfg", "folder-root-new", "Games")
                .unwrap()
                .as_deref(),
            Some("folder-game-new")
        );
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.target.contains("folder-old"))
                .count(),
            1
        );
    }
}
