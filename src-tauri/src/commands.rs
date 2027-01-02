use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_autostart::ManagerExt;

use crate::config::{Config, ConfigInput};
use crate::logging;
use crate::service::{
    AppStatus, ClearHistoryOutcome, ClearThumbnailsOutcome, ConnectOutcome,
    DEFAULT_GALLERY_PAGE_LIMIT, FolderPreview, GalleryPage, RevokeOutcome, Service,
};
use crate::updates::{DownloadedUpdate, UpdateStatus};

#[derive(Default)]
pub struct WindowState {
    pub quitting: AtomicBool,
    pub tray_available: AtomicBool,
}

pub fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        let _ = window.emit("window-visibility", true);
    }
}

fn text_error(err: impl std::fmt::Display) -> String {
    err.to_string()
}

#[tauri::command]
pub async fn get_status(service: State<'_, Arc<Service>>) -> Result<AppStatus, String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.status())
        .await
        .map_err(text_error)?
        .map_err(text_error)
}

#[tauri::command]
pub async fn get_gallery(
    service: State<'_, Arc<Service>>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<GalleryPage, String> {
    let service = service.inner().clone();
    let offset = offset.unwrap_or(0);
    let limit = limit.unwrap_or(DEFAULT_GALLERY_PAGE_LIMIT);
    tokio::task::spawn_blocking(move || service.gallery_page(offset, limit))
        .await
        .map_err(text_error)?
        .map_err(text_error)
}

#[tauri::command]
pub async fn open_gallery_file(
    service: State<'_, Arc<Service>>,
    job_id: i64,
) -> Result<(), String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.open_gallery_file(job_id))
        .await
        .map_err(text_error)?
        .map_err(text_error)
}

#[tauri::command]
pub async fn reveal_gallery_file(
    service: State<'_, Arc<Service>>,
    job_id: i64,
) -> Result<(), String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.reveal_gallery_file(job_id))
        .await
        .map_err(text_error)?
        .map_err(text_error)
}

#[tauri::command]
pub async fn open_gallery_in_drive(
    service: State<'_, Arc<Service>>,
    job_id: i64,
) -> Result<(), String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.open_gallery_in_drive(job_id))
        .await
        .map_err(text_error)?
        .map_err(text_error)
}

#[tauri::command]
pub async fn copy_gallery_link(
    service: State<'_, Arc<Service>>,
    job_id: i64,
) -> Result<(), String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.copy_gallery_link(job_id))
        .await
        .map_err(text_error)?
        .map_err(text_error)
}

#[tauri::command]
pub async fn add_config(
    service: State<'_, Arc<Service>>,
    input: ConfigInput,
) -> Result<Config, String> {
    service.add_config(input).await.map_err(text_error)
}

#[tauri::command]
pub async fn update_config(
    service: State<'_, Arc<Service>>,
    id: String,
    input: ConfigInput,
) -> Result<Config, String> {
    service.update_config(&id, input).await.map_err(text_error)
}

#[tauri::command]
pub async fn preview_folder(
    local_root: String,
    include_extensions: Option<Vec<String>>,
    exclude_patterns: Option<Vec<String>>,
) -> Result<FolderPreview, String> {
    tokio::task::spawn_blocking(move || {
        Service::preview_folder(&local_root, include_extensions, exclude_patterns)
    })
    .await
    .map_err(text_error)?
    .map_err(text_error)
}

#[tauri::command]
pub async fn set_enabled(
    service: State<'_, Arc<Service>>,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    service.set_enabled(&id, enabled).await.map_err(text_error)
}

#[tauri::command]
pub async fn delete_config(service: State<'_, Arc<Service>>, id: String) -> Result<(), String> {
    service.delete_config(&id).await.map_err(text_error)
}

#[tauri::command]
pub async fn clear_thumbnail_cache(
    service: State<'_, Arc<Service>>,
) -> Result<ClearThumbnailsOutcome, String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.clear_thumbnail_cache())
        .await
        .map_err(text_error)?
        .map_err(text_error)
}

#[tauri::command]
pub async fn clear_upload_history(
    service: State<'_, Arc<Service>>,
) -> Result<ClearHistoryOutcome, String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.clear_upload_history())
        .await
        .map_err(text_error)?
        .map_err(text_error)
}

#[tauri::command]
pub async fn retry_config(service: State<'_, Arc<Service>>, id: String) -> Result<(), String> {
    service.retry_config(&id).await.map_err(text_error)
}

#[tauri::command]
pub async fn retry_job(service: State<'_, Arc<Service>>, job_id: i64) -> Result<(), String> {
    service.retry_job(job_id).await.map_err(text_error)
}

#[tauri::command]
pub async fn connect_config(
    service: State<'_, Arc<Service>>,
    id: String,
) -> Result<ConnectOutcome, String> {
    service.connect(&id).await.map_err(text_error)
}

#[tauri::command]
pub async fn disconnect_config(service: State<'_, Arc<Service>>, id: String) -> Result<(), String> {
    service.disconnect(&id).await.map_err(text_error)
}

