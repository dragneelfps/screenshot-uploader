# Google Drive Integration — Phase-wise Improvements

> **Decision:** Keep the current custom Google Drive v3 integration built on `reqwest` in `src-tauri/src/drive.rs` and `src-tauri/src/oauth.rs`. Do **not** adopt `google-drive3` (maintenance-mode dependency, separate `hyper` stack, blocking upload readers). There is no official Google Drive library for Rust, so this plan hardens the client we already own.

This document turns the Google Drive integration review into an execution plan. Each phase is independently shippable, ordered by risk, and includes acceptance criteria and regression tests.

## Current state at a glance

**Keep (already good):**
- Desktop OAuth loopback flow on `127.0.0.1:0` with PKCE `S256`, `state`, system browser (`oauth.rs`).
- `drive.file` scope — non-sensitive, least privilege, no restricted-scope verification needed.
- Visible My Drive destination folders (not `appDataFolder`).
- Persistent SQLite queue with WAL, fingerprint-guarded claims, and startup recovery (`store.rs`).
- Existing `reqwest`-based transport is small and easy to test once base URLs are injectable.

**Main problems to fix:**
1. File updates initiate resumable sessions with `POST` instead of `PATCH` (can duplicate or fail updates).
2. "Resumable" uploads never resume: session URI is discarded, headers/Range ignored, 4xx during session marked permanent, 4 KiB stream chunks, no stall timeout.
3. Uploads always declare `application/octet-stream` instead of the real image MIME type.
4. Revoked tokens trigger a token-refresh storm every 10 minutes across the whole queue; UI still shows "Watching for images". Non-auth 403s are misreported as "reconnect".
5. `storageQuotaExceeded` permanently fails queued screenshots; `dailyLimitExceeded` churns every 10 minutes; token-endpoint 429 becomes "reconnect"; no `Retry-After`/inline backoff.
6. Tokens are per-folder, copied blindly between configs (wrong-account risk), forced `prompt=consent` churns against Google's 100 refresh tokens/account/client limit, no account email shown, no revocation, `delete_config` leaks tokens.
7. Folder lookup by non-unique `name` with `pageSize=1`, no `appProperties`, global mutex across network I/O, unbounded stale cache, misleading "app-owned area" copy, fake Shared Drive flags.
8. Changing `remote_root`/account leaves `remote_file_id` stale; `retry_config` and config edits abort every in-flight upload app-wide by doing a full `reload()`.
9. Retries are not idempotent and verify only byte count (no MD5, no pre-generated IDs).
10. `files.list`-heavy request pattern wastes Drive quota (100 units/list vs 5 for `files.get`/`about.get`/`generateIds`).
11. Progress map in `engine.rs` leaks memory; frontend polls every 1.5 s.
12. No HTTP mock tests for `drive.rs`/`oauth.rs`; live Drive never verified.

---

## Phase 0 — Stop corruption, hangs, and token storms (hotfix)

**Goal:** Eliminate data duplication, stuck workers, permanent misclassification, and account-wide retry storms with minimal schema/UX change.

### 0.1 Correct HTTP verbs and MIME types
- [ ] In `drive.rs`, use `PATCH /upload/drive/v3/files/{fileId}` when initiating an update session and `POST /upload/drive/v3/files` when creating. Pass the method into `start_session_request` instead of hardcoding `.post()`.
- [ ] Infer MIME type from file extension (add `mime_guess` or a small extension map; fallback `application/octet-stream`) and send it in metadata `mimeType`, `X-Upload-Content-Type`, and PUT `Content-Type`.

### 0.2 Make the upload loop safe
- [ ] Save `Range`, `Retry-After`, and response status from upload PUTs (do not call `response.bytes()` without capturing headers).
- [ ] On session `400`/`404` (or any non-auth, non-storage, non-rate-limit `4xx` during an active resumable session), restart with a new session URI (bounded) rather than returning `Permanent` and failing the screenshot.
- [ ] Add request timeout / read-stall timeout to the HTTP client or per-chunk PUT so a stalled socket cannot wedge a worker forever.
- [ ] Increase stream read capacity from `ReaderStream::new` default 4 KiB to a sensible buffer (e.g. 256 KiB–1 MiB) and throttle progress callbacks (do not lock+notify per 4 KiB).

