mod commands;
mod config;
mod credentials;
mod drive;
mod engine;
mod files;
mod formats;
mod gallery;
mod logging;
mod nvidia;
mod oauth;
mod oauth_config;
mod paths;
mod service;
mod steam;
mod store;
mod updates;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, WindowEvent};

use crate::commands::{
    WindowState, add_config, check_for_updates, clear_thumbnail_cache, clear_upload_history,
    connect_config, copy_gallery_link, delete_config, disconnect_config, download_update,
    get_autostart, get_gallery, get_status, open_drive_folder, open_gallery_file,
    open_gallery_in_drive, open_log, open_privacy_policy, open_release_page, open_update_folder,
    pick_folder, preview_folder, quit_app, retry_config, retry_job, reveal_gallery_file,
    revoke_account, set_auto_update_check, set_autostart, set_enabled, set_nvidia_account,
    set_nvidia_enabled, set_nvidia_gallery_root, set_steam_account, set_steam_enabled,
    set_steam_lookup_online, set_steam_user, show_main_window, update_config,
};
use crate::paths::AppPaths;
use crate::service::Service;

/// Only the bundled app origins may load in the privileged main webview.
/// Vite's localhost dev server is allowed in debug builds only.
fn is_allowed_webview_url(url: &url::Url, allow_dev: bool) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    match url.scheme() {
        "tauri" => host.eq_ignore_ascii_case("localhost") && url.port().is_none(),
        "http" | "https" => {
            if host.eq_ignore_ascii_case("tauri.localhost") {
                url.port().is_none()
            } else {
                allow_dev
                    && url.scheme() == "http"
                    && (host.eq_ignore_ascii_case("127.0.0.1")
                        || host.eq_ignore_ascii_case("localhost"))
                    && url.port() == Some(1420)
            }
        }
        _ => false,
    }
}

fn create_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Open Screenshot Uploader", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip("Screenshot Uploader")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "quit" => {
                app.state::<WindowState>()
                    .quitting
                    .store(true, Ordering::SeqCst);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

pub fn run() {
    let paths = AppPaths::default().expect("resolve application data directories");
    logging::init(&paths.log_dir).expect("initialize logging");
    let service = Service::new(paths).expect("initialize Screenshot Uploader");
    let background = std::env::args().any(|arg| arg == "--background");

    let application = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--background"]),
        ))
        .register_asynchronous_uri_scheme_protocol("gallery", |ctx, request, responder| {
            let service = ctx.app_handle().state::<Arc<Service>>().inner().clone();
            let uri = request.uri().clone();
            let headers = request.headers().clone();
            gallery::spawn_asset_response(service, uri, headers, move |response| {
                responder.respond(response);
            });
        })
        .manage(service.clone())
        .manage(WindowState::default())
        .invoke_handler(tauri::generate_handler![
            get_status,
            get_gallery,
            open_gallery_file,
            reveal_gallery_file,
            open_gallery_in_drive,
            copy_gallery_link,
            add_config,
            update_config,
            preview_folder,
            set_enabled,
            delete_config,
            clear_thumbnail_cache,
            clear_upload_history,
            retry_config,
            retry_job,
            connect_config,
            disconnect_config,
            revoke_account,
            set_steam_account,
            set_steam_enabled,
            set_steam_lookup_online,
            set_steam_user,
            set_nvidia_account,
            set_nvidia_enabled,
            set_nvidia_gallery_root,
            pick_folder,
            open_drive_folder,
            check_for_updates,
            set_auto_update_check,
            download_update,
            open_update_folder,
            open_release_page,
            open_privacy_policy,
            open_log,
            get_autostart,
            set_autostart,
            quit_app
        ])
        .setup(move |app| {
            let window_config = app
                .config()
                .app
                .windows
                .iter()
                .find(|config| config.label == "main")
                .cloned()
                .expect("main window configuration");
            tauri::WebviewWindowBuilder::from_config(app.handle(), &window_config)?
                .on_navigation(|url| is_allowed_webview_url(url, cfg!(debug_assertions)))
                .on_new_window(|_url, _features| tauri::webview::NewWindowResponse::Deny)
                .build()?;

            let handle = app.handle().clone();
            match create_tray(&handle) {
                Ok(()) => app
                    .state::<WindowState>()
                    .tray_available
                    .store(true, Ordering::SeqCst),
                Err(err) => tracing::warn!(error = %err, "system tray is unavailable"),
            }

            tauri::async_runtime::block_on(async {
                if let Err(err) = service.reload().await {
                    tracing::error!(error = %err, "start upload engine");
                }
                service.start_update_scheduler();
            });

            let show_window = !background
                || !app
                    .state::<WindowState>()
                    .tray_available
                    .load(Ordering::SeqCst);
            if let Some(window) = app.get_webview_window("main") {
                if show_window {
                    window.show()?;
                    window.set_focus()?;
                } else {
                    let _ = window.hide();
                }
            }
            tracing::info!("application started");
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let state = window.app_handle().state::<WindowState>();
                if state.tray_available.load(Ordering::SeqCst)
                    && !state.quitting.load(Ordering::SeqCst)
                {
                    api.prevent_close();
                    let _ = window.emit("window-visibility", false);
                    let _ = window.hide();
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building Screenshot Uploader");

    application.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            let service = app_handle.state::<Arc<Service>>();
            tauri::async_runtime::block_on(service.engine.shutdown());
            tracing::info!("application stopped");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(raw: &str) -> url::Url {
        url::Url::parse(raw).unwrap()
    }

    #[test]
    fn allows_only_app_origins_for_webview_navigation() {
        for allowed in [
            "tauri://localhost/",
            "tauri://localhost/index.html#/gallery",
            "http://tauri.localhost/",
            "https://tauri.localhost/index.html",
        ] {
            assert!(
                is_allowed_webview_url(&url(allowed), false),
                "URL should be allowed: {allowed}"
            );
        }
        for blocked in [
            "http://127.0.0.1:1420/",
            "http://localhost:1420/",
            "https://evil.example/",
            "http://tauri.localhost.evil.example/",
            "tauri://evil.example/",
            "file:///C:/Windows/System32/drivers/etc/hosts",
            "javascript:alert(1)",
            "about:blank",
            "http://user@tauri.localhost/",
        ] {
            assert!(
                !is_allowed_webview_url(&url(blocked), false),
                "URL should be blocked in release: {blocked}"
            );
        }
    }

    #[test]
    fn allows_vite_dev_origin_only_in_debug_builds() {
        for allowed in [
            "http://127.0.0.1:1420/",
            "http://127.0.0.1:1420/index.html#/gallery",
            "http://localhost:1420/",
        ] {
            assert!(
                is_allowed_webview_url(&url(allowed), true),
                "dev URL should be allowed: {allowed}"
            );
        }
        for blocked in [
            "http://127.0.0.1:1421/",
            "https://127.0.0.1:1420/",
            "http://127.0.0.1.evil.example:1420/",
            "https://evil.example/",
        ] {
            assert!(
                !is_allowed_webview_url(&url(blocked), true),
                "URL should be blocked: {blocked}"
            );
        }
    }
}
