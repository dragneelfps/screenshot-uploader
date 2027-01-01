# Screenshot Uploader

A cross-platform desktop app that watches folders for new images and uploads them to Google Drive. The desktop backend is written in Rust with Tauri 2, and the interface is built with Svelte 5 and TypeScript.

The previous Go/Fyne implementation is preserved in Git history (commit `820d84b`). The Steam integration is developed on `feature/steam-screenshots`.

## Features

- Recursively watches configured folders, including newly created nested folders.
- Waits for files to settle before upload, avoiding partially written screenshots.
- Runs a reconciliation scan every five minutes for missed events and reconnects.
- Uses a persistent SQLite upload queue with content fingerprints and restart recovery.
- Shows per-file upload activity with live progress bars, queued/uploading/retrying/uploaded/failed states, and per-file errors.
- Creates nested Google Drive folders and uploads with Drive resumable sessions.
- Opens any connected folder's Google Drive destination in the default web browser, creating the remote folder when needed.
- Retries network failures, rate limits, and server errors with exponential backoff.
- Supports multiple folder configurations, each with its own Google account token.
- One-click **Enable Upload for Steam Screenshots** integration that finds the Steam installation, account, and game names automatically.
- One-click **Enable Upload for NVIDIA Screenshots** integration that discovers the NVIDIA gallery, including custom gallery locations, and uploads images by game or capture profile.
- Ships one application-owned OAuth client, so users only sign in and never enter credentials.
- Stores per-user OAuth tokens in the OS keychain, with an owner-protected file fallback.
- Runs in the system tray; closing the window keeps uploads running.
- Launch at login and single-instance handling.
- Uses Google's restricted `drive.file` scope.

## Technology

| Area | Choice |
|---|---|
| Desktop shell | Tauri 2 |
| Backend | Rust 1.92+ |
| UI | Svelte 5, TypeScript, Vite |
| Async runtime / HTTP | Tokio, reqwest with rustls |
| Filesystem events | notify 9 with recursive watches |
| Queue | SQLite through rusqlite (`bundled`) |
| Credentials | keyring, with protected-file fallback |
| Single instance / autostart | Tauri plugins |
| Folder picker | rfd |

## Requirements

- Rust 1.92 or newer with the MSVC toolchain on Windows.
- Node.js 22 and npm.
- Windows: Microsoft C++ Build Tools, WebView2 (included with current Windows releases), and NSIS 3.13 for the installer (`winget install NSIS.NSIS`). The build script finds NSIS in its standard install locations and Tauri can also download its tools on first use.
- macOS: Xcode Command Line Tools.
- Linux: WebKitGTK 4.1, GTK 3, appindicator, librsvg, and related Tauri development packages. On Debian/Ubuntu:

  ```bash
  sudo apt install build-essential curl wget file libssl-dev libwebkit2gtk-4.1-dev \
    libayatana-appindicator3-dev librsvg2-dev libxdo-dev
  ```

End users need a Google account. The distributor needs one Google Cloud OAuth client.

## Google OAuth for distributors

Users never enter an API key, client ID, or client secret. The distributor configures one OAuth application and embeds it in release builds.

