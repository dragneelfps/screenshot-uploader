<script lang="ts">
  import type {
    AccountView,
    AppStatus,
    DownloadedUpdate,
    UpdateDownloadProgress,
    UpdateStatus,
  } from "./types";
  import { accountName, accountStorage } from "./account";
  import Icon from "./Icon.svelte";
  import { accountInitials, countConnectedTargets, formatBytes } from "./ui";

  let {
    status,
    autostart,
    autostartBusy,
    updateStatus,
    updateChecking,
    updateOpening,
    updateDownloading,
    updateDownloadProgress,
    updateDownloadPercent,
    downloadedUpdate,
    openingUpdateFolder,
    autoUpdateBusy,
    steamLookupBusy,
    appVersion,
    onToggleAutostart,
    onToggleAutoUpdateCheck,
    onToggleSteamLookupOnline,
    onCheckUpdates,
    onDownloadUpdate,
    onOpenUpdateFolder,
    onOpenRelease,
    onOpenPrivacyPolicy,
    onOpenLog,
    onQuit,
    onRevokeAccount,
    onNavigateSources,
    onClearThumbnails,
    onClearHistory,
  }: {
    status: AppStatus;
    autostart: boolean;
    autostartBusy: boolean;
    updateStatus: UpdateStatus | null;
    updateChecking: boolean;
    updateOpening: boolean;
    updateDownloading: boolean;
    updateDownloadProgress: UpdateDownloadProgress | null;
    updateDownloadPercent: number;
    downloadedUpdate: DownloadedUpdate | null;
    openingUpdateFolder: boolean;
    autoUpdateBusy: boolean;
    steamLookupBusy: boolean;
    appVersion: string;
    onToggleAutostart: (enabled: boolean) => void;
    onToggleAutoUpdateCheck: (enabled: boolean) => void;
    onToggleSteamLookupOnline: (enabled: boolean) => void;
    onCheckUpdates: () => void;
    onDownloadUpdate: () => void;
    onOpenUpdateFolder: () => void;
    onOpenRelease: () => void;
    onOpenPrivacyPolicy: () => void;
    onOpenLog: () => void;
    onQuit: () => void;
    onRevokeAccount: (account: AccountView) => void;
    onNavigateSources: () => void;
    onClearThumbnails: () => void;
    onClearHistory: () => void;
  } = $props();

  function storagePercent(account: AccountView): number | null {
    if (account.storageLimit == null || account.storageLimit <= 0 || account.storageUsage == null) return null;
    return Math.max(0, Math.min(100, (account.storageUsage / account.storageLimit) * 100));
  }

  function freeStorage(account: AccountView): string {
    if (account.storageLimit == null || account.storageUsage == null) return "";
    return `${formatBytes(Math.max(0, account.storageLimit - account.storageUsage))} free`;
  }

  function accountSecondary(account: AccountView): string {
    if (account.authStatus === "auth_required") {
      return "Reconnect required — Google Drive authorization expired";
    }
    if (account.email && account.displayName && account.displayName !== account.email) {
      return account.displayName;
    }
    return "Connected to Google Drive";
  }

  function handleAutostart(event: Event) {
    onToggleAutostart((event.currentTarget as HTMLInputElement).checked);
  }

  function handleAutoUpdateCheck(event: Event) {
    onToggleAutoUpdateCheck((event.currentTarget as HTMLInputElement).checked);
  }

  function handleSteamLookupOnline(event: Event) {
    onToggleSteamLookupOnline((event.currentTarget as HTMLInputElement).checked);
  }

  let accountRows = $derived(
    status.accounts.map((account) => ({
      account,
      percent: storagePercent(account),
      free: freeStorage(account),
      secondary: accountSecondary(account),
    })),
  );
  let connectedTargets = $derived(countConnectedTargets(status));
  let legacyConnected = $derived(status.accounts.length === 0 && connectedTargets > 0);
  let connectedAccounts = $derived(
    status.accounts.filter((account) => account.authStatus !== "auth_required").length,
  );
</script>

