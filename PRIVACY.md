# Screenshot Uploader Privacy Policy

Screenshot Uploader is a local desktop app that backs up screenshots from folders you choose to your own Google Drive. It has no developer-operated server, account system, telemetry, analytics, advertising, or crash-reporting upload. This document describes every external network contact and every local data store the app uses.

Questions or corrections: open an issue at <https://github.com/dragneelfps/screenshot-uploader/issues>.

## What is sent to Google Drive

When a folder configuration, Steam Screenshots integration, or NVIDIA Screenshots integration is enabled and connected, the app uploads matching image files to the Google account you signed in with, using the `https://www.googleapis.com/auth/drive.file` scope:

- **Image bytes** of each screenshot or supported image file.
- **File names** and relative paths, which become Drive file and folder names. This includes the configured Drive destination folder (`remoteRoot`), nested relative folders, and for integrations the game/profile folder names (for example `<Game Name> [<Steam AppID>]/<file>` or `<NVIDIA profile>/<file>`).
- **File metadata** needed for upload and integrity checks, such as MIME type, size, and MD5 checksum (for resumable upload verification).

Google Drive files created by the app are never deleted or renamed by it. The app only accesses files and folders it creates with the `drive.file` scope; it cannot list or read the rest of your Drive.

Because folder names, file names, and game names are part of the upload, they are visible to Google as part of your Drive content. Local manifest and cached game names stay on-device unless you opt in to Steam Store name lookup (below).

### Google account metadata

During sign-in and connection verification, the app calls Google Drive's `about.get` endpoint requesting `user(displayName,emailAddress,permissionId)` and `storageQuota(limit,usage)`. The app stores and displays:

- Google account display name, email address, and permission ID (used to identify and bind folders/integrations to an account).
- Google Drive storage limit and current usage (used to display the storage bar in Settings).

The app does not request or read Gmail, contacts, calendar, or other Google data.

## External endpoints contacted

The app contacts only these third-party endpoints:

