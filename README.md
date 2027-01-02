# Screenshot Uploader

A cross-platform desktop app that watches folders for new images and uploads them to Google Drive. Built with Tauri 2, Rust, and Svelte 5.

## Features

- Recursively watches configured folders, waits for files to settle, and reconciles every five minutes.
- Persistent SQLite upload queue with content fingerprints, restart recovery, and exponential-backoff retries.
- Per-file upload activity with progress bars, queue states, and errors.
- Gallery as the primary view with Timeline and Grid layouts organized by image creation time, a backup-status strip, and an inspector for capture details, Drive links, a full-size lightbox preview, and local file actions (reveal in the file manager or open in the default viewer).
- Upload activity rows include live thumbnails of the local screenshot files and a Show file action that reveals them in the file manager.
- Creates nested Drive folders, uploads with resumable sessions, and opens destinations in the browser.
- One-click **Steam Screenshots** and **NVIDIA Screenshots** integrations with per-game Drive folders.
- Multiple folder configurations, shared Google accounts with one credential per account, bundled OAuth client, per-user tokens in the OS keychain (with a protected local fallback when the keychain is unavailable), tray operation, launch at login, and single-instance handling.
- Optional automatic GitHub release checks (on by default) run shortly after startup and about once a day with jitter, then notify when a newer version is available. When you choose to update, the app can download the SHA-256-verified Windows installer directly to your Downloads folder or open its release page; installers are never run automatically.
- Uses Google's non-sensitive `drive.file` scope. Uploads go to an app-managed folder inside your Google Drive.
- No telemetry, analytics, ads, or crash uploads. See [PRIVACY.md](PRIVACY.md) for the full data-flow and local-storage disclosure.

## Requirements

- Rust 1.101+ (MSVC toolchain on Windows), Node.js 22, npm. The repository pins Rust `1.101.0` in `rust-toolchain.toml`; release binaries use Cargo `trim-paths` plus native compiler prefix maps.
- Windows: C++ Build Tools, WebView2, NSIS 3.13 (`winget install NSIS.NSIS`).
- macOS: Xcode Command Line Tools.
- Linux: WebKitGTK 4.1, GTK 3, appindicator, librsvg. On Debian/Ubuntu:

  ```bash
  sudo apt install build-essential curl wget file libssl-dev libwebkit2gtk-4.1-dev \
    libayatana-appindicator3-dev librsvg2-dev libxdo-dev
  ```

End users need a Google account. Distributors need one Google Cloud OAuth client.

## Build

### Google OAuth