<div class="settings-grid">
  <div class="settings-column">
    <section class="panel settings-panel" aria-label="Google accounts">
      <div class="panel-head">
        <div>
          <div class="panel-title">Google accounts</div>
          <div class="panel-subtitle">Shared sign-ins used by your folders and integrations.</div>
        </div>
        {#if status.accounts.length > 0}
          <span class="panel-count">
            {connectedAccounts === status.accounts.length
              ? `${status.accounts.length} connected`
              : `${connectedAccounts} of ${status.accounts.length} connected`}
          </span>
        {:else if legacyConnected}
          <span class="panel-count">Connected</span>
        {/if}
      </div>
      <div class="settings-body">
        {#if status.accounts.length === 0 && legacyConnected}
          <div class="settings-empty">
            <span class="empty-icon connected"><Icon name="check-circle" size={23} /></span>
            <div>
              <strong>Google Drive is connected</strong>
              <p>
                {connectedTargets === 1 ? "1 source is" : `${connectedTargets} sources are`} uploading with existing
                Google authorization. Reconnect a source if you want to add it to the shared accounts list.
              </p>
            </div>
            <button class="button secondary small" type="button" onclick={onNavigateSources}>
              Go to sources <Icon name="arrow" size={14} />
            </button>
          </div>
        {:else if status.accounts.length === 0}
          <div class="settings-empty">
            <span class="empty-icon"><Icon name="drive" size={23} /></span>
            <div>
              <strong>No Google account connected</strong>
              <p>Connect Google Drive from a source and its account will appear here.</p>
            </div>
            <button class="button primary small" type="button" onclick={onNavigateSources}>
              Go to sources <Icon name="arrow" size={14} />
            </button>
          </div>
        {:else}
          {#each accountRows as row (row.account.permissionId)}
            <div class="account-row">
              <span class="avatar large">{accountInitials(row.account)}</span>
              <div class="account-row-main">
                <strong title={accountName(row.account)}>{accountName(row.account)}</strong>
                <span>{row.secondary}</span>
                {#if row.account.storageUsage != null}
                  <div class="account-storage">
                    {#if row.percent != null}
                      <div class="storage-bar"><span style={`width:${row.percent}%`}></span></div>
                    {/if}
                    <div class="storage-copy">
                      <span>{accountStorage(row.account)}</span>
                      {#if row.percent != null}<span>{row.free}</span>{/if}
                    </div>
                  </div>
                {/if}
              </div>
              <button class="button ghost small quiet-danger" type="button" onclick={() => onRevokeAccount(row.account)}>
                Revoke access
              </button>
            </div>
          {/each}
        {/if}
      </div>
    </section>

    <section class="panel settings-panel" aria-label="Background and startup">
      <div class="panel-head">
        <div>
          <div class="panel-title">Background &amp; startup</div>
          <div class="panel-subtitle">Keep uploads running without leaving this window open.</div>
        </div>
      </div>
      <div class="settings-body">
        <div class="setting-row">
          <span class="setting-icon"><Icon name="upload" size={18} /></span>
          <div class="setting-copy">
            <strong>Background service</strong>
            <span>
              {status.running
                ? "Uploads continue while this window is closed."
                : "The service is stopped. Restart the app to resume uploads."}
            </span>
          </div>
          <span class="status-chip {status.running ? 'ok' : 'error'}">
            <span class="status-dot"></span>{status.running ? "Running" : "Stopped"}
          </span>
        </div>
        <div class="setting-row">
          <span class="setting-icon"><Icon name="power" size={18} /></span>
          <div class="setting-copy">
            <strong>Launch at login</strong>
            <span>Start in the notification area when you sign in to your computer.</span>
          </div>
          <label class="switch" title={autostart ? "Disable launch at login" : "Enable launch at login"}>
            <input
              type="checkbox"
              checked={autostart}
              disabled={autostartBusy}
              aria-label="Launch at login"
              onchange={handleAutostart}
            />
            <span class="switch-track"><span class="switch-thumb"></span></span>
          </label>
        </div>
        <div class="settings-note">
          <Icon name="info" size={15} />
          <span>Closing this window keeps Screenshot Uploader in the system tray. Use Quit to stop the service completely.</span>
        </div>
      </div>
    </section>
  </div>

  <div class="settings-column">
    <section class="panel settings-panel" aria-label="Updates">
      <div class="panel-head">
        <div>
          <div class="panel-title">Updates</div>
          <div class="panel-subtitle">Automatic checks run shortly after startup and about once a day when enabled.</div>
        </div>
      </div>
      <div class="settings-body">
        {#if updateStatus?.updateAvailable}
          <div class="update-card available">
            <span class="update-icon"><Icon name="download" size={20} /></span>
            <div class="update-copy">
              <strong>Screenshot Uploader {updateStatus.latestVersion} is available</strong>
              {#if downloadedUpdate}
                <p>
                  Downloaded {downloadedUpdate.fileName} ({formatBytes(downloadedUpdate.bytes)}). Run the installer
                  from your Downloads folder to finish updating.
                </p>
              {:else if updateDownloading}
                <p>
                  Downloading {updateStatus.installerName ?? "the installer"}…
                  {#if updateDownloadProgress}
                    {formatBytes(updateDownloadProgress.downloadedBytes)}{#if updateDownloadProgress.totalBytes}
                      of {formatBytes(updateDownloadProgress.totalBytes)}{/if}
                  {/if}
                </p>
              {:else}
                <p>
                  You are using version {updateStatus.currentVersion}. Download the verified installer from the app
                  and run it to update.
                </p>
              {/if}
              {#if updateDownloading}
                <div
                  class="update-progress"
                  role="progressbar"
                  aria-label="Update download progress"
                  aria-valuemin="0"
                  aria-valuemax="100"
                  aria-valuenow={Math.round(updateDownloadPercent)}
                >
                  <span style={`width:${updateDownloadPercent}%`}></span>
                </div>
              {/if}
            </div>
            <div class="update-actions">
              {#if downloadedUpdate}
                <button
                  class="button primary small"
                  type="button"
                  onclick={onOpenUpdateFolder}
                  disabled={openingUpdateFolder}
                >
                  {#if openingUpdateFolder}<span class="spinner small"></span>{:else}<Icon name="folder" size={14} />{/if}
                  {openingUpdateFolder ? "Opening…" : "Open folder"}
                </button>
                <button
                  class="button secondary small"
                  type="button"
                  onclick={onDownloadUpdate}
                  disabled={updateDownloading}
                >
                  <Icon name="download" size={14} /> Download again
                </button>
              {:else}
                <button
                  class="button primary small"
                  type="button"
                  onclick={onDownloadUpdate}
                  disabled={updateDownloading || !updateStatus.installerName}
                  title={updateStatus.installerName ? undefined : "This release does not include a Windows installer"}
                >
                  {#if updateDownloading}
                    <span class="spinner small"></span> Downloading…
                  {:else}
                    <Icon name="download" size={14} /> Download update
                  {/if}
                </button>
              {/if}
              <button
                class="button secondary small"
                type="button"
                onclick={onOpenRelease}
                disabled={updateOpening}
              >
                {#if updateOpening}<span class="spinner small"></span>{:else}<Icon name="external" size={14} />{/if}
                {updateOpening ? "Opening…" : "View release on GitHub"}
              </button>
            </div>
          </div>
        {:else}
          <div class="version-card">
            <span class="update-icon"><Icon name="check-circle" size={21} /></span>
            <div class="update-copy">
              <strong>Screenshot Uploader v{appVersion}</strong>
              <p>
                {updateStatus
                  ? "You are running the latest available version."
                  : "Check for updates to see if a newer release is available."}
              </p>
            </div>
          </div>
        {/if}
        <div class="setting-row">
          <span class="setting-icon"><Icon name="refresh" size={18} /></span>
          <div class="setting-copy">
            <strong>Automatic update checks</strong>
            <span>
              Check GitHub Releases shortly after startup and about once every 24 hours (with up to 2 hours of
              jitter). Requests use a generic User-Agent, send no app version or Google account data, and reuse an
              ETag cache. Manual checks always work.
            </span>
          </div>
          <label
            class="switch"
            title={status.autoUpdateCheck ? "Disable automatic update checks" : "Enable automatic update checks"}
          >
            <input
              type="checkbox"
              checked={status.autoUpdateCheck}
              disabled={autoUpdateBusy}
              aria-label="Automatic update checks"
              onchange={handleAutoUpdateCheck}
            />
            <span class="switch-track"><span class="switch-thumb"></span></span>
          </label>
        </div>
        <div class="settings-action-row">
          <span class="settings-action-note">Update downloads only start when you click Download update and are verified with SHA-256.</span>
          <button
            class="button secondary small"
            type="button"
            onclick={onCheckUpdates}
            disabled={updateChecking || updateDownloading}
          >
            {#if updateChecking}
              <span class="spinner small"></span> Checking…
            {:else}
              <Icon name="refresh" size={14} /> Check for updates
            {/if}
          </button>
        </div>
      </div>
    </section>

    <section class="panel settings-panel" aria-label="Diagnostics and privacy">
      <div class="panel-head">
        <div>
          <div class="panel-title">Diagnostics &amp; privacy</div>
          <div class="panel-subtitle">Logs, app controls, and how your Drive access is scoped.</div>
        </div>
      </div>
      <div class="settings-body">
        <div class="setting-row">
          <span class="setting-icon"><Icon name="shield" size={18} /></span>
          <div class="setting-copy">
            <strong>Online Steam game-name lookup</strong>
            <span>
              When enabled, AppIDs are sent to store.steampowered.com only when local Steam manifests and the name
              cache do not resolve a game. Off by default: folders use local names or fall back to “Steam App
              &lt;AppID&gt;”.
            </span>
          </div>
          <label
            class="switch"
            title={status.steamLookupOnline ? "Disable online Steam name lookup" : "Enable online Steam name lookup"}
          >
            <input
              type="checkbox"
              checked={status.steamLookupOnline}
              disabled={steamLookupBusy}
              aria-label="Online Steam game-name lookup"
              onchange={handleSteamLookupOnline}
            />
            <span class="switch-track"><span class="switch-thumb"></span></span>
          </label>
        </div>
        <div class="setting-row">
          <span class="setting-icon"><Icon name="file" size={18} /></span>
          <div class="setting-copy">
            <strong>Application log</strong>
            <span>Inspect watcher, queue, and upload diagnostics.</span>
          </div>
          <button class="button ghost small" type="button" onclick={onOpenLog}>
            <Icon name="external" size={14} /> Open log
          </button>
        </div>
        <div class="setting-row">
          <span class="setting-icon"><Icon name="image" size={18} /></span>
          <div class="setting-copy">
            <strong>Cached thumbnails</strong>
            <span>Delete cached gallery thumbnails. They are recreated when you browse the gallery.</span>
          </div>
          <button class="button ghost small quiet-danger" type="button" onclick={onClearThumbnails}>
            Clear cached thumbnails
          </button>
        </div>
        <div class="setting-row">
          <span class="setting-icon"><Icon name="activity" size={18} /></span>
          <div class="setting-copy">
            <strong>Upload history</strong>
            <span>Remove completed uploads, failures, and canceled items. Active queue entries are kept.</span>
          </div>
          <button class="button ghost small quiet-danger" type="button" onclick={onClearHistory}>
            Clear upload history
          </button>
        </div>
        <div class="setting-row">
          <span class="setting-icon"><Icon name="power" size={18} /></span>
          <div class="setting-copy">
            <strong>Quit Screenshot Uploader</strong>
            <span>Stop the background service and exit the app.</span>
          </div>
          <button class="button ghost small quiet-danger" type="button" onclick={onQuit}>
            Quit app
          </button>
        </div>
        {#if status.credentialFallback}
          <div class="privacy-card warning" role="status">
            <span class="privacy-icon"><Icon name="alert" size={19} /></span>
            <div>
              <strong>Fallback token storage in use</strong>
              <p>
                Your operating system keychain is unavailable, so sign-in tokens are stored in a fallback file
                in the app’s local data directory. On Windows the file is encrypted with Windows DPAPI for your
                user account; on macOS and Linux it is protected by owner-only file permissions.
              </p>
            </div>
          </div>
        {:else}
          <div class="privacy-card">
            <span class="privacy-icon"><Icon name="shield" size={19} /></span>
            <div>
              <strong>Private by design</strong>
              <p>
                Screenshot Uploader uses Google’s non-sensitive <code>drive.file</code> scope and only accesses
                files it creates. Sign-in tokens are stored in your operating system’s keychain.
              </p>
            </div>
          </div>
        {/if}
        <div class="settings-note">
          <Icon name="shield" size={15} />
          <span>
            No telemetry, analytics, ads, or crash uploads. Only the Google Drive, optional GitHub update, and
            opt-in Steam Store endpoints described in the privacy policy are contacted.
            <button class="text-link" type="button" onclick={onOpenPrivacyPolicy}>Read the privacy policy</button>
          </span>
        </div>
      </div>
    </section>
  </div>
</div>