1. Open the [Google Cloud Console](https://console.cloud.google.com/).
2. Create or select a project for Screenshot Uploader.
3. Enable **Google Drive API**.
4. Configure the OAuth consent screen. While in testing mode, add test users; publish and verify it before public distribution.
5. Create an **OAuth client ID** of type **Desktop app**.
6. Build with `SU_GOOGLE_CLIENT_ID` and `SU_GOOGLE_CLIENT_SECRET` set in the environment.

Windows:

```powershell
$env:SU_GOOGLE_CLIENT_ID = "your-client-id.apps.googleusercontent.com"
$env:SU_GOOGLE_CLIENT_SECRET = "your-client-secret"
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build.ps1
```

macOS/Linux:

```bash
export SU_GOOGLE_CLIENT_ID="your-client-id.apps.googleusercontent.com"
export SU_GOOGLE_CLIENT_SECRET="your-client-secret"
bash scripts/build.sh
```

The build script compiles the Svelte frontend, embeds it into the Tauri binary, and compiles Rust with the OAuth values captured by `option_env!`.

### Windows installer

On Windows the default build produces both:

- `build/Screenshot-Uploader-Setup.exe` — NSIS installer
- `build/screenshot-uploader.exe` — portable executable

The installer is per-user and does not require administrator access. It installs the GUI-subsystem application, adds a Start Menu shortcut, registers an uninstaller in **Apps & features**, and installs the WebView2 bootstrapper only if the runtime is missing. `allowDowngrades` is disabled.

For a portable-only build:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build.ps1 -PortableOnly
```

To build the bundle directly:

```powershell
npm run bundle:windows
```

Custom output paths:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build.ps1 `
  -Output "build\screenshot-uploader.exe" `
  -InstallerOutput "build\Screenshot-Uploader-Setup.exe"
```

The first installer build may download NSIS tools/plugins into Tauri's cache. Installers are currently **unsigned**, so Windows SmartScreen may warn until code signing is configured. Silent install is supported with `Screenshot-Uploader-Setup.exe /S`.

The app requests only:

```text
https://www.googleapis.com/auth/drive.file
```

This permits access to files and folders created by the app, not the rest of the user's Drive. Desktop OAuth credentials embedded in a binary are extractable and must not be treated as confidential server secrets. Each user still grants access to their own Google account.

Google OAuth apps in testing mode are limited to configured test users and may have short-lived refresh tokens. Publish and verify the OAuth app for long-term public use.

## Development

```bash
npm ci
npm run check           # svelte-check / TypeScript
npm run build           # build frontend into dist/
cargo test --manifest-path src-tauri/Cargo.toml
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
```

For local development, the same `SU_GOOGLE_CLIENT_ID` and `SU_GOOGLE_CLIENT_SECRET` variables override compiled credentials at runtime:

```powershell
$env:SU_GOOGLE_CLIENT_ID = "your-client-id.apps.googleusercontent.com"
$env:SU_GOOGLE_CLIENT_SECRET = "your-client-secret"
npm run build
cargo run --manifest-path src-tauri/Cargo.toml --features custom-protocol
```

A build without these values still manages folders and watches files, but **Connect** is disabled and the UI reports that Google sign-in is not configured.

Optional isolated data directories for testing:

```powershell
$env:SU_CONFIG_DIR = "$env:TEMP\su-test\config"
$env:SU_DATA_DIR = "$env:TEMP\su-test\data"
```

Start hidden in the tray with `--background`. Release builds use the Windows GUI subsystem and do not open a console window.

## Using the app

1. Click **Add folder**.
2. Choose a local folder and enter a Drive destination such as `Screenshot Uploader/Work`.
3. Click **Connect Google Drive** and finish sign-in in the browser.
4. Leave the folder enabled. New images, including images in nested folders, upload automatically.
5. Close the window to keep the app in the tray. Use **Quit** to stop it, or enable **Launch at login** in the footer.

The status card shows queued, uploading, waiting-to-retry, failed, and uploaded counts plus the latest error. **Retry queue** requeues failed or waiting jobs. Connected folders, Steam, and NVIDIA cards also provide **Open in Google Drive**, which opens the remote destination folder in the default browser; if the folder hierarchy does not exist yet, it is created first.

The **Upload activity** panel lists up to 100 recent files, with active work first. Each row shows the file name, folder/configuration, state badge, a progress bar with uploaded/total bytes and percentage while uploading, completed progress, partial progress for interrupted/failed transfers, and any error. Progress is measured as the request body streams to Google Drive and updates through the status poll.

## Steam Screenshots

The Steam card is a one-click integration separate from ordinary folders. Turn on **Enable Upload for Steam Screenshots** and the Rust backend:

1. Finds Steam automatically from the Windows registry (`HKCU\Software\Valve\Steam\SteamPath`, `HKLM\...\Valve\Steam\InstallPath`), `Program Files` locations, or standard macOS/Linux Steam directories.
2. Finds the user's screenshot folder at `Steam/userdata/<AccountID>/760/remote` and maps SteamID64 entries in `config/loginusers.vdf` to the correct account ID.
3. Selects the only account automatically, or the most recently used account (`MostRecent` / `AutoLogin` / latest login timestamp). If multiple accounts remain ambiguous, the card shows an account chooser.
4. Watches only paths shaped like `<AppID>/screenshots/<image>` and ignores other Steam files.
5. Resolves game names from installed `appmanifest_<AppID>.acf` files across Steam libraries, then from the public Steam Store appdetails endpoint (no API key), with `Steam App <AppID>` as the offline fallback. Successful lookups are cached in `steam_games.json`.
6. Uploads to:

   ```text
   Steam Screenshots/<Game Name> [AppID]/<screenshot file>
   ```

   For example: `Steam Screenshots/Stardew Valley [413150]/20260101120000_1.jpg`.

The integration reuses a working Google Drive token from an existing folder configuration when possible, so enabling Steam normally does not require another sign-in. Otherwise the Steam card offers **Connect Google Drive**. Disabling Steam pauses its watcher and keeps queued jobs and existing Drive files.

The repository includes `C:\Program Files (x86)\Steam\userdata\181608701\760`-style layouts in its unit tests and defaults the integration parent to `Steam Screenshots`.

## NVIDIA Screenshots

NVIDIA App and GeForce Experience store their gallery in a user-configurable folder. Turn on **Enable Upload for NVIDIA Screenshots** and the backend:

1. Reads `%LOCALAPPDATA%\NVIDIA Corporation\NVIDIA Overlay\UGCTracker.json` and infers the active gallery root from its image entries. Custom locations such as `D:\Nvidia Recordings` are supported, and the newest image entry determines the active root when old and new locations both appear in the tracker.
2. Ignores videos (`.mp4`) and all non-image files. Only `.png`, `.jpg`, and `.jpeg` captures inside a profile folder are uploaded; images directly in the gallery root are ignored.
3. Uses the top-level gallery folder as the game or profile name and preserves any nested folders underneath it. The profile name is sanitized for Google Drive.
4. Uploads to:

   ```text
   NVIDIA Screenshots/<Game or Profile Name>/<remaining path>
   ```

   For example: `NVIDIA Screenshots/The Witcher 3/The Witcher 3 Screenshot 2026.07.25 - 01.28.52.07.png`.

5. Watches the gallery for new captures and scans existing images when enabled. If NVIDIA's tracker is unavailable or the folder moved, the card shows the error and offers **Choose NVIDIA folder** plus **Re-detect** once a manual folder is selected.

Like Steam, NVIDIA reuses a working Google Drive token from another configuration or integration when possible. Connecting and disconnecting NVIDIA independently remains supported, and disabling it pauses its watcher while keeping queued jobs and Drive files. Changing the gallery folder refreshes the synthetic configuration without requiring another sign-in.

## Data locations

| Platform | Configuration | Database and logs |
|---|---|---|
| Windows | `%APPDATA%\screenshot-uploader\config.json` | `%LOCALAPPDATA%\screenshot-uploader\` |
| macOS | `~/Library/Application Support/screenshot-uploader/config.json` | `~/Library/Caches/screenshot-uploader/` |
| Linux | `${XDG_CONFIG_HOME:-~/.config}/screenshot-uploader/config.json` | `${XDG_CACHE_HOME:-~/.cache}/screenshot-uploader/` |

The Rust version reads the same queue schema as the Go baseline. Configuration schema version 3 adds `steam` and `nvidia` sections; older files migrate without losing existing folders. Existing OAuth tokens using the Go `expiry` field are also accepted; the legacy `google` configuration fields are used only when no environment or build-time credentials exist.

Per-user tokens are stored under the service name `screenshot-uploader` in Windows Credential Manager, macOS Keychain, or Linux Secret Service. If unavailable, they fall back to `tokens/` in the config directory and the UI shows a warning. Logs rotate in `logs/app.log`.

## Architecture

```text
Svelte UI (src/)
      │ Tauri commands / polling
      ▼
Service + Engine (src-tauri/src/)
  ├── notify recursive watcher + 5-minute reconciliation
  ├── SQLite upload queue + three async workers
  ├── Google Drive client (OAuth refresh, folders, resumable upload)
  ├── config store (atomic JSON, Go-compatible schema)
  └── OS keychain credentials
```

Key modules in `src-tauri/src`:

| Module | Responsibility |
|---|---|
| `lib.rs` | Tauri setup, tray, single instance, autostart, window lifecycle |
| `commands.rs` | Frontend command boundary |
| `service.rs` | Configuration operations, reload orchestration, status views |
| `engine.rs` | Watchers, reconciliation, workers, retries |
| `drive.rs` | Google Drive REST calls and folder/upload handling |
| `steam.rs` | Steam discovery, VDF parsing, account selection, game-name resolution and Steam path mapping |
| `nvidia.rs` | NVIDIA gallery discovery from `UGCTracker.json`, image filtering and NVIDIA path mapping |
| `oauth.rs` | Loopback + PKCE OAuth flow and token refresh |
| `oauth_config.rs` | Environment / build-time / legacy credential resolution |
| `credentials.rs` | Keychain storage and file fallback |
| `store.rs` | SQLite queue state machine |
| `files.rs` | Filters, recursive walking, stable SHA-256 fingerprints |
| `config.rs` | Versioned JSON settings and validation |

Upload state transitions:

```text
queued -> uploading -> uploaded
   ^          |
   |          +-> retry_wait -> queued
   |          +-> failed
   |          +-> canceled
   +-- content changed during upload
```

Local deletions and renames are not propagated to Drive. Changed content updates the recorded Drive file; a renamed local file is treated as a new remote file.

## Tests

- Svelte/TypeScript: `npm run check`.
- Rust: 43 unit/integration tests covering configuration migration and validation, credential fallback/reuse/independent disconnect, OAuth credential precedence, token format compatibility, Drive error classification, Drive folder browser links, streaming upload progress accounting, file filters and hashing, queue lifecycle/recovery/activity ordering, recursive runtime watching of a new nested image, Steam account/VDF/library/game-name/path handling, and NVIDIA tracker discovery, custom gallery roots, image filtering, path mapping, synthetic configuration, and watcher/scanner queueing.
- Clippy is clean with warnings denied.
- Release build script and Windows NSIS installer verified with test OAuth credentials embedded in the binary. The test installer was removed afterward.

Live Google Drive authorization and uploads still require manual verification with a real OAuth client and test account.

## GitHub Actions

Both workflows are Windows-only for now and live in `.github/workflows/`.

### CI (`ci.yml`)

Runs on pushes to `main`, pull requests targeting `main`, and manual dispatch:

- Installs the Svelte frontend and runs `npm run check` and `npm run build`.
- Runs `cargo fmt --check`, Rust tests, and Clippy with warnings denied.
- On pull requests and manual runs, builds the NSIS installer with `npm run bundle:windows` using no Google OAuth secrets and uploads the test installer, portable executable, and SHA-256 checksum as a workflow artifact for 7 days. Routine `main` pushes are validation-only; release tags build the distributable installer.

Only `contents: read` permission is used. Forked pull requests never receive Google credentials.

### Release (`release.yml`)

Triggered by pushing a version tag such as `v0.4.1`:

1. Checks out full history and tags (`fetch-depth: 0`) so the previous release can be found.
2. Verifies the tag matches the version in `package.json`, `src-tauri/Cargo.toml`, and `src-tauri/tauri.conf.json`.
3. Reads repository secrets `SU_GOOGLE_CLIENT_ID` and `SU_GOOGLE_CLIENT_SECRET`. The job runs in the `production` environment; optional environment secrets with the same names override repository secrets.
4. Restores the Rust cache warmed by CI for the tagged commit and builds the NSIS installer with the bundled OAuth client. Frontend checks and Rust formatting/tests/Clippy already ran in CI for that commit.
5. Generates a Markdown release summary from the commits between the previous published GitHub Release tag and the new tag, grouped by Conventional Commit type, with commit links, contributors, and a compare link. A tag left by a failed workflow is ignored as a comparison base.
6. Creates the GitHub Release with the preinstalled GitHub CLI (`gh release create --notes-file release-notes.md --verify-tag`), replacing GitHub's automatic commit-list notes with the generated summary, and publishes:
   - `Screenshot-Uploader-Setup-<version>.exe`
   - `screenshot-uploader-<version>.exe`
   - `SHA256SUMS.txt`

Configure repository secrets once under **Settings → Secrets and variables → Actions**, or with GitHub CLI (values are read without being printed):

```powershell
gh secret set SU_GOOGLE_CLIENT_ID --repo dragneelfps/screenshot-uploader
gh secret set SU_GOOGLE_CLIENT_SECRET --repo dragneelfps/screenshot-uploader
```

The `production` GitHub environment exists for optional protection rules such as manual approval before the release job runs. CI never references the OAuth secrets, so pull-request builds cannot read them. The release workflow requires `contents: write`; credentials are never printed.

### Release skill and preflight scripts

A project-level OpenCode skill lives at `.opencode/skills/publish-release/SKILL.md` and is available by invoking `publish-release`. It validates the repository, prints the generated release summary, and publishes only after every check passes.

Scripts under `.opencode/skills/publish-release/scripts/`:

- `validate-release.ps1` — read-only preflight. Checks branch/cleanliness/sync with `origin/main`, all six version fields, required files, secret references and secret names, the `production` environment, absence of existing local/remote tags and GitHub Releases, at least one commit since the previous merged release tag, successful CI for the exact `HEAD`, and the generated release summary.
- `generate-release-notes.ps1` — shared by the skill and release workflow to build the release summary from commits since the previous merged `v*` tag that has a published GitHub Release (or all commits for the initial release). Failed-release tags are ignored when published releases can be queried.
- `publish-release.ps1` — runs full preflight, previews the generated summary, and is dry-run by default. With `-Execute`, it creates an annotated tag and pushes only that tag without force.

Typical flow:

1. Bump the version consistently:
   - `npm version <version> --no-git-tag-version`
   - Update `src-tauri/Cargo.toml` and `src-tauri/tauri.conf.json`.
   - Run `cargo check --manifest-path src-tauri/Cargo.toml` to update `src-tauri/Cargo.lock`.
   - Commit and push the version bump to `main`; wait for CI to pass.
2. Run the preflight and show the generated summary:

   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File .\.opencode\skills\publish-release\scripts\validate-release.ps1
   powershell -NoProfile -ExecutionPolicy Bypass -File .\.opencode\skills\publish-release\scripts\publish-release.ps1
   ```

3. Publish:

   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File .\.opencode\skills\publish-release\scripts\publish-release.ps1 -Execute
   ```

4. Watch the printed workflow run:

   ```powershell
   gh run watch <run-id> --repo dragneelfps/screenshot-uploader --exit-status
   ```

5. Verify the release, its assets, and that the body starts with `## Release Summary`:

   ```powershell
   gh release view v0.4.1 --repo dragneelfps/screenshot-uploader --json url,isDraft,isPrerelease,assets,body
   ```

## Current scope

Implemented in this migration:

- Rust/Tauri backend, Svelte UI, tray, background operation.
- Bundled OAuth client, per-user keychain tokens, Drive upload and retries.
- Recursive watching, reconciliation, persistent queue, launch at login, single instance.
- One-click Steam Screenshots integration with account/auto-discovery and per-game Drive folders.
- One-click NVIDIA Screenshots integration with tracker-based gallery discovery, manual folder fallback, image-only filtering, and per-game/profile Drive folders.
- Live per-file upload activity with progress bars, state badges, partial-progress reporting, and errors.
- Windows NSIS installer with per-user installation, Start Menu shortcut, uninstall entry, and WebView2 bootstrap.
- Compatibility with the existing config and queue formats; schema v3 adds Steam and NVIDIA settings.

Not yet implemented:

- Live Google Drive end-to-end verification with real credentials.
- Auto-updates, Windows code signing, and macOS/Linux installers plus notarization/universal binaries.
- Linux and macOS build/runtime validation (only Windows has been exercised).
- Google Drive folder picker for arbitrary existing folders.
- Remote deletion/rename synchronization or bidirectional sync.
- Additional providers such as Dropbox, OneDrive, or S3.
- Request cancellation/pause controls per file and a searchable multi-day upload history.

See [PLAN.md](PLAN.md) for the migration plan and acceptance criteria.
