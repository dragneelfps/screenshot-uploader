<script lang="ts">
  import { onMount } from "svelte";
  import { api, errorMessage } from "./lib/api";
  import type { AccountView, AppStatus, Config, ConfigView, Toast, UpdateStatus } from "./lib/types";
  import { accountName, accountStorage } from "./lib/account";
  import Icon from "./lib/Icon.svelte";
  import ConfigModal from "./lib/ConfigModal.svelte";
  import ConfigCard from "./lib/ConfigCard.svelte";
  import SteamCard from "./lib/SteamCard.svelte";
  import NvidiaCard from "./lib/NvidiaCard.svelte";
  import UploadActivityPanel from "./lib/UploadActivityPanel.svelte";
  import ConfirmDialog from "./lib/ConfirmDialog.svelte";
  import ConnectOverlay from "./lib/ConnectOverlay.svelte";

  type ConfirmState = {
    title: string;
    message: string;
    confirmLabel: string;
    danger: boolean;
    action: () => Promise<void>;
  };

  let status = $state<AppStatus | null>(null);
  let loading = $state(true);
  let loadError = $state<string | null>(null);
  let configModal = $state<{ config: Config | null } | null>(null);
  let confirmState = $state<ConfirmState | null>(null);
  let connecting = $state<{ id: string; name: string } | null>(null);
  let autostart = $state(false);
  let autostartBusy = $state(false);
  let steamBusy = $state(false);
  let nvidiaBusy = $state(false);
  let pending = $state<Record<string, boolean>>({});
  let openingDrive = $state<Record<string, boolean>>({});
  let updateStatus = $state<UpdateStatus | null>(null);
  let updateChecking = $state(false);
  let updateOpening = $state(false);
  let updateDismissed = $state(false);
  let toasts = $state<Toast[]>([]);

  let mounted = false;
  let fetchSeq = 0;
  let toastSeq = 0;
  let pollTimer: number | undefined;
  let updateStartupTimer: number | undefined;
  let updatePollTimer: number | undefined;
  let fallbackUpdateNotificationDay: string | null = null;

  const UPDATE_CHECK_INTERVAL_MS = 10 * 60 * 1000;
  const UPDATE_NOTIFICATION_STORAGE_KEY = "screenshot-uploader.last-update-notification-day";

  function todayKey(): string {
    const now = new Date();
    const month = String(now.getMonth() + 1).padStart(2, "0");
    const day = String(now.getDate()).padStart(2, "0");
    return `${now.getFullYear()}-${month}-${day}`;
  }

  function shouldNotifyUpdateToday(): boolean {
    const today = todayKey();
    try {
      return window.localStorage.getItem(UPDATE_NOTIFICATION_STORAGE_KEY) !== today;
    } catch {
      return fallbackUpdateNotificationDay !== today;
    }
  }

  function markUpdateNotifiedToday(): void {
    const today = todayKey();
    fallbackUpdateNotificationDay = today;
    try {
      window.localStorage.setItem(UPDATE_NOTIFICATION_STORAGE_KEY, today);
    } catch {
      // Fall back to the in-memory day marker when storage is unavailable.
    }
  }

  const steamActive = $derived(status?.steam.enabled ?? false);
  const nvidiaActive = $derived(status?.nvidia.enabled ?? false);
  const hasAutomaticIntegrations = $derived(steamActive || nvidiaActive);
  const totalEnabled = $derived(
    (status?.configs.filter((view) => view.config.enabled).length ?? 0) +
      (steamActive ? 1 : 0) +
      (nvidiaActive ? 1 : 0),
  );
  const totalConnected = $derived(
    (status?.configs.filter((view) => view.authReady).length ?? 0) +
      (steamActive && status?.steam.authReady ? 1 : 0) +
      (nvidiaActive && status?.nvidia.authReady ? 1 : 0),
  );
  const uploading = $derived(
    (status?.configs.reduce((sum, view) => sum + view.queue.uploading, 0) ?? 0) +
      (steamActive ? (status?.steam.queue.uploading ?? 0) : 0) +
      (nvidiaActive ? (status?.nvidia.queue.uploading ?? 0) : 0),
  );
  const waiting = $derived(
    (status?.configs.reduce((sum, view) => sum + view.queue.queued + view.queue.retryWait, 0) ?? 0) +
      (steamActive ? (status?.steam.queue.queued ?? 0) + (status?.steam.queue.retryWait ?? 0) : 0) +
      (nvidiaActive ? (status?.nvidia.queue.queued ?? 0) + (status?.nvidia.queue.retryWait ?? 0) : 0),
  );
  const failed = $derived(
    (status?.configs.reduce((sum, view) => sum + view.queue.failed, 0) ?? 0) +
      (steamActive ? (status?.steam.queue.failed ?? 0) : 0) +
      (nvidiaActive ? (status?.nvidia.queue.failed ?? 0) : 0),
  );
  const steamConfigId = $derived(status?.steam.configId ?? null);
  const steamPending = $derived(steamBusy || (steamConfigId ? (pending[steamConfigId] ?? false) : false));
  const nvidiaConfigId = $derived(status?.nvidia.configId ?? null);
  const nvidiaPending = $derived(
    nvidiaBusy || (nvidiaConfigId ? (pending[nvidiaConfigId] ?? false) : false),
  );

  async function refresh(silent = true) {
    const seq = ++fetchSeq;
    try {
      const next = await api.getStatus();
      if (!mounted || seq !== fetchSeq) return;
      status = next;
      loadError = null;
    } catch (err) {
      if (!mounted || seq !== fetchSeq) return;
      if (!silent || !status) loadError = errorMessage(err);
    }
  }

  async function loadAutostart() {
    try {
      autostart = await api.getAutostart();
    } catch {
      autostart = false;
    }
  }

  async function initialize() {
    await Promise.all([refresh(false), loadAutostart()]);
    if (mounted) loading = false;
  }

  onMount(() => {
    mounted = true;
    void initialize();
    pollTimer = window.setInterval(() => {
      if (!connecting) void refresh(true);
    }, 3000);
    updateStartupTimer = window.setTimeout(() => {
      if (!connecting) void checkUpdates(true);
    }, 1500);
    updatePollTimer = window.setInterval(() => {
      if (!connecting) void checkUpdates(true);
    }, UPDATE_CHECK_INTERVAL_MS);
    return () => {
      mounted = false;
      if (pollTimer) window.clearInterval(pollTimer);
      if (updateStartupTimer) window.clearTimeout(updateStartupTimer);
      if (updatePollTimer) window.clearInterval(updatePollTimer);
    };
  });

  async function checkUpdates(automatic = false) {
    if (updateChecking) return;
    updateChecking = true;
    try {
      const result = await api.checkForUpdates();
      if (!mounted) return;
      updateStatus = result;
      if (result.updateAvailable) {
        if (!automatic) {
          updateDismissed = false;
        } else if (shouldNotifyUpdateToday()) {
          markUpdateNotifiedToday();
          updateDismissed = false;
          notify("info", `Screenshot Uploader ${result.latestVersion} is available.`, 9000);
        }
      } else if (!automatic) {
        notify("success", `Screenshot Uploader ${result.currentVersion} is up to date.`);
      }
    } catch (err) {
      if (automatic) {
        console.debug("Automatic update check failed", err);
      } else {
        notify("error", `Could not check for updates: ${errorMessage(err)}`, 9000);
      }
    } finally {
      updateChecking = false;
    }
  }

  async function openUpdateRelease() {
    const url = updateStatus?.releaseUrl;
    if (!url || updateOpening) return;
    updateOpening = true;
    try {
      await api.openReleasePage(url);
    } catch (err) {
      notify("error", `Could not open the release page: ${errorMessage(err)}`, 9000);
    } finally {
      updateOpening = false;
    }
  }

  function dismissToast(id: number) {
    toasts = toasts.filter((toast) => toast.id !== id);
  }

  function notify(kind: Toast["kind"], message: string, timeout = 5200) {
    const id = ++toastSeq;
    toasts = [...toasts, { id, kind, message }];
    if (timeout > 0) {
      window.setTimeout(() => dismissToast(id), timeout);
    }
  }

  function toastIcon(kind: Toast["kind"]): string {
    if (kind === "success") return "check";
    if (kind === "error" || kind === "warning") return "alert";
    return "info";
  }

  function setPending(id: string, value: boolean) {
    if (value) {
      pending = { ...pending, [id]: true };
    } else {
      const next = { ...pending };
      delete next[id];
      pending = next;
    }
  }

  function setOpeningDrive(id: string, value: boolean) {
    if (value) {
      openingDrive = { ...openingDrive, [id]: true };
    } else {
      const next = { ...openingDrive };
      delete next[id];
      openingDrive = next;
    }
  }

  function openConfig(config: Config | null) {
    configModal = { config };
  }

  function handleSaved(saved: Config) {
    const edited = status?.configs.some((view) => view.config.id === saved.id) ?? false;
    configModal = null;
    void refresh(true);
    notify("success", edited ? `Updated “${saved.name}”.` : `Added “${saved.name}”.`);
  }

  async function toggleConfig(view: ConfigView, enabled: boolean) {
    const id = view.config.id;
    if (pending[id]) return;
    setPending(id, true);
    try {
      await api.setEnabled(id, enabled);
      await refresh(true);
    } catch (err) {
      notify("error", `Could not update “${view.config.name}”: ${errorMessage(err)}`, 8000);
      await refresh(true);
    } finally {
      setPending(id, false);
    }
  }

  function retryConfig(view: ConfigView) {
    void retryTarget(view.config.id, view.config.name);
  }

  async function retryTarget(id: string, name: string) {
    if (pending[id]) return;
    setPending(id, true);
    try {
      await api.retryConfig(id);
      await refresh(true);
      notify("info", `Retrying queued uploads for “${name}”.`);
    } catch (err) {
      notify("error", `Could not retry “${name}”: ${errorMessage(err)}`, 8000);
    } finally {
      setPending(id, false);
    }
  }

  function connectConfig(view: ConfigView) {
    void connectTarget(view.config.id, view.config.name);
  }

  async function openDriveTarget(id: string, name: string) {
    if (openingDrive[id]) return;
    setOpeningDrive(id, true);
    try {
      await api.openDriveFolder(id);
    } catch (err) {
      notify("error", `Could not open “${name}” in Google Drive: ${errorMessage(err)}`, 12000);
      await refresh(true);
    } finally {
      setOpeningDrive(id, false);
    }
  }

  async function connectTarget(id: string, name: string) {
    if (connecting) return;
    connecting = { id, name };
    try {
      const outcome = await api.connectConfig(id);
      await refresh(true);
      if (outcome.usedFallback) {
        notify(
          "warning",
          "Connected, but the OS keychain was unavailable. The token was saved to a local file in the app configuration directory.",
          11000,
        );
      } else {
        notify("success", `“${name}” is connected to Google Drive.`);
      }
    } catch (err) {
      notify("error", `Could not connect “${name}”: ${errorMessage(err)}`, 12000);
    } finally {
      connecting = null;
      await refresh(true);
    }
  }

  function askRemove(view: ConfigView) {
    confirmState = {
      title: `Remove “${view.config.name}”?`,
      message:
        "Its watcher and pending queue entries will be removed. Files already uploaded to Google Drive are not deleted.",
      confirmLabel: "Remove folder",
      danger: true,
      action: async () => {
        await api.deleteConfig(view.config.id);
        confirmState = null;
        await refresh(true);
        notify("success", `Removed “${view.config.name}”.`);
      },
    };
  }

  function askDisconnect(view: ConfigView) {
    askDisconnectTarget(view.config.id, view.config.name);
  }

  function askDisconnectTarget(id: string, name: string) {
    confirmState = {
      title: `Unbind “${name}” from Google Drive?`,
      message:
        "This only unbinds this folder; the Google account stays connected for other folders. Files already in Google Drive are not changed. Use Revoke access on the account to remove the app's Google grant entirely.",
      confirmLabel: "Unbind folder",
      danger: false,
      action: async () => {
        await api.disconnectConfig(id);
        confirmState = null;
        await refresh(true);
        notify("info", `Unbound “${name}” from Google Drive.`);
      },
    };
  }

  function askRevokeAccount(account: AccountView) {
    const label = accountName(account);
    confirmState = {
      title: `Revoke Google access for ${label}?`,
      message:
        "This removes the app's Google grant for this account and every folder or integration using it. Files already in Google Drive are not deleted. You will need to sign in again to upload.",
      confirmLabel: "Revoke access",
      danger: true,
      action: async () => {
        await api.revokeAccount(account.permissionId);
        confirmState = null;
        await refresh(true);
        notify("info", `Revoked Google access for ${label}.`);
      },
    };
  }

  async function selectSteamGoogleAccount(accountId: string | null) {
    if (steamBusy) return;
    steamBusy = true;
    try {
      await api.setSteamAccount(accountId);
      await refresh(true);
      notify("success", "Updated Google account for Steam Screenshots.");
    } catch (err) {
      notify("error", `Could not select Google account: ${errorMessage(err)}`, 9000);
      await refresh(true);
    } finally {
      steamBusy = false;
    }
  }

  async function selectNvidiaGoogleAccount(accountId: string | null) {
    if (nvidiaBusy) return;
    nvidiaBusy = true;
    try {
      await api.setNvidiaAccount(accountId);
      await refresh(true);
      notify("success", "Updated Google account for NVIDIA Screenshots.");
    } catch (err) {
      notify("error", `Could not select Google account: ${errorMessage(err)}`, 9000);
      await refresh(true);
    } finally {
      nvidiaBusy = false;
    }
  }

  async function toggleSteam(enabled: boolean) {
    if (steamBusy) return;
    steamBusy = true;
    try {
      await api.setSteamEnabled(enabled);
      await refresh(true);
      if (!enabled) {
        notify("info", "Steam Screenshots uploads paused. Queued screenshots are kept.");
      } else if (status?.steam.needsAccount) {
        notify("info", "Steam Screenshots enabled. Choose which Steam account to use.");
      } else {
        notify("success", "Steam Screenshots enabled. New screenshots will upload automatically.");
      }
    } catch (err) {
      notify("error", `Could not update Steam integration: ${errorMessage(err)}`, 9000);
      await refresh(true);
    } finally {
      steamBusy = false;
    }
  }

  async function selectSteamAccount(userId: string) {
    if (steamBusy) return;
    steamBusy = true;
    try {
      await api.setSteamUser(userId);
      await refresh(true);
      const account = status?.steam.selectedAccountName ?? userId;
      notify("success", `Using Steam account ${account}.`);
    } catch (err) {
      notify("error", `Could not select Steam account: ${errorMessage(err)}`, 9000);
      await refresh(true);
    } finally {
      steamBusy = false;
    }
  }

  function connectSteam() {
    const id = status?.steam.configId;
    if (id) void connectTarget(id, "Steam Screenshots");
  }

  function retrySteam() {
    const id = status?.steam.configId;
    if (id) void retryTarget(id, "Steam Screenshots");
  }

  function openSteamDrive() {
    const id = status?.steam.configId;
    if (id) void openDriveTarget(id, "Steam Screenshots");
  }

  function disconnectSteam() {
    const id = status?.steam.configId;
    if (id) askDisconnectTarget(id, "Steam Screenshots");
  }

  async function toggleNvidia(enabled: boolean) {
    if (nvidiaBusy) return;
    nvidiaBusy = true;
    try {
      await api.setNvidiaEnabled(enabled);
      await refresh(true);
      if (!enabled) {
        notify("info", "NVIDIA Screenshots uploads paused. Queued screenshots are kept.");
      } else if (!status?.nvidia.available) {
        notify("warning", "NVIDIA Screenshots enabled, but the gallery folder still needs to be found.", 9000);
      } else {
        notify("success", "NVIDIA Screenshots enabled. New captures will upload automatically.");
      }
    } catch (err) {
      notify("error", `Could not update NVIDIA integration: ${errorMessage(err)}`, 9000);
      await refresh(true);
    } finally {
      nvidiaBusy = false;
    }
  }

  async function chooseNvidiaFolder() {
    if (nvidiaBusy) return;
    nvidiaBusy = true;
    try {
      const path = await api.pickFolder();
      if (!path) return;
      await api.setNvidiaGalleryRoot(path);
      await refresh(true);
      notify("success", `Using NVIDIA gallery folder ${path}.`, 8000);
    } catch (err) {
      notify("error", `Could not set NVIDIA gallery folder: ${errorMessage(err)}`, 9000);
      await refresh(true);
    } finally {
      nvidiaBusy = false;
    }
  }

  async function redetectNvidia() {
    if (nvidiaBusy) return;
    nvidiaBusy = true;
    try {
      await api.setNvidiaGalleryRoot(null);
      await refresh(true);
      if (status?.nvidia.available) {
        notify("success", "NVIDIA gallery folder re-detected.");
      } else {
        notify("warning", "NVIDIA gallery was not detected. Choose the folder manually.", 9000);
      }
    } catch (err) {
      notify("error", `Could not re-detect NVIDIA gallery: ${errorMessage(err)}`, 9000);
      await refresh(true);
    } finally {
      nvidiaBusy = false;
    }
  }

  function connectNvidia() {
    const id = status?.nvidia.configId;
    if (id) void connectTarget(id, "NVIDIA Screenshots");
  }

  function retryNvidia() {
    const id = status?.nvidia.configId;
    if (id) void retryTarget(id, "NVIDIA Screenshots");
  }

  function openNvidiaDrive() {
    const id = status?.nvidia.configId;
    if (id) void openDriveTarget(id, "NVIDIA Screenshots");
  }

  function disconnectNvidia() {
    const id = status?.nvidia.configId;
    if (id) askDisconnectTarget(id, "NVIDIA Screenshots");
  }

  async function toggleAutostart(enabled: boolean) {
    if (autostartBusy) return;
    const previous = autostart;
    autostart = enabled;
    autostartBusy = true;
    try {
      autostart = await api.setAutostart(enabled);
      notify("success", autostart ? "Screenshot Uploader will launch at login in the background." : "Launch at login disabled.");
    } catch (err) {
      autostart = previous;
      notify("error", `Could not change launch-at-login: ${errorMessage(err)}`, 8000);
    } finally {
      autostartBusy = false;
    }
  }

  async function openLog() {
    try {
      await api.openLog();
    } catch (err) {
      notify("error", `Could not open the log file: ${errorMessage(err)}`);
    }
  }

  async function quitApp() {
    try {
      await api.quitApp();
    } catch (err) {
      notify("error", `Could not quit: ${errorMessage(err)}`);
    }
  }
