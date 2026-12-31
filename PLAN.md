# Screenshot Uploader Implementation Plan

## Recommended approach

Build a **Go desktop application using Fyne**, with a persistent upload queue and a provider abstraction. Start with **Google Drive**, while keeping the design ready for Dropbox, OneDrive, or S3-compatible storage.

This is a good fit because Go provides:

- Straightforward cross-platform builds for Windows, macOS, and Linux.
- Good concurrency support for watchers, upload workers, and retries.
- An official Google Drive API client.
- Lower runtime overhead than Electron or Python-based desktop applications.
- A single background process without requiring a separate service and GUI.

The main trade-off is that Fyne applications look consistent rather than completely native. If visual polish is more important than implementation simplicity, **Tauri with React and a Rust backend** would be the main alternative.

## 1. Technology stack

| Area | Recommended choice | Purpose |
|---|---|---|
| Language | **Go** | Application core, background workers, uploads |
| GUI | **Fyne v2** | Configuration window, folder selection, status screens |
| Tray and notifications | **Fyne desktop APIs** | Background operation and status notifications |
| Filesystem events | **`fsnotify/fsnotify`** | Detect created and modified files |
| Recursive watching | Custom directory-watch manager | Add/remove watches for nested directories |
| Missed-event recovery | Periodic filesystem scans | Reconcile filesystem state with upload history |
| Google authorization | **`golang.org/x/oauth2`** | OAuth 2.0 authorization and token refresh |
| Google Drive | **Official Drive v3 Go client** | Folder creation and resumable uploads |
| Configuration | Versioned JSON with atomic writes | Store application and folder configurations |
| Upload queue/history | **SQLite**, using `modernc.org/sqlite` | Survive restarts and prevent duplicate uploads |
| Credential storage | **`zalando/go-keyring`** | Windows Credential Manager, macOS Keychain, Linux Secret Service |
| Logging | **`log/slog`** with rotating files | Diagnostics without logging tokens or sensitive data |
| Builds | **Fyne packaging tools + GitHub Actions** | Build and test on all three operating systems |

Fyne still has native build prerequisites, particularly on Linux, so packaging should be handled by CI rather than assuming dependency-free cross-compilation.

## 2. High-level architecture

```text
                 Fyne configuration GUI
                          |
                  Application coordinator
                          |
        +-----------------+------------------+
        |                                    |
 Recursive watcher                    Configuration store
 + startup scans                      + account references
 + periodic scans
        |
 File stability checker
        |
 Persistent SQLite upload queue
        |
 Bounded upload worker pool
        |
 Provider interface
        |
 Google Drive implementation
```

Use separate goroutines for watching, scanning, scheduling, and uploading. The GUI should only observe status and change configuration; it should never perform filesystem scans or uploads synchronously.

### Background-process model

For the first version, use **one per-user desktop process**:

- Start automatically when the user logs in.
- Closing the configuration window hides it while uploads continue.
- A tray menu provides **Open**, **Pause/Resume**, and **Quit**.
- Only **Quit** stops the background workers.
- Support a `--background` launch option for login startup.
- Use a single-instance guard to prevent duplicate watchers and uploads.

This is simpler than building a system service plus a separate GUI. It does mean “background” requires the user to be logged in. Running before login or on a headless server would require a separate daemon architecture.

Linux tray behavior varies between desktop environments, so provide a launcher/IPC path that can reopen the configuration window even when no tray is available.

## 3. Multiple configurations

Each configuration should contain:

- Stable internal ID and display name.
- Enabled/paused state.
- Local root folder.
- Provider type.
- Provider account reference.
- Remote root folder ID.
- Included image extensions or glob patterns.
- Optional exclusion patterns.
- Provider-specific settings.

For example:

- `Work Screenshots` -> Google Drive account A -> `Screenshots/Work`
- `Personal Images` -> Google Drive account B -> `Pictures/Uploads`
- A future configuration -> Dropbox -> `/Screenshots`