#[tauri::command]
pub async fn revoke_account(
    service: State<'_, Arc<Service>>,
    account_id: String,
) -> Result<RevokeOutcome, String> {
    service
        .revoke_account(&account_id)
        .await
        .map_err(text_error)
}

#[tauri::command]
pub async fn set_steam_account(
    service: State<'_, Arc<Service>>,
    account_id: Option<String>,
) -> Result<(), String> {
    service
        .set_steam_account(account_id)
        .await
        .map_err(text_error)
}

#[tauri::command]
pub async fn set_nvidia_account(
    service: State<'_, Arc<Service>>,
    account_id: Option<String>,
) -> Result<(), String> {
    service
        .set_nvidia_account(account_id)
        .await
        .map_err(text_error)
}

#[tauri::command]
pub async fn set_steam_enabled(
    service: State<'_, Arc<Service>>,
    enabled: bool,
) -> Result<(), String> {
    service.set_steam_enabled(enabled).await.map_err(text_error)
}

#[tauri::command]
pub async fn set_steam_user(
    service: State<'_, Arc<Service>>,
    user_id: String,
) -> Result<(), String> {
    service.set_steam_user(&user_id).await.map_err(text_error)
}

#[tauri::command]
pub async fn set_nvidia_enabled(
    service: State<'_, Arc<Service>>,
    enabled: bool,
) -> Result<(), String> {
    service
        .set_nvidia_enabled(enabled)
        .await
        .map_err(text_error)
}

#[tauri::command]
pub async fn set_nvidia_gallery_root(
    service: State<'_, Arc<Service>>,
    gallery_root: Option<String>,
) -> Result<(), String> {
    service
        .set_nvidia_gallery_root(gallery_root)
        .await
        .map_err(text_error)
}

#[tauri::command]
pub async fn open_drive_folder(service: State<'_, Arc<Service>>, id: String) -> Result<(), String> {
    service.open_drive_folder(&id).await.map_err(text_error)
}

#[tauri::command]
pub async fn check_for_updates(service: State<'_, Arc<Service>>) -> Result<UpdateStatus, String> {
    service.check_for_updates().await.map_err(text_error)
}

#[tauri::command]
pub async fn set_auto_update_check(
    service: State<'_, Arc<Service>>,
    enabled: bool,
) -> Result<(), String> {
    service
        .set_auto_update_check(enabled)
        .await
        .map_err(text_error)
}

#[tauri::command]
pub async fn set_steam_lookup_online(
    service: State<'_, Arc<Service>>,
    enabled: bool,
) -> Result<(), String> {
    service
        .set_steam_lookup_online(enabled)
        .await
        .map_err(text_error)
}

#[tauri::command]
pub async fn download_update(
    app: AppHandle,
    service: State<'_, Arc<Service>>,
) -> Result<DownloadedUpdate, String> {
    let mut last_emit: Option<Instant> = None;
    let mut last_percent: Option<u64> = None;
    service
        .download_update(move |progress| {
            let now = Instant::now();
            let percent = progress.total_bytes.and_then(|total| {
                progress
                    .downloaded_bytes
                    .saturating_mul(100)
                    .checked_div(total)
            });
            let significant = last_emit
                .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(120))
                || percent != last_percent
                || progress
                    .total_bytes
                    .is_some_and(|total| progress.downloaded_bytes == total);
            if significant {
                last_emit = Some(now);
                last_percent = percent;
                let _ = app.emit("update-download-progress", progress);
            }
        })
        .await
        .map_err(text_error)
}

#[tauri::command]
pub fn open_update_folder(service: State<'_, Arc<Service>>) -> Result<(), String> {
    service.open_update_folder().map_err(text_error)
}

#[tauri::command]
pub fn open_release_page(service: State<'_, Arc<Service>>, url: String) -> Result<(), String> {
    service.open_release_page(&url).map_err(text_error)
}

#[tauri::command]
pub fn open_privacy_policy(service: State<'_, Arc<Service>>) -> Result<(), String> {
    service.open_privacy_policy().map_err(text_error)
}

#[tauri::command]
pub async fn pick_folder() -> Option<String> {
    rfd::AsyncFileDialog::new()
        .set_title("Choose a folder to watch")
        .pick_folder()
        .await
        .map(|handle| handle.path().to_string_lossy().into_owned())
}

#[tauri::command]
pub fn open_log(service: State<'_, Arc<Service>>) -> Result<(), String> {
    open::that(logging::latest_log_file(&service.paths.log_dir)).map_err(text_error)
}

#[tauri::command]
pub fn get_autostart(app: AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(text_error)
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let manager = app.autolaunch();
    if enabled {
        manager.enable().map_err(text_error)?;
    } else {
        manager.disable().map_err(text_error)?;
    }
    manager.is_enabled().map_err(text_error)
}

#[tauri::command]
pub fn quit_app(app: AppHandle, state: State<'_, WindowState>) {
    state.quitting.store(true, Ordering::SeqCst);
    app.exit(0);
}