### 0.3 Correct error classification
- [ ] Parse both `error.errors[].reason` and `error.details[].reason` in `classify_http`.
- [ ] Split `DriveError` so these are not `AuthRequired`:
  - `domainPolicy`, `insufficientFilePermissions`, `appNotAuthorizedToFile` (remedy is folder access / Picker, not re-consent)
  - `accessNotConfigured` / `SERVICE_DISABLED` (developer/cloud project config)
  - structural limits (`myDriveHierarchyDepthLimitExceeded`, `numChildrenInNonRootLimitExceeded`, `activeItemCreationLimitExceeded`, shared-drive limits)
- [ ] In `oauth.rs`, parse the token endpoint `error` field:
  - `invalid_grant` → `AuthRequired`
  - `invalid_client`, `unauthorized_client` → client-config error (never prompt reconnect)
  - `429`, `5xx`, `temporarily_unavailable`, network errors → `Transient`

### 0.4 Account-level circuit breaker instead of per-job retry
- [ ] On confirmed `AuthRequired` for an account/config, clear `auth_ready`, set card state to "Authentication required", and make its jobs ineligible in `claim_next` (remove the immutable `active_ids` captured in `worker_loop`; claim against a dynamic active set/DB filter).
- [ ] Do not touch the token endpoint again until the user reconnects.
- [ ] Confirm UI card no longer shows green "Watching for images" while auth is required.

### 0.5 Quota & rate-limit handling
- [ ] Treat `storageQuotaExceeded` as an account-level transient/blocked state: leave jobs pending/retrying (not `failed`), pause the account with a cooldown, and auto-resume on retry or after a later successful upload/probe.
- [ ] Separate `dailyLimitExceeded` from per-minute limits: pause with a clear message until reset/manual retry, do not churn every 10 minutes.
- [ ] Add short inline retry with truncated exponential backoff + jitter (honor `Retry-After`) for 429/5xx/rate-limit 403s before escalating to queue retry.
- [ ] Apply a per-account/client cooldown across sibling workers on rate-limit responses.

### 0.6 Lifecycle & hygiene fixes
- [ ] `retry_config` should only update DB state and wake workers — no full `reload()` aborting unrelated uploads/watchers.
- [ ] Remove keychain token in `delete_config` (or document/implement account-level retention explicitly).
- [ ] Prune `Shared.progress` entries when jobs leave `uploading`; persist `bytes_total` on the queue row; reduce status polling pressure.
- [ ] In `oauth.rs`, write the browser success page only after `exchange_code` succeeds; read the callback HTTP request headers in a loop until `\r\n\r\n` with a byte cap; optionally constant-time state comparison and validate the upload session `Location` host.
- [ ] Fix `access_token(force_refresh=true)` double-check under `refresh_lock` (token generation counter) and deduplicate 401 refresh retries.

**Acceptance criteria**
- Updating a modified screenshot targets the existing Drive file ID with `PATCH` and creates no duplicate.
- Killing the session mid-upload or returning session 404 restarts the session and still succeeds.
- Revoked refresh token produces zero further token-endpoint calls until reconnect; card shows "Authentication required".
- Drive full during uploads leaves jobs pending/retrying (never permanently failed); they upload automatically once space is available on a later retry.
- Clicking "Retry queue" does not interrupt an upload running for another folder.
- Uploaded `.png`/`.jpg` have proper `image/*` MIME type in Drive.

**Tests to add**
- Mock HTTP tests with injected Drive/OAuth base URLs: update uses `PATCH`, session 404 retries, 429 `Retry-After`, `invalid_grant` circuit breaker, storage quota queued-not-failed, non-auth 403 classification, token endpoint 429 vs `invalid_grant`.
- Unit tests for error classification with `error.errors` and `error.details` payloads.

---

## Phase 1 — Real resumable uploads, idempotency, and integrity