Each enabled configuration gets its own watcher and reconciliation scanner. Upload workers can be shared, with rate limits applied per provider account.

Allow the same local folder to be uploaded to different providers, but warn about overlapping local roots that could create accidental duplicates.

## 4. File detection and nested-folder handling

`fsnotify` should be treated as a notification mechanism, not the sole source of truth.

### Startup

1. Load and validate all enabled configurations.
2. Recover interrupted queue entries.
3. Recursively scan every configured root.
4. Add a watch to every existing directory.
5. Enqueue new or changed image files.
6. Start filesystem watchers and periodic reconciliation.

### Runtime events

For each relevant create/write/rename event:

1. Verify that the path remains inside the configured root.
2. Apply extension and exclusion filters.
3. Ignore symlinks by default, avoiding recursive symlink loops.
4. Debounce repeated events for the same file.
5. Wait until the file is stable before enqueueing it.

A file is stable when:

- Its size and modification time remain unchanged across multiple checks.
- It can be opened successfully for reading.
- No new write events arrive during a short quiet period.

This prevents partially written screenshots from being uploaded. Stability checks should run independently per file so one large growing file does not block others.

When a new directory appears:

- Add watches to its entire subtree.
- Immediately scan that subtree, because files may have been created before the watches were installed.

Run a full reconciliation scan periodically, such as every five minutes, and after watcher errors or filesystem disconnect/reconnect events. This covers dropped events, network drives, and platform-specific watcher limitations.

## 5. Reliable upload pipeline

Use a persistent state machine such as:

```text
discovered -> stabilizing -> queued -> uploading -> uploaded
                              \-> retry_wait
                              \-> failed
                              \-> cancelled
```

For every local item, record:

- Configuration ID and relative path.
- Size, modification time, and content hash.
- Upload state and attempt count.
- Next retry time.
- Remote folder and file IDs.
- Last successful fingerprint.
- Last error and timestamps.

The content fingerprint prevents filesystem event storms and application restarts from causing duplicate uploads.

### Upload behavior

- Use a small bounded worker pool, initially two or three concurrent uploads per account.
- Create missing remote directories according to the local relative path.
- Cache local-directory-to-Drive-folder-ID mappings.
- Use Drive resumable uploads rather than relying only on simple uploads.
- Refresh OAuth tokens automatically.
- Retry network failures, HTTP 408, 429, and 5xx responses with exponential backoff and jitter.
- Respect `Retry-After` where supplied.
- Treat permission errors and invalid authorization as user-action-required failures.
- Verify the uploaded size and provider checksum when available.
- Recover interrupted `uploading` records as `queued` after a restart.

For v1, use **upload-only semantics**:

- New files are uploaded.
- Changes to an already uploaded file update the stored remote file as a new revision.
- Local deletions do **not** delete remote files.
- Renames may be treated as a new file; reliable rename synchronization can be added later.

## 6. Google Drive authorization and remote layout

Use the installed-application OAuth flow:

1. Open the user's system browser.
2. Start a temporary loopback HTTP listener.
3. Use Authorization Code flow with PKCE.
4. Store refresh tokens in the operating system keychain.
5. Keep only an account ID and non-sensitive profile information in configuration.

Ship one **application-owned** OAuth client instead of asking each user for credentials. Inject its client ID and secret into release binaries at build time, with environment overrides for development and a legacy configuration fallback. End users only complete Google sign-in. The embedded desktop client secret is necessarily extractable and must not be treated as a confidential server secret.

Prefer the restricted **`drive.file`** scope. To make that work cleanly, v1 should upload beneath an app-managed Drive folder such as `Screenshot Uploader`.

Selecting an arbitrary pre-existing Drive folder may require a Drive picker or broader Drive permissions. That should be a deliberate product decision rather than silently requesting full Drive access.

The provider interface should support operations such as:

- Connect/disconnect account.
- Test authorization.
- Ensure a remote folder exists.
- Upload or update a file.
- Report progress.
- Classify retryable and permanent errors.

The watcher and queue should not contain Google Drive-specific logic.

## 7. GUI screens

Keep the GUI small:

### Configuration list

- Name, provider, local folder, and remote destination.
- Enabled/paused state.
- Current status: watching, offline, authorization required, or failed.
- Queue length and last successful upload.
- Add, edit, duplicate, and remove actions.

### Configuration editor

- Configuration name.
- Local folder picker.
- Provider selector.
- Account connect/disconnect control.
- Remote destination.
- Image filters and exclusions.
- Test-connection action.

### Activity screen

- Recent uploads and failures.
- Current progress.
- Retry-now action.
- Open-log action.
- Clear explanation of whether an error is transient or requires user action.

Removing a configuration should stop its watchers and pending jobs but never delete remote files.

## 8. Implementation phases

1. **Technical validation**
   - Verify Fyne folder selection, tray behavior, and hidden-window operation on all three platforms.
   - Prototype Google OAuth, token refresh, nested-folder creation, and resumable upload.

2. **Application core**
   - Define configuration models, provider interfaces, platform paths, logging, and the SQLite schema.
   - Add JSON schema versioning and atomic configuration updates.

3. **Google Drive provider**
   - Implement account connection, keychain storage, remote folder mapping, uploads, and error classification.

4. **Filesystem pipeline**
   - Implement recursive watches, dynamic nested-directory handling, stability checks, startup scans, and reconciliation.

5. **Persistent scheduler**
   - Add queue recovery, deduplication, bounded concurrency, retries, pause/resume, and graceful shutdown.

6. **GUI and desktop integration**
   - Build configuration and activity screens.
   - Add tray behavior, single-instance handling, notifications, and per-user login startup:
     - Windows: per-user Run registry entry.
     - macOS: user LaunchAgent or native login-item integration.
     - Linux: XDG autostart desktop entry.

7. **Packaging and hardening**
   - CI test/build matrix for Windows, macOS, and Linux.
   - Platform installers and application icons.
   - Windows signing and macOS signing/notarization for releases.
   - Linux packages and documented desktop-environment requirements.

## 9. Testing and acceptance criteria

Use a fake provider for most tests, with opt-in Google Drive integration tests using a dedicated test account.

Important scenarios include:

- Existing nested folders at startup.
- Nested folders created while running.
- Files created immediately inside newly created folders.
- Duplicate filesystem events.
- Slowly written or locked files.
- Offline-to-online recovery.
- Token expiration and revoked authorization.
- Restart during queued and active uploads.
- Filesystem watcher failure and reconciliation.
- Multiple configurations uploading independently.
- External drive disconnects.
- Rename, deletion, and filename-collision behavior.

The MVP is complete when:

1. A new image in any nested folder uploads without restarting the app.
2. Partially written files are never uploaded.
3. Restarting the application does not duplicate already completed uploads.
4. Offline uploads resume automatically.
5. Closing the GUI does not stop uploads; explicit Quit does.
6. Multiple configurations operate independently.
7. Authorization and permanent upload failures are clearly visible in the GUI.

## 10. Initial implementation scope

The first implementation slice established by this repository includes:

- Cross-platform Go application structure.
- Versioned JSON configuration with multiple folders.
- Recursive `fsnotify` watching and periodic reconciliation.
- File-stability debounce before upload.
- SQLite upload queue with restart recovery and deduplication.
- Google Drive OAuth using a loopback callback and `drive.file`.
- One application-owned OAuth client embedded at build time, so end users only sign in.
- Resumable Drive uploads, nested remote folders, and retry/backoff.
- Fyne configuration UI, tray behavior, and background operation.
- OS keychain token storage with a protected file fallback.
- Core unit tests and documented build requirements.

Login autostart, single-instance handoff, release signing, and installers remain follow-up work.
