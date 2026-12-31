# Screenshot Uploader

A cross-platform desktop app that watches folders for new images and uploads them to Google Drive. It is implemented in Go with a Fyne GUI and is intended to run in the system tray while it keeps watching in the background.

The repository currently contains a functional MVP, not a signed installer release. See [Current scope](#current-scope) for what is and is not implemented.

## Features

- Recursively watches one or more configured folders, including folders created while the app is running.
- Applies image-extension and glob exclusion filters.
- Waits for files to stop changing before uploading, so partially written screenshots are not sent.
- Reconciles the filesystem every five minutes to recover from dropped filesystem events or network-drive reconnects.
- Uses a persistent SQLite queue with restart recovery, content fingerprints, and duplicate suppression.
- Creates nested Google Drive folders and uploads using resumable requests.
- Retries network errors, rate limits, and server failures with exponential backoff.
- Supports multiple folder configurations, each connected to its own Google account/token.
- Keeps running when the window is closed; use the tray menu or the **Quit** button to exit.
- Uses one application-owned Google OAuth client, so end users only sign in and never enter API keys or OAuth credentials.
- Stores per-user OAuth tokens in the OS keychain, with an owner-protected file fallback when no keychain service is available.
- Requests only Google's restricted `drive.file` scope.

## Requirements

- **Go 1.26 or newer**
- A C compiler/toolchain for the Fyne desktop backend:
  - **Windows:** MinGW-w64 GCC. For example: `winget install BrechtSanders.WinLibs.POSIX.UCRT`
  - **macOS:** Xcode Command Line Tools: `xcode-select --install`
  - **Linux:** GCC, pkg-config, OpenGL, and X11 development headers. On Debian/Ubuntu:

    ```bash
    sudo apt install build-essential pkg-config libgl1-mesa-dev xorg-dev
    ```

End users need a Google account. The application distributor needs a Google Cloud project and one OAuth client.

## Google OAuth for distributors

End users should never enter an API key, client ID, or client secret. The distributor configures one OAuth application and embeds it in release builds.

1. Open the [Google Cloud Console](https://console.cloud.google.com/).
2. Create or select a project for Screenshot Uploader.
3. Enable **Google Drive API** under **APIs & Services → Library**.
4. Configure the OAuth consent screen. While the application is in testing mode, add test users; publish and verify it before public distribution.
5. Open **APIs & Services → Credentials** and create an **OAuth client ID** of type **Desktop app**.
6. Build with the generated client ID and secret:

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

The script injects the credentials into the binary using Go linker flags. They are not read from the user's configuration or requested by the GUI.

For local development without the build script, use the same variables as runtime overrides:

```powershell
$env:SU_GOOGLE_CLIENT_ID = "your-client-id.apps.googleusercontent.com"
$env:SU_GOOGLE_CLIENT_SECRET = "your-client-secret"
go run ./cmd/screenshot-uploader
```

The app only asks Google for:

```text
https://www.googleapis.com/auth/drive.file
```

That scope lets the app access files and folders it creates, not the rest of the user's Drive. The destination folder path is created as an app-owned hierarchy. To upload into arbitrary pre-existing Drive folders, a Google Picker flow or broader scope would be needed in a future version.

Google OAuth applications in testing mode are limited to configured test users, and Google may expire refresh tokens after a short period. Publish/verify the OAuth app for longer-term use.

Desktop OAuth client credentials embedded in an executable are necessarily extractable and are not confidential server secrets. The client ID identifies the application; each user still grants access to their own Google account.

## Build and run

```bash
go mod download
```

A plain `go build` or `go run` creates a development build with no bundled OAuth client. It can manage configurations, but **Connect** will report that sign-in is unavailable. Use the build script above for a usable build.

Start hidden in the system tray:

```bash
screenshot-uploader --background
```

The executable uses console output on Windows. A later packaging step should use a GUI subsystem executable, assign the executable icon, and produce signed installers.

## Using the app

1. Click **Add folder**.
2. Choose a local folder and enter a destination such as `Screenshot Uploader/Work`.
3. Click **Connect** and finish authorization in the browser. No API key or OAuth client details are requested.
4. Leave **Enabled** checked. New images in the folder and all nested folders are uploaded automatically.
5. Close the window to keep running in the tray. Use **Quit** to stop the watcher and upload workers.

The configuration card shows queued, uploading, retrying, failed, and uploaded counts, as well as the most recent error. **Retry** requeues failed and waiting jobs.

## Configuration and data locations

The app follows platform conventions:

| Platform | Configuration | Database and logs |
|---|---|---|
| Windows | `%APPDATA%\screenshot-uploader\config.json` | `%LOCALAPPDATA%\screenshot-uploader\` |
| macOS | `~/Library/Application Support/screenshot-uploader/config.json` | `~/Library/Caches/screenshot-uploader/` |
| Linux | `${XDG_CONFIG_HOME:-~/.config}/screenshot-uploader/config.json` | `${XDG_CACHE_HOME:-~/.cache}/screenshot-uploader/` |

Normal releases do not store OAuth application credentials in the user configuration. The fields remain in the schema as a legacy fallback for installations that entered credentials in an earlier version; build-time credentials take precedence.

Per-user OAuth tokens are stored under the service name `screenshot-uploader` in Windows Credential Manager, macOS Keychain, or Linux Secret Service. If none is available, the token is written to `tokens/` in the configuration directory and the app shows a warning.

Rotating logs are written to `logs/app.log` in the data directory. Use **Open log** in the app footer to open the current log file.

## Architecture

```text
Fyne GUI + system tray
        |
        v
Engine coordinator ─────── configuration JSON + OS keychain
   |        |        |
   |        |        +── Google Drive provider
   |        +────────── SQLite upload queue + worker pool
   +─────────────────── recursive watcher + recurring scanner
```

Key packages:

| Path | Responsibility |
|---|---|
| `cmd/screenshot-uploader` | Startup and dependency wiring |
| `internal/ui` | Fyne configuration UI, OAuth dialogs, tray |
| `internal/engine` | Watcher/worker lifecycle, reconciliation, retries |
| `internal/watch` | Recursive `fsnotify` watches and file stability checks |
| `internal/files` | Filters, recursive walking, SHA-256 fingerprints |
| `internal/store` | SQLite queue state machine and recovery |
| `internal/config` | Versioned JSON configuration, validation, atomic writes |
| `internal/credentials` | Keychain storage with protected-file fallback |
| `internal/oauthconfig` | Build-time/runtime OAuth client resolution |
| `internal/provider/drive` | OAuth flow, folder creation, resumable uploads |
| `internal/logging` | Rotating file logging |

Upload state transitions:

```text
queued -> uploading -> uploaded
   ^          |
   |          +-> retry_wait -> queued
   |          +-> failed
   |          +-> canceled
   +-- content changed during upload
```

Local deletions and renames are not propagated to Drive. Renaming a file currently causes it to be treated as a new remote file. Existing files with changed content update the previously recorded Drive file as a new revision.

## Tests

With the Fyne build prerequisites installed:

```bash
go test ./...
go vet ./...
```

The current tests cover:

- Configuration normalization, persistence, and validation.
- OAuth client resolution and precedence.
- Recursive discovery and image/exclusion filters.
- Nested-directory watching and unsupported-extension suppression.
- Queue idempotency, claim behavior, retry recovery, and changed-during-upload handling.

Google Drive uploads require manual integration testing with a test account; no live credentials are included in automated tests.

## Current scope

Implemented:

- Multiple configurations.
- Google Drive OAuth with loopback callback and PKCE.
- One build-time OAuth client, so end users only complete browser sign-in.
- Recursive watching, startup scanning, and periodic reconciliation.
- Persistent SQLite queue, retries, and duplicate suppression.
- Fyne UI, system tray, and background operation after closing the window.
- OS keychain token storage with fallback.

Not yet implemented:

- Launch at login.
- Single-instance handoff/focusing an already running app.
- Google Drive folder picker for arbitrary existing folders.
- Deletion, rename, or bidirectional synchronization.
- Additional providers such as Dropbox, OneDrive, or S3.
- Windows/macOS signing and notarization.
- Native installers and automatic updates.
- Per-file progress and a detailed activity history screen.

The implementation roadmap and acceptance criteria are in [PLAN.md](PLAN.md).