**Goal:** Make uploads genuinely resumable, byte-verified, and cheap on Drive quota.

- [ ] Implement upload policy:
  - `<= 5 MB`: single `multipart` upload (`uploadType=multipart`) with metadata + bytes, `POST` create / `PATCH` update.
  - `> 5 MB`: proper chunked resumable protocol.
- [ ] Chunked resumable state machine:
  - Initiate with `POST`/`PATCH`, `uploadType=resumable`, `fields=id,size,md5Checksum,mimeType`.
  - Upload chunks in 4–8 MiB multiples of `256 KiB` with `Content-Length` and `Content-Range: bytes start-end/total`.
  - Treat `308 Resume Incomplete` as partial; `200`/`201` as complete; follow server `Range` header for next offset.
  - On network error/timeout/5xx: query status with empty `PUT` + `Content-Range: bytes */{size}`; handle `200/201` (already done), `308` (resume from `Range`), `404` (new session).
  - Persist `(job_id, session_uri, expected_size, remote_id)` in SQLite so app restart/config reload resumes within the 1-week session lifetime.
- [ ] Integrity:
  - Compute MD5 alongside SHA-256 fingerprint at enqueue (or while streaming) and verify Drive's `md5Checksum` + `size` on completion.
  - Skip upload when the remote file already has the same MD5.
  - Re-check local size/mtime after streaming before `mark_success`.
- [ ] Idempotent creates:
  - Store a pre-generated Drive ID (`files.generateIds`, 5 quota units, works for files and folders) on the job before create.
  - Retry with same ID; on `409 Conflict`, `files.get` and verify checksum before marking success.
- [ ] Tag app-created roots/files with `appProperties` (e.g. `su_managed=1`, `su_config=<id>`) to distinguish from same-named user folders/files.
- [ ] Replace in-memory folder cache:
  - Persistent `remote_folders(account_id, parent_folder_id, name) -> folder_id` table.
  - Per-parent single-flight locking; never hold a global lock across network calls on cache hits.
  - Invalidate on 404 via `files.get` (5 quota units) instead of trusting stale cache.
- [ ] Use `about.get?fields=user(...),storageQuota(...)` (5 units) for connection test and account identity instead of `files.list?pageSize=1` (100 units).
- [ ] Remove redundant `find_file` list calls where `remote_file_id`/pre-generated IDs/appProperties suffice; rely on checksum-based reconciliation only when needed.
- [ ] Make Drive/OAuth base URLs injectable (`api_base`, `upload_base`, `token_base`) for tests.

**Acceptance criteria**
- Interrupted upload of a large file resumes from the server-reported byte offset; restart mid-upload resumes via the persisted session URI.
- A file whose content already matches the remote file is not re-uploaded.
- Duplicate create after indeterminate failure is avoided via pre-generated IDs (`409` recovery).
- Connect/test call consumes `about.get` (5 quota units) and returns account email + storage.
- No duplicate folders created when workers upload concurrently into the same new folder path.

**Tests to add**
- Mock server honoring chunk offsets/`308`/`Range`; assert exact `Content-Range` and resume behavior.
- Multipart ≤5 MB create/update test; MD5 mismatch fails/retries; pre-generated ID + 409 recovery test.
- Folder cache concurrency test (two workers, same path, single folder created).
- Mock-server integration tests wired into CI (`cargo test`).

---

## Phase 2 — Account-centric credentials and destination UX

**Goal:** Never mix Google accounts silently, stop refresh-token churn, make destinations and account state explicit.

- [ ] Data model:
  - `accounts` table (`permission_id` from `about.get`, email, display name, auth status, storage snapshot).
  - Secrets keyed by account (`account:<permission_id>`) in OS keychain.
  - `configs` gains `account_id`; lazy migration of existing per-config tokens.
