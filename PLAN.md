# Screenshot Uploader — Rust/Tauri Plan

## Goal

Replace the Go/Fyne implementation with a Rust desktop backend and a Svelte UI hosted by Tauri 2, while preserving the existing product behavior and user data.

The Go implementation is the baseline on `main`. Migration work lives on `migration/rust`.

## Stack

| Area | Choice |
|---|---|
| Desktop shell | Tauri 2 |
| Backend | Rust 2024 edition, Tokio |
| UI | Svelte 5 + TypeScript + Vite |
| Filesystem watching | notify 9, recursive mode, debounced stability checks |
| Reconciliation | Five-minute background scan with stable-file fingerprints |
| Queue | SQLite via rusqlite (`bundled`), same schema as Go |
| Configuration | serde JSON, atomic writes, compatible camelCase schema |
| OAuth | Loopback listener + PKCE, `drive.file`, manual reqwest token calls |
| Drive API | Drive v3 REST, folder search/create, resumable upload sessions |
| Credentials | keyring crate + protected-file fallback |
| Desktop integration | Tauri tray, single-instance plugin, autostart plugin, rfd folder picker |
| Logging | tracing + rolling file appender |

## Architecture

```text
Svelte 5 UI
   │ invoke() commands, 1.5s status poll
   ▼
commands.rs
   ▼
Service ── ConfigStore (JSON)          Engine
   │       CredentialStore (keychain)     ├── per-config notify watcher supervisor
   │       UploadStore (SQLite)           ├── per-config scanner task
   └── OAuth client resolution            ├── three worker tasks
                                          ├── DriveClient per connected config
                                          └── RuntimeSnapshot (status/errors)
```

### Runtime lifecycle

- A single Rust process with tray integration.
- Closing the window hides it when the tray is available.
- Explicit Quit stops background tasks; interrupted uploads return to the queue on restart.
- Single-instance plugin shows the existing window when launched again.
- `--background` starts hidden for login autostart.
- Engine reload cancels old watchers/scanners/workers, recovers interrupted jobs, loads tokens, and starts a fresh generation.

### Filesystem pipeline

- `notify` recursive watcher per enabled configuration.
- New or modified candidate files wait for an 800 ms debounce and two metadata checks 600 ms apart, then hashing must leave size/mtime unchanged.
- Newly created directories are explicitly watched and scanned for files written before watch registration.
- Watcher failures are surfaced and retried every five seconds.
- A five-minute scan uses the same filters and hashes only files older than two seconds whose metadata remains stable during hashing.
- Symlinks are never followed; hidden paths and common VCS/dependency directories are skipped.
- Extension and glob exclusion filters match the Go behavior.

### Upload queue

The SQLite schema is unchanged from the Go baseline: unique `(config_id, relative_path)`, fingerprint, state, remote file ID, attempts, next attempt time, last error, timestamps.

- Atomic upsert suppresses unchanged content and requeues changed content while retaining the remote file ID.
- Canceled jobs are requeued if the same file reappears.
- Claim only selects jobs for currently authenticated configurations.
- Content changes during upload keep the newer fingerprint queued.
- Transient failures use exponential backoff; auth failures wait longer; permanent failures require **Retry queue**.
- Three shared workers upload concurrently. Folder creation is serialized per Drive client.

### Steam Screenshots integration

- Top-level `steam` settings in schema v2: `enabled`, optional `userId`, and `remoteRoot` defaulting to `Steam Screenshots`.
- Steam discovery checks Windows registry values, `Program Files` locations, and standard macOS/Linux Steam directories.
- `config/loginusers.vdf` uses SteamID64 keys; they are converted to 32-bit account IDs before matching `userdata/<AccountID>` folders.
- Account selection prefers the configured ID, then a single account, then one `MostRecent`/`AutoLogin` account, then the latest login timestamp. Multiple ambiguous accounts show a chooser.
- Enabling creates an in-memory synthetic configuration (`steam-<AccountID>`) with local root `.../760/remote`; it is never written to `config.json`.
- The synthetic config reuses watcher, scanner, queue, retry, and worker infrastructure. Its filter accepts only `<numeric AppID>/screenshots/<image>` paths and `.jpg`/`.jpeg`/`.png`.
- Existing Google tokens are copied to the Steam credential key when enabling or choosing an account so a second sign-in is normally unnecessary. Connecting/disconnecting Steam independently remains supported.
- Game names resolve in order: installed app manifests across all Steam libraries → public Steam Store `appdetails` API (no key) → cached name → `Steam App <AppID>` fallback. Failed Store lookups are retried after 15 minutes.
- Successful game-name lookups are cached in `data/steam_games.json`.
- Upload mapping: `<AppID>/screenshots/<tail>` becomes `<Game Name> [AppID]/<tail>` under the `Steam Screenshots` Drive root. Folder names are sanitized for Drive and capped at 80 characters.
- A dedicated Svelte Steam card provides the **Enable Upload for Steam Screenshots** one-click toggle, detected account/path, account chooser, connection controls, queue counts, and errors.