| Service | Endpoint | When | Notes |
|---|---|---|---|
| Google OAuth | `accounts.google.com/o/oauth2/v2/auth` | When you click Connect and sign in | Opens in your default browser; a temporary loopback listener on `127.0.0.1` receives the OAuth callback. |
| Google OAuth | `oauth2.googleapis.com/token` | Sign-in code exchange and access-token refresh | Sends OAuth client credentials and tokens. |
| Google OAuth | `oauth2.googleapis.com/revoke` | When you revoke an account in Settings | Best-effort token revocation. |
| Google Drive API | `www.googleapis.com/drive/v3` and `www.googleapis.com/upload/drive/v3` | When browsing destinations, verifying an account, or uploading files | Sends the selected account's OAuth token and the file/folder data described above. |
| GitHub Releases | `api.github.com/repos/dragneelfps/screenshot-uploader/releases/latest` | Automatic checks (on by default, shortly after startup and about once per 24 hours with up to 2 hours of jitter) and whenever you click **Check for updates** | The request uses a generic User-Agent (`ScreenshotUploader-UpdateCheck`), does not include the app version or Google account data, and sends `If-None-Match` when an ETag is cached so unchanged responses (HTTP 304) do not count against GitHub's rate limit. GitHub still sees your IP address as with any HTTPS request. Turn automatic checks off in **Settings → Updates**; manual checks always remain available. |
| GitHub Releases | `github.com/dragneelfps/screenshot-uploader/releases/download/...` (redirecting to GitHub's release asset host) | Only when you click **Download update** | Downloads the Windows installer and `SHA256SUMS.txt` using the generic `ScreenshotUploader-UpdateCheck` User-Agent. The app verifies the installer's SHA-256 checksum before saving it to your Downloads folder. It never downloads an installer automatically and never runs the installer. |
| Steam Store | `store.steampowered.com/api/appdetails?appids=<AppID>&l=english` | Only if **Online Steam game-name lookup** is enabled in **Settings → Diagnostics & privacy** (off by default) | Sends only the Steam AppID and language parameter, and only when local Steam manifests and the local `steam_games.json` cache do not already have a game name. With the toggle off, the app never contacts the Steam Store and falls back to `Steam App <AppID>` for unknown games. |

User-initiated actions may also open your default browser to the GitHub release page, a Google Drive folder/file URL, or the privacy policy on GitHub. Those are browser navigations you initiate, not background requests by the app. Clicking **Download update** is also user-initiated and downloads only the verified installer and checksum file described above.

## Local data stored on your computer

The app keeps configuration, queue state, and caches locally:

- **Configuration** (`config.json`): folder configurations (local folder paths, Drive destination paths, included extensions, exclusion patterns, account bindings), Steam/NVIDIA settings, and feature toggles including `autoUpdateCheck` and `steamLookupOnline`. The legacy `google` client fields are reserved for build/runtime OAuth configuration.
- **SQLite database** (`uploads.db`): upload queue and history (local paths, relative paths and file names, content fingerprints/hashes, upload state, errors, timestamps, Drive file IDs), connected Google account metadata (email, display name, permission ID, storage quota/usage), and folder/destination caches.
- **Credentials**: Google access and refresh tokens are stored in the operating system keychain under the service name `screenshot-uploader`. If the keychain is unavailable, the app falls back to files in the local `tokens/` directory, encrypted with current-user Windows DPAPI on Windows or restricted to owner-only permissions on macOS/Linux. Settings shows a warning when fallback storage is in use.
- **Logs** (`logs/`): daily rotating log files, keeping the newest 7 days. Default INFO logs avoid account identity and absolute file paths; setting `RUST_LOG` to a more verbose level can include more diagnostic detail.
- **Steam game-name cache** (`steam_games.json`): AppIDs mapped to locally resolved or opted-in Store names.
- **Gallery thumbnails** (`gallery_thumbs/`): cached local preview images, pruned at startup (up to 30 days old and capped at 256 MB) and removed when their folder or upload history is cleared.
- **Downloaded updates**: installers you explicitly download with **Download update** are saved in your Downloads folder (or the path in `~/.config/user-dirs.dirs` on Linux) after checksum verification. They are ordinary files you can delete; the app does not remove them automatically.
- **WebView profile** (for example `%LOCALAPPDATA%\io.github.screenshot-uploader\` on Windows): WebView2/WebKit runtime data, including the local-storage day marker used to show the update notification at most once per day.

See the **Data locations** table in [README.md](README.md#data-locations) for platform-specific paths.

## Retention and deletion

- **Local thumbnails**: **Settings → Clear cached thumbnails** deletes cached previews; they are recreated when you browse the Gallery.
- **Upload history**: **Settings → Clear upload history** removes completed, failed, and canceled records (and their thumbnails) from Activity/Gallery while keeping active queued, uploading, and retrying jobs.
- **Folders/sources**: removing a folder configuration deletes its watcher, queue entries, upload/gallery history, and cached thumbnails. Local files and files already in Google Drive are not deleted.
- **Google account access**: **Revoke access** in Settings removes the local token, account metadata, and folder bindings first, then asks Google to revoke the token. You can also remove access at <https://myaccount.google.com/permissions>. Files already in Google Drive remain until you delete them in Google Drive.
- **Logs**: old daily log files are removed automatically after 7 days.
- **Downloaded updates**: delete the installer from your Downloads folder whenever you no longer need it.
- **Uninstall**: on Windows, the interactive uninstaller offers to remove local app data (`%APPDATA%\screenshot-uploader` and `%LOCALAPPDATA%\screenshot-uploader`), the WebView2 profile (`%LOCALAPPDATA%\io.github.screenshot-uploader`), and stored Windows Credential Manager tokens (best effort). Silent uninstalls preserve user data unless `/DELETEAPPDATA` is passed. On macOS and Linux, delete the configuration and data directories listed in the README and remove the `screenshot-uploader` keychain entries manually. Uninstalling never deletes your original screenshots or files already uploaded to Google Drive.

## Privacy controls

- **Settings → Updates → Automatic update checks**: on by default; turn off to stop all background GitHub update requests. Manual checks and explicit **Download update** actions still work.
- **Settings → Diagnostics & privacy → Online Steam game-name lookup**: off by default; turn on to allow AppID lookups to `store.steampowered.com` when local manifests/cache lack a name.
- **Settings → Google accounts → Revoke access**: removes local credentials and attempts remote revocation.
- **Settings → Clear cached thumbnails / Clear upload history**: removes local cached/derived data.