- [ ] UI:
  - Show connected Google account email and storage state on cards/integrations.
  - Connection flow uses `login_hint=<email>` and omits `prompt=consent` when a valid refresh token already exists for that account (fall back to `prompt=consent` only if Google returns no refresh token).
  - Distinguish "unbind folder from account" (`disconnect`) from **explicit account-level "Revoke Google access"** calling `https://oauth2.googleapis.com/revoke` (warn that revoking affects the app's grant for the account).
- [ ] Replace `seed_integration_credential` blind copy: Steam/NVIDIA should use the selected account explicitly (reuse that account's token) instead of copying the first token found.
- [ ] Token storage hardening:
  - Atomic `0600` fallback file creation (create with mode, then rename); reword misleading "protected file" copy on Windows.
  - Wrap keychain reads/writes in `spawn_blocking` with an in-memory token cache.
  - Propagate refresh-save errors instead of `let _ =`.
- [ ] Destination/account change behavior:
  - Track account/destination identity on queue rows; when `remote_root` or `account_id` changes, define and implement policy (clear `remote_file_id` and requeue `uploaded` rows, or move/rename remotely). Switching accounts must not leave `uploaded` rows pointing at the old account's files.
  - Stop `Engine::reload` from cancelling all workers for unrelated configs — update a shared registry/snapshot surgically (or cancel only affected config tasks).
- [ ] OAuth client packaging (verify before changing):
  - Test a Desktop OAuth client with client-ID + PKCE only (`client_secret` optional per Google native-app docs). If the flow succeeds with the bundled client, drop the embedded `client_secret` and build-time secret requirement.
  - Make publishing the OAuth consent screen to **Production** an explicit release requirement (Testing-mode `drive.file` refresh tokens expire in 7 days; cap 100 test users). Basic verification only — `drive.file` is non-sensitive.
- [ ] Product decision: folder destination UX
  - **Option A (default, simplest with `drive.file`):** app-managed folder tree in My Drive; never touch user-created folders; update copy to say "app-managed folder inside your Google Drive" instead of claiming an isolated area.
  - **Option B (optional):** Google Picker on a loopback browser page (with `setAppId`, API key/origin config) to pick an existing folder or Shared Drive folder; grant applies to the picked folder item only (not arbitrary pre-existing children). Prototype before committing. Pasting a folder URL/ID does not grant `drive.file` access to a non-app folder.
  - If Shared Drive destinations are supported, pass real `driveId` + `corpora=drive` and verify `incompleteSearch`.

**Acceptance criteria**
- Connecting a second folder to the same Google account reuses/refresh-mints tokens without spamming `prompt=consent` and never exceeds one live token per account.
- UI displays which Google account each folder uploads to; Steam/NVIDIA never silently use a different account.
- Removing a folder cleans its credential bindings; "Revoke Google access" actually revokes.
- Changing a folder's `remoteRoot` or account has a defined, tested effect on already-uploaded rows.
- Enabling/editing one config does not abort in-flight uploads of other configs.

**Tests to add**
- Account token reuse/migration test; no-consent reconnect test (mock OAuth).
- `remote_root` change resets/requeues per policy; account change resets `remote_file_id`.
- Reload/update of config A does not cancel upload of config B.
- Fallback file created with `0600` from the start (unix test).

---

## Phase 3 — Release, observability, and continuous verification

**Goal:** Ship the production OAuth setup and prevent regressions like the ones that reached `drive.rs`.

- [ ] Publish OAuth consent screen to production (basic verification for non-sensitive `drive.file`); verify refresh-token longevity.
- [ ] Complete/validate the no-secret PKCE client decision in Cloud Console and README/CI secrets.
- [ ] Add repeatable sandbox Google account smoke-test script (not run in default CI) covering: connect, create, update existing file, rename, interrupted large upload resume, restart resume, storage-full/auth-revoked simulations against mocks or sandbox account.
- [ ] Add structured logging for Drive errors with HTTP status, reason(s), method, and job id (without tokens) to speed diagnosis.
- [ ] Add metrics/status surfacing for account-level health states and last error reasons in UI activity panel.
- [ ] Update README:
  - correct `drive.file` classification (non-sensitive, not restricted),
  - document folder ownership semantics and any Picker/Shared Drive support,
  - document live Drive verification status and required manual checks.
- [ ] Keep `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt`, `npm run check` green; ensure mock-server tests run in CI.

---

## Suggested file map for implementation

| File | Changes |
|---|---|
| `src-tauri/src/drive.rs` | Method-correct sessions, MIME types, chunked resumable state machine, multipart small uploads, MD5 verify, `about.get` test, `generateIds`, `appProperties` tagging/lookups, persistent per-parent folder cache, injectable base URLs, error parsing (`errors` + `details`), single-flight token refresh. |
| `src-tauri/src/oauth.rs` | OAuth token error parsing, loopback header read loop, success page after exchange, `login_hint`, conditional `prompt=consent`, optional revoke helper, testable endpoints. |
| `src-tauri/src/credentials.rs` | Account-keyed tokens, atomic restricted fallback files, save error propagation, in-memory cache / blocking wrapper. |
| `src-tauri/src/engine.rs` | Dynamic active-account claiming, account circuit breaker, per-account cooldown, no global reload aborts, session persistence resume, progress pruning, account status in snapshot. |
| `src-tauri/src/store.rs` | `accounts`, `remote_folders`, session state fields, `md5`, `pregenerated_id`, destination/account identity columns, retry reset helpers. |
| `src-tauri/src/service.rs` | Account-aware connect/disconnect/revoke, `retry_config` without reload, config update destination remap policy, account email in status. |
| `src-tauri/src/config.rs` | `account_id` / destination identity, migration, normalized copy. |
| `src/lib/ConfigCard.svelte`, `SteamCard.svelte`, `NvidiaCard.svelte`, `App.svelte`, `types.ts` | Account email/status display, accurate auth state, revoke-action UX, throttled polling/progress. |
| `src-tauri/src/oauth_config.rs` | Optional `client_secret` if verification passes; docs updates. |
| `src-tauri/Cargo.toml` | Add `mime_guess` and an MD5 crate (e.g. `md-5`); dev-dependency for mock HTTP server (e.g. `wiremock`/`httpmock`). |

---

## Phase checklist summary

The section-level status below reflects current implementation; the per-item checkboxes in Phases 0–2 above are retained from the original plan. External console checks that cannot be verified from the repository are called out explicitly.

- [x] **Phase 0:** `PATCH` updates, real MIME types, safe session 4xx handling, timeouts, error taxonomy, account-scoped circuit breaker and cooldown, structural-error source blocking, quota/rate-limit fixes (storage-full keeps jobs retrying rather than failing), no-reload retry, cleanup hygiene.
- [x] **Phase 1:** chunked resumable uploads with persisted sessions, MD5/size verification, pre-generated IDs, `appProperties`, persistent folder cache, `about.get`, injectable endpoints + mock tests.
- [x] **Phase 2:** per-account tokens + migration, account email UI, conditional consent, explicit revoke, atomic fallback storage, destination/account change policy with in-flight lease invalidation, surgical engine updates, folder UX decision (Option A: app-managed folder tree and "app-managed folder inside your Google Drive" wording). All Phase 0–2 code items above are implemented; production OAuth consent setup and live client-secret-free verification remain external console checks tracked in Phase 3.
- [ ] **Phase 3 (partially complete):** README accuracy updates and CI enforcement (formatting, tests, Clippy, frontend checks/build, `cargo audit`, Drive mock tests) are in place. Production OAuth consent/verification, live client-secret-free checks, the sandbox smoke-test script, and fuller Drive error/account-health observability remain.

## Explicit non-goals

- Migrating to `google-drive3` or any third-party Drive crate.
- Using `appDataFolder` (would hide screenshots from the user's Drive).
- Requesting full `drive` or `drive.readonly` restricted scopes.
- Service accounts (no Drive storage quota; cannot own My Drive files).
- Remote deletion/rename sync of local files (out of scope unless separately requested). Reconciliation is non-destructive: missing local files are hidden/canceled locally, and neither local files nor Google Drive files are deleted automatically.
- Replacing Desktop loopback OAuth with an embedded webview login (disallowed by Google OAuth policy).