</script>

{#snippet folderCard(view: ConfigView)}
  <ConfigCard
    {view}
    pending={pending[view.config.id] ?? false}
    openingDrive={openingDrive[view.config.id] ?? false}
    disabled={(pending[view.config.id] ?? false) || connecting !== null}
    oauthConfigured={status?.oauthConfigured ?? false}
    onToggle={(enabled) => void toggleConfig(view, enabled)}
    onConnect={() => void connectConfig(view)}
    onOpenDrive={() => void openDriveTarget(view.config.id, view.config.name)}
    onRetry={() => void retryConfig(view)}
    onEdit={() => openConfig(view.config)}
    onRemove={() => askRemove(view)}
    onDisconnect={() => askDisconnect(view)}
  />
{/snippet}

<div class="app-shell">
  <header class="app-header">
    <div class="brand">
      <div class="brand-mark" aria-hidden="true"><Icon name="upload" size={24} strokeWidth={2.1} /></div>
      <div>
        <h1>Screenshot Uploader</h1>
        <p>New images, automatically sent to Google Drive.</p>
      </div>
    </div>
    <div class="header-actions">
      <button class="button primary" type="button" onclick={() => openConfig(null)} disabled={!status}>
        <Icon name="plus" size={17} strokeWidth={2.1} /> Add folder
      </button>
      <button class="icon-button quiet" type="button" title="Quit Screenshot Uploader" aria-label="Quit Screenshot Uploader" onclick={quitApp}>
        <Icon name="power" size={18} />
      </button>
    </div>
  </header>

  <main class="app-main">
    {#if loading}
      <section class="center-state">
        <span class="spinner large"></span>
        <p>Starting Screenshot Uploader…</p>
      </section>
    {:else if !status}
      <section class="center-state error-state">
        <div class="state-icon"><Icon name="alert" size={28} /></div>
        <h2>Could not reach the uploader service</h2>
        <p>{loadError ?? "The background service did not respond."}</p>
        <button class="button primary" type="button" onclick={() => void initialize()}>Try again</button>
      </section>
    {:else}
      {#if !status.oauthConfigured}
        <div class="banner warning" role="status">
          <Icon name="alert" size={19} />
          <div>
            <strong>Google sign-in is not configured in this build.</strong>
            <span>Rebuild with <code>SU_GOOGLE_CLIENT_ID</code> and <code>SU_GOOGLE_CLIENT_SECRET</code>, or install an official release. You can still prepare folders now.</span>
          </div>
        </div>
      {/if}

      {#if updateStatus?.updateAvailable && !updateDismissed}
        <div class="banner update" role="status">
          <Icon name="download" size={19} />
          <div class="banner-copy">
            <strong>Screenshot Uploader {updateStatus.latestVersion} is available</strong>
            <span>You are using version {updateStatus.currentVersion}. Download the new installer from the GitHub release page and install it manually.</span>
          </div>
          <div class="banner-actions">
            <button class="button primary" type="button" onclick={() => void openUpdateRelease()} disabled={updateOpening}>
              <Icon name="external" size={15} /> {updateOpening ? "Opening…" : "View release on GitHub"}
            </button>
            <button class="button ghost" type="button" onclick={() => (updateDismissed = true)} disabled={updateOpening}>
              Dismiss
            </button>
          </div>
        </div>
      {/if}

      <section class="overview-bar" aria-label="Uploader overview">
        <div class="service-state">
          <span class="pulse {status.running ? 'live' : ''}"></span>
          <div>
            <strong>{status.running ? "Background service is running" : "Background service is stopped"}</strong>
            <span>{status.running ? "Closing this window keeps uploads going." : "Use Retry or restart the app."}</span>
          </div>
        </div>
        <div class="overview-stats">
          <div class="stat">
            <span class="stat-value">{totalConnected}<small>/{totalEnabled}</small></span>
            <span class="stat-label">connected</span>
          </div>
          <div class="stat">
            <span class="stat-value">{uploading}</span>
            <span class="stat-label">uploading</span>
          </div>
          <div class="stat {failed > 0 ? 'attention' : ''}">
            <span class="stat-value">{waiting + uploading}</span>
            <span class="stat-label">in queue</span>
          </div>
        </div>
      </section>

      {#if status.accounts.length > 0}
        <section class="accounts-panel" aria-label="Connected Google accounts">
          <div class="accounts-panel-head">
            <h2>Google accounts</h2>
            <span>Shared Google sign-ins used by your folders and integrations</span>
          </div>
          <div class="accounts-list">
            {#each status.accounts as account (account.permissionId)}
              <div class="account-chip">
                <span class="account-chip-email">{accountName(account)}</span>
                {#if accountStorage(account)}
                  <span class="account-chip-storage">{accountStorage(account)}</span>
                {/if}
                <button
                  class="button ghost subtle"
                  type="button"
                  onclick={() => askRevokeAccount(account)}
                  disabled={connecting !== null}
                >
                  Revoke access
                </button>
              </div>
            {/each}
          </div>
        </section>
      {/if}

      <SteamCard
        steam={status.steam}
        accounts={status.accounts}
        oauthConfigured={status.oauthConfigured}
        pending={steamPending}
        openingDrive={steamConfigId ? (openingDrive[steamConfigId] ?? false) : false}
        disabled={connecting !== null}
        onToggle={(enabled) => void toggleSteam(enabled)}
        onSelectAccount={(userId) => void selectSteamAccount(userId)}
        onSelectGoogleAccount={(accountId) => void selectSteamGoogleAccount(accountId)}
        onConnect={connectSteam}
        onOpenDrive={openSteamDrive}
        onDisconnect={disconnectSteam}
        onRetry={retrySteam}
      />

      <NvidiaCard
        nvidia={status.nvidia}
        accounts={status.accounts}
        oauthConfigured={status.oauthConfigured}
        pending={nvidiaPending}
        openingDrive={nvidiaConfigId ? (openingDrive[nvidiaConfigId] ?? false) : false}
        disabled={connecting !== null}
        onToggle={(enabled) => void toggleNvidia(enabled)}
        onChooseFolder={() => void chooseNvidiaFolder()}
        onRedetect={() => void redetectNvidia()}
        onSelectGoogleAccount={(accountId) => void selectNvidiaGoogleAccount(accountId)}
        onConnect={connectNvidia}
        onOpenDrive={openNvidiaDrive}
        onDisconnect={disconnectNvidia}
        onRetry={retryNvidia}
      />

      {#if status.configs.length === 0}
        <section class="empty-state">
          <div class="empty-art" aria-hidden="true">
            <div class="empty-folder"><Icon name="folder" size={38} strokeWidth={1.5} /></div>
            <div class="empty-arrow"><span></span><Icon name="upload" size={19} /></div>
            <div class="empty-cloud"><Icon name="drive" size={32} strokeWidth={1.5} /></div>
          </div>
          <h2>{hasAutomaticIntegrations ? "Automatic integrations are handled separately" : "No custom folders are being watched yet"}</h2>
          <p>
            {hasAutomaticIntegrations
              ? "Steam and NVIDIA screenshots upload automatically to their own Drive folders. Add a folder here if you also want to upload other images."
              : "Add a folder of screenshots or images. Anything new, including images in nested folders, is uploaded to Google Drive automatically."}
          </p>
          <button class="button primary large-button" type="button" onclick={() => openConfig(null)}>
            <Icon name="plus" size={18} strokeWidth={2.1} /> {hasAutomaticIntegrations ? "Add another folder" : "Add your first folder"}
          </button>
          <div class="empty-steps">
            <span><b>1</b> Choose a folder</span>
            <span><b>2</b> Connect Google Drive</span>
            <span><b>3</b> Let it run in the tray</span>
          </div>
        </section>
      {:else}
        <div class="section-heading">
          <div>
            <h2>Watched folders</h2>
            <p>{status.configs.length} configured · changes are saved automatically</p>
          </div>
          <span class="security-note"><Icon name="check" size={14} /> Uses Google’s <code>drive.file</code> scope</span>
        </div>

        <div class="config-list">
          {#each status.configs as view (view.config.id)}
            {@render folderCard(view)}
          {/each}

          <button class="add-another" type="button" onclick={() => openConfig(null)} disabled={connecting !== null}>
            <Icon name="plus" size={17} /> Add another folder
          </button>
        </div>
      {/if}

      {#if status.activity.length > 0}
        <UploadActivityPanel activity={status.activity} />
      {/if}
    {/if}
  </main>

  <footer class="app-footer">
    <div class="footer-left">
      <button class="footer-link" type="button" onclick={() => void openLog()}>
        <Icon name="file" size={15} /> Open log
      </button>
      <span class="footer-divider">·</span>
      <span>Runs in the system tray when closed</span>
    </div>
    <div class="footer-right">
      <button class="footer-link" type="button" onclick={() => void checkUpdates(false)} disabled={updateChecking}>
        {#if updateChecking}<span class="spinner small dark"></span>{:else}<Icon name="refresh" size={14} />{/if}
        {updateChecking ? "Checking…" : "Check for updates"}
      </button>
      <label class="autostart">
        <input
          type="checkbox"
          checked={autostart}
          disabled={autostartBusy}
          onchange={(event) => void toggleAutostart((event.currentTarget as HTMLInputElement).checked)}
        />
        <span class="mini-check" aria-hidden="true"><Icon name="check" size={12} strokeWidth={2.6} /></span>
        Launch at login
      </label>
    </div>
  </footer>
</div>

{#if configModal}
  <ConfigModal
    config={configModal.config}
    accounts={status?.accounts ?? []}
    onClose={() => (configModal = null)}
    onSaved={handleSaved}
  />
{/if}

{#if confirmState}
  <ConfirmDialog
    title={confirmState.title}
    message={confirmState.message}
    confirmLabel={confirmState.confirmLabel}
    danger={confirmState.danger}
    onClose={() => (confirmState = null)}
    onConfirm={confirmState.action}
  />
{/if}

{#if connecting}
  <ConnectOverlay name={connecting.name} />
{/if}

<div class="toast-region" aria-live="polite" aria-atomic="false">
  {#each toasts as toast (toast.id)}
    <div class="toast {toast.kind}" role={toast.kind === "error" ? "alert" : "status"}>
      <span class="toast-icon"><Icon name={toastIcon(toast.kind)} size={17} /></span>
      <p>{toast.message}</p>
      <button class="toast-close" type="button" aria-label="Dismiss notification" onclick={() => dismissToast(toast.id)}>
        <Icon name="x" size={15} />
      </button>
    </div>
  {/each}
</div>