1. In [Google Cloud Console](https://console.cloud.google.com/), enable **Google Drive API**.
2. Configure the OAuth consent screen (add test users while in testing mode).
3. Create an **OAuth client ID** of type **Desktop app**.
4. Provide the OAuth client credentials without putting secrets in shell history. Copy `.env.example` to a gitignored `.env` in the repository root and replace the placeholders:

   ```dotenv
   SU_GOOGLE_CLIENT_ID=your-client-id.apps.googleusercontent.com
   SU_GOOGLE_CLIENT_SECRET=your-client-secret
   ```

   Both build scripts load `.env` when the variables are not already set in the environment (environment variables take precedence). The scripts do not accept secrets as command-line arguments. Never commit `.env` or paste real credentials into commands; `.env` is gitignored.

Windows:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build.ps1
```

macOS/Linux:

```bash
bash scripts/build.sh
```

To use session-scoped environment variables instead of `.env`, enter the secret at a prompt so it is not echoed or saved in shell history:

Windows:

```powershell
$env:SU_GOOGLE_CLIENT_ID = "your-client-id.apps.googleusercontent.com"
$secure = Read-Host "Google OAuth client secret" -AsSecureString
$env:SU_GOOGLE_CLIENT_SECRET = ([System.Net.NetworkCredential]::new("", $secure)).Password
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build.ps1
```

macOS/Linux:

```bash
export SU_GOOGLE_CLIENT_ID="your-client-id.apps.googleusercontent.com"
read -rsp "Google OAuth client secret: " SU_GOOGLE_CLIENT_SECRET; echo
export SU_GOOGLE_CLIENT_SECRET
bash scripts/build.sh
```

`build.ps1` restores any environment variables it changes when it exits, so it does not leave credentials behind in the caller's session.

The default Windows build produces `build/Screenshot-Uploader-Setup.exe` (per-user NSIS installer) and `build/screenshot-uploader.exe` (portable). For portable only, add `-PortableOnly` to `build.ps1`. Installers are unsigned, so SmartScreen may warn. Silent install: `Screenshot-Uploader-Setup.exe /S`.

Embedded desktop OAuth credentials are extractable and must not be treated as server secrets. Before publishing a release, publish the OAuth consent screen to **Production** (basic verification is sufficient for the non-sensitive `drive.file` scope); testing-mode refresh tokens expire after 7 days and are capped at 100 test users.

## Usage

1. Click **Add folder**, choose a local folder, and enter a Drive destination such as `Screenshot Uploader/Work`.
2. Click **Connect Google Drive** and finish sign-in in the browser.
3. New images in enabled folders upload automatically. Supported image formats are PNG, JPEG, GIF, WebP, BMP, and TIFF (HEIC/HEIF are not supported). **Open in Google Drive** opens or creates the destination folder. Deletions are reconciled locally and non-destructively: removed files are hidden from the Gallery and pending jobs are canceled, but the app never deletes local files or files already in Google Drive. If a removed file returns at the same path with identical content it keeps its uploaded state and Drive link; if its content changed, it is queued as a new upload instead of overwriting the previous Drive file.
4. Closing the window keeps the app in the tray; use **Quit** to stop it. **Launch at login** and **Check for updates** are in the footer.
5. Automatic update checks are on by default and run in the background shortly after startup and about once every 24 hours with up to 2 hours of jitter. You can turn them off in **Settings → Updates**; **Check for updates** always works manually. When a newer GitHub release exists, a banner and **Settings → Updates** let you click **Download update** to fetch the installer and `SHA256SUMS.txt` from GitHub, verify the installer's SHA-256 checksum, and save it to your Downloads folder, or **View release on GitHub** to open the release page. Installers are never downloaded or run automatically, and an update notification is shown at most once per day. Update checks use a generic User-Agent and conditional ETag requests that do not include your app version or Google account.

**Steam Screenshots:** enable the card to auto-detect the Steam account and screenshots, then upload to `Steam Screenshots/<Game Name> [AppID]/<file>`. Game names come from local Steam manifests and the local `steam_games.json` cache. Online Store name lookup is an opt-in toggle in **Settings → Diagnostics & privacy** (off by default): when enabled, AppIDs are sent to `store.steampowered.com` only if no local manifest or cached name exists; when off, missing names fall back to `Steam App <AppID>`.

**NVIDIA Screenshots:** enable the card to auto-detect the NVIDIA gallery on Windows (or choose the gallery folder manually on any platform), then upload `.png`/`.jpg`/`.jpeg` captures to `NVIDIA Screenshots/<Game or Profile>/<path>`. Both integrations reuse an existing Drive token when possible.

## Development

```bash
npm ci
npm run check           # svelte-check / TypeScript
npm run build           # build frontend into dist/
cargo test --manifest-path src-tauri/Cargo.toml
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
```

On Windows PowerShell, the `npm` command resolves to `npm.ps1`, which the default execution policy blocks. Use `npm.cmd` instead of `npm` for the frontend commands:

```powershell
npm.cmd ci
npm.cmd run check       # svelte-check / TypeScript
npm.cmd run build       # build frontend into dist/
```

The `cargo` commands are the same on all platforms.

For local development, debug builds honor `SU_GOOGLE_CLIENT_ID` and `SU_GOOGLE_CLIENT_SECRET` as runtime overrides for compiled credentials. Release builds ignore runtime environment overrides and only use credentials compiled in at build time:

```powershell
npm.cmd run build
cargo run --manifest-path src-tauri/Cargo.toml --features custom-protocol
```

Without credentials, folders and watching still work but **Connect** is disabled. Optional isolated data directories:

```powershell
$env:SU_CONFIG_DIR = "$env:TEMP\su-test\config"
$env:SU_DATA_DIR = "$env:TEMP\su-test\data"
```

Start hidden in the tray with `--background`.

### Commit privacy

Contributors should keep personal email addresses out of commits: enable **Keep my email addresses private** (and optionally **Block command line pushes that expose my email**) in GitHub email settings, and commit with a GitHub noreply address. For a clone of this repository, configure a repository-local identity (this changes only `.git/config`, not global Git settings):

```powershell
git config --local user.name "dragneelfps"
git config --local user.email "23515791+dragneelfps@users.noreply.github.com"
```

`.mailmap` maps legacy author name/email variants to the maintainer's GitHub handle and noreply address so tools such as `git log` and `git shortlog` display the public identity. It only affects display: it does not erase raw author names or emails already recorded in Git history. Removing those from history would require rewriting history, force-pushing, and rewriting published tags, so it is intentionally not done. Release notes list contributors only by GitHub handles resolved through the GitHub API and never print raw git author names or emails.

## Privacy

Screenshot Uploader has no telemetry, analytics, ads, or crash uploads. Privacy-relevant controls live in **Settings**: automatic GitHub update checks (on by default), opt-in online Steam Store name lookup (off by default), clear cached thumbnails, clear upload history, and account revocation.

See [PRIVACY.md](PRIVACY.md) for what is uploaded to Google Drive, which external endpoints are contacted, what is stored locally, and how to delete it.

## Security

Report vulnerabilities privately through GitHub's private vulnerability reporting as described in [SECURITY.md](SECURITY.md). Do not include exploit details, tokens, or private data in public issues.

## Data locations

| Platform | Configuration | Database, logs, tokens, and caches | WebView profile |
|---|---|---|---|
| Windows | `%APPDATA%\screenshot-uploader\config.json` | `%LOCALAPPDATA%\screenshot-uploader\` (`uploads.db`, `logs\`, `tokens\`, `steam_games.json`, `gallery_thumbs\`) | `%LOCALAPPDATA%\io.github.screenshot-uploader\` |
| macOS | `~/Library/Application Support/screenshot-uploader/config.json` | `~/Library/Application Support/screenshot-uploader/` (same files) | Managed by the system WebKit view |
| Linux | `${XDG_CONFIG_HOME:-~/.config}/screenshot-uploader/config.json` | `${XDG_DATA_HOME:-~/.local/share}/screenshot-uploader/` (same files) | Managed by the system WebKit view |

Tokens are stored under the service name `screenshot-uploader` in the OS keychain. If the keychain is unavailable, they fall back to `tokens/` in the local data directory (shown above): encrypted with current-user DPAPI on Windows, or owner-only file permissions on macOS and Linux. Legacy fallback files are migrated from the configuration directory at startup. On macOS and Linux, older builds stored the database, logs, tokens, and Steam cache under `~/Library/Caches/screenshot-uploader` or `${XDG_CACHE_HOME:-~/.cache}/screenshot-uploader`; startup migrates `uploads.db` together with its `-wal`/`-shm` files, `steam_games.json`, and fallback token files to the persistent data directory when the new database does not exist yet.

Logs rotate daily, keeping the newest 7 daily files in `logs\app.<YYYY-MM-DD>.log` (older builds wrote `logs\app.log`). Default INFO logs avoid account identity (display name, email, account IDs) and absolute file paths; `RUST_LOG` can be set to adjust verbosity for diagnostics. Gallery thumbnails are cached in `gallery_thumbs\`, pruned at startup (up to 30 days old and capped at 256 MB), and cleaned when their folder or upload history is removed. The Settings page also provides **Clear cached thumbnails** and **Clear upload history** actions (history clearing keeps queued, uploading, and retrying jobs).

On Windows, uninstalling removes the launch-at-login registry entry. In interactive uninstall the uninstaller offers to also delete local app data (`%APPDATA%\screenshot-uploader` and `%LOCALAPPDATA%\screenshot-uploader`), the WebView2 profile (`%LOCALAPPDATA%\io.github.screenshot-uploader`), and stored Windows Credential Manager tokens for `screenshot-uploader` (best-effort cleanup via a PowerShell Credential Manager helper). Silent uninstalls default to preserving user data unless `/DELETEAPPDATA` is passed. Uninstall never deletes your original screenshots or files already uploaded to Google Drive.

## Releases

CI runs frontend checks/build, Rust formatting, tests, Clippy, and `cargo audit` on every push to `main`, pull request, and manual dispatch. On Windows it also builds the installer to verify bundling and scans the built executable for embedded build paths.

PR and manual-dispatch CI artifacts are short-lived test builds. They bundle the Google OAuth client only when repository-level `SU_GOOGLE_CLIENT_ID` and `SU_GOOGLE_CLIENT_SECRET` secrets are available to the build. Fork pull requests never receive repository secrets, so their installer is built without OAuth credentials and has Google Drive sign-in disabled; the artifact's `BUILD-INFO.txt` records whether OAuth was bundled. Never commit credentials to the repository.

Pushing a version tag such as `v0.5.0` (matching `package.json`, `Cargo.toml`, and `tauri.conf.json`) runs the release workflow, which requires a successful CI run for the tagged commit, runs frontend checks/build plus Rust formatting, tests, and Clippy before bundling, requires OAuth secrets `SU_GOOGLE_CLIENT_ID` and `SU_GOOGLE_CLIENT_SECRET` configured as repository or `production` environment secrets, and publishes the installer, portable executable, and `SHA256SUMS.txt`.

To validate and publish a release, use the `publish-release` skill (see [SKILL.md](.opencode/skills/publish-release/SKILL.md)):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\.opencode\skills\publish-release\scripts\validate-release.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\.opencode\skills\publish-release\scripts\publish-release.ps1 -Execute
```

Current limitations: only Windows has been exercised; in-app automatic installation, code signing, macOS/Linux installers, remote deletion/rename sync, and live Drive verification with real credentials remain outstanding.