### NVIDIA Screenshots integration

- Top-level `nvidia` settings in schema v3: `enabled`, optional manual `galleryRoot`, and `remoteRoot` defaulting to `NVIDIA Screenshots`.
- Discovers the active gallery from `UGCTracker.json` under `%LOCALAPPDATA%\NVIDIA Corporation\NVIDIA Overlay` (with minor layout fallbacks), retrying briefly if the tracker is temporarily locked or mid-write.
- Infers each candidate root by walking up from image entries to the profile folder, ignores missing roots, and prefers the root with the newest image entry with image count as a tiebreaker. Videos are never considered.
- A manual gallery folder can be selected in the NVIDIA card; clearing the override re-runs tracker detection. Changing the folder reloads the synthetic integration.
- Enabling creates an in-memory synthetic configuration (`nvidia-screenshots`) with filesystem integration marker `Nvidia`; it is never written to `config.json`.
- The NVIDIA filter accepts only `<profile>/<image>` and nested paths below a profile folder for `.png`, `.jpg`, and `.jpeg`. Root-level images, `.mp4` recordings, hidden paths, symlinks, and non-images are ignored.
- Upload mapping: `<profile>/<tail>` becomes `<sanitized profile>/<tail>` under the `NVIDIA Screenshots` Drive root.
- Existing Google tokens are copied to the NVIDIA credential key when enabling so sign-in is normally reused. Connecting, disconnecting, retrying, and disabling are independent from Steam and ordinary folders.
- A dedicated Svelte NVIDIA card shows the detected or manual gallery path, detection source, destination, status, queue counts, folder controls, and connection actions. Activity rows use a distinct NVIDIA icon.

### OAuth and Google Drive

- One application-owned Desktop OAuth client.
- Credential precedence: runtime env (`SU_GOOGLE_CLIENT_ID`, `SU_GOOGLE_CLIENT_SECRET`) → compile-time embedded values → legacy config fields.
- Release build scripts require the environment variables and pass them to `cargo build`; `option_env!` captures them at compile time.
- Sign-in uses a loopback listener, state value, PKCE S256, `drive.file`, offline access, and consent prompt.
- The token is tested against Drive before being saved; tokens live in the OS keychain with file fallback.
- Access tokens refresh automatically. Refreshed tokens are written back to the credential store.
- Remote folders use an app-owned hierarchy. Existing app-created files with the same name are updated.
- Connected folder, Steam, and NVIDIA cards can open the destination Drive folder in the default browser; the folder hierarchy is resolved or created through the Drive API first.
- Upload uses a resumable upload session and streams the file body once. Reported size is verified.
- HTTP 401 triggers one forced refresh. HTTP 403 rate limits retry; storage quota is permanent; permission failures require reconnection. 408/429/5xx retry.

### UI

- Add/edit/remove folders, enable/pause switch, connect/reconnect/disconnect, retry queue.
- Folder picker and path inputs.
- Status cards with watching/connected state, queue counts, last upload time, and latest error.
- Browser sign-in overlay, confirmation dialogs, toast notifications, log opener.
- Launch-at-login footer toggle.
- Warning banner when a development build has no OAuth client.
- Styled for light and dark system colour schemes.

## Compatibility

- Read and write `config.json` in the Go camelCase format.
- Read OAuth token JSON using Go's `expiry` field.
- Keep the SQLite `uploads` table schema and states.
- Go and Rust builds should not run simultaneously against the same database during migration testing.

## Implementation status

Completed:

- Git baseline `main` (Rust/Tauri), `migration/rust` reference branch, and `feature/steam-screenshots` integration branch.
- Rust backend modules, Svelte UI, Tauri tray/single-instance/autostart.
- Rust-native watcher, scanner, queue, workers, OAuth, Drive client.
- Steam Screenshots integration: discovery, account selection, VDF parsing, game-name resolution/cache, synthetic watcher, Drive game folders, one-click Svelte card.
- NVIDIA Screenshots integration: tracker discovery with custom roots, manual folder fallback/re-detect, image-only filter and profile path mapping, synthetic watcher, credential reuse, one-click Svelte card.
- Existing config/token compatibility; schema v3 migration adds Steam and NVIDIA settings.
- Unit/integration tests, Clippy clean, Svelte check clean.
- Windows debug and release builds verified.
- Windows NSIS installer support: per-user install, Start Menu shortcut, WebView2 bootstrapper, uninstall registration, GUI-subsystem release executable, build script copies `Screenshot-Uploader-Setup.exe` and portable exe to `build/`.
- Installer bundle built and inspected (4.08 MiB, unsigned test build with dummy credentials removed afterward).
- Build-time OAuth injection verified with test credentials.
- Isolated smoke tests for empty state, folder status, watcher discovery, embedded OAuth source, and real Steam account/path discovery.
- GitHub Actions Windows CI (`ci.yml`) for `main` pushes and pull requests, plus tag-triggered release workflow (`release.yml`) publishing an unsigned NSIS installer, portable executable, and checksums.
- Release workflow checks out full history, builds a release summary from commits since the previous merged tag with a published GitHub Release (ignoring failed-release tags), and publishes via `gh release create --notes-file release-notes.md --verify-tag` instead of a third-party action or GitHub's automatic commit list.
- Project-level `publish-release` OpenCode skill with preflight, summary generation, and guarded publish scripts; preflight checks branch, clean/synced `main`, six version fields, newer version and new commits since previous release, summary generation, required files, secret references/names, production environment, missing tags/releases, and green CI for the exact HEAD.
- `production` GitHub environment for release OAuth secrets; CI uses no secrets and only read permissions.
- Per-file upload activity: Drive body streaming reports bytes uploaded to shared engine state; status merges live progress with the 100 most recent SQLite queue rows; Svelte activity panel shows state badges, progress bars, uploaded/total bytes, partial progress after interruption/failure, and per-file errors.
- Open in Google Drive action for connected folder, Steam, and NVIDIA destinations using the default browser.

Follow-up:

1. Live Google OAuth/Drive test with real credentials and a test account.
2. Cross-platform CI for Windows, macOS, Linux; verify tray/keychain/autostart differences.
3. Windows code signing, auto-updaters, and macOS/Linux installer bundles with notarization.
4. Optional Drive folder picker.
5. Provider abstraction expansion beyond Google Drive.
6. Per-file cancel/pause controls and searchable multi-day activity history.

## Verification commands

```bash
npm run check
npm run build
cargo test --manifest-path src-tauri/Cargo.toml
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
npm run bundle:windows   # checked-in CLI via package.json; requires NSIS on Windows
```

Release build:

```powershell
$env:SU_GOOGLE_CLIENT_ID = "..."
$env:SU_GOOGLE_CLIENT_SECRET = "..."
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build.ps1
```

## Acceptance criteria

1. New images, including those in newly created nested folders, are queued and uploaded without restart.
2. Unstable or partially written files are not uploaded.
3. Restart does not duplicate completed uploads; interrupted jobs resume.
4. Network failures retry with backoff.
5. Closing the window keeps the app running in the tray; Quit stops it.
6. Multiple configurations operate independently with separate account tokens.
7. End users never enter API keys or OAuth client credentials.
8. Existing Go user configuration and queue data remain readable.
9. Enabling Steam Screenshots automatically finds the Steam account and routes each screenshot to `Steam Screenshots/<Game Name> [AppID]/`.
10. Enabling NVIDIA Screenshots discovers the configured gallery (or accepts a manual folder), ignores videos and root-level files, and routes profile images to `NVIDIA Screenshots/<Game or Profile Name>/`.
