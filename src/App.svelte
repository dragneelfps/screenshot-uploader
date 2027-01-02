<script lang="ts">
  import { onMount, tick } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { api, errorMessage } from "./lib/api";
  import type {
    AccountView,
    AppStatus,
    AppView,
    Config,
    ConfigView,
    DownloadedUpdate,
    GalleryItem,
    Toast,
    UpdateDownloadProgress,
    UpdateStatus,
    UploadActivity,
  } from "./lib/types";
  import { accountName } from "./lib/account";
  import Icon from "./lib/Icon.svelte";
  import OverviewView from "./lib/OverviewView.svelte";
  import ActivityView from "./lib/ActivityView.svelte";
  import GalleryView from "./lib/GalleryView.svelte";
  import SourcesView from "./lib/SourcesView.svelte";
  import SettingsView from "./lib/SettingsView.svelte";
  import ConfigModal from "./lib/ConfigModal.svelte";
  import ConfirmDialog from "./lib/ConfirmDialog.svelte";
  import ConnectOverlay from "./lib/ConnectOverlay.svelte";
  import {
    accountInitials,
    countConnectedTargets,
    formatBytes,
    summarizeQueues,
    summarizeSources,
  } from "./lib/ui";

  type ConfirmState = {
    title: string;
    message: string;
    confirmLabel: string;
    danger: boolean;
    action: () => Promise<void>;
  };

  const APP_VERSION = __APP_VERSION__;
  const VIEWS: AppView[] = ["gallery", "activity", "sources", "settings"];
  const PAGE_META: Record<AppView, { title: string; subtitle: string }> = {
    gallery: { title: "Gallery", subtitle: "Browse your backed-up screenshots by day or in a clean grid." },
    activity: { title: "Activity", subtitle: "Live progress and recent uploads across every source." },
    sources: { title: "Sources", subtitle: "Choose what gets backed up and where it goes." },
    settings: { title: "Settings", subtitle: "Manage accounts, startup, updates, and diagnostics." },
  };
  const OVERVIEW_META = {
    title: "Overview",
    subtitle: "A clear view of your automatic screenshot backup.",
  };
  const WORKSPACE_NAV = [
    { id: "gallery", label: "Gallery", icon: "image" },
    { id: "activity", label: "Activity", icon: "activity" },
    { id: "sources", label: "Sources", icon: "layers" },
  ] as const;

  function viewFromHash(): AppView {
    const value = window.location.hash.replace(/^#\/?/, "") as AppView;
    return VIEWS.includes(value) ? value : "gallery";
  }

  let view = $state<AppView>(viewFromHash());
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
  let jobPending = $state<Record<number, boolean>>({});
  let openingDrive = $state<Record<string, boolean>>({});
  let updateStatus = $state<UpdateStatus | null>(null);
  let updateChecking = $state(false);
  let updateOpening = $state(false);
  let updateDismissed = $state(false);
  let updateDownloading = $state(false);
  let updateDownloadProgress = $state<UpdateDownloadProgress | null>(null);
  let downloadedUpdate = $state<DownloadedUpdate | null>(null);
  let openingUpdateFolder = $state(false);
  let autoUpdateBusy = $state(false);
  let steamLookupBusy = $state(false);
  let toasts = $state<Toast[]>([]);
  let galleryItems = $state<GalleryItem[] | null>(null);
  let galleryTotal = $state(0);
  let galleryLoading = $state(false);
  let galleryLoadingMore = $state(false);
  let galleryError = $state<string | null>(null);

  let mounted = false;
  let fetchSeq = 0;
  let toastSeq = 0;
  let pollTimer: number | undefined;
  let galleryPollTimer: number | undefined;
  let fallbackUpdateNotificationDay: string | null = null;
  let pollingRunning = false;
  let initialized = false;
  let disposed = false;
  let pageVisible = typeof document !== "undefined" ? document.visibilityState !== "hidden" : true;
  let windowFocused = true;
  let nativeWindowVisible = true;
  let visibilityCheckSeq = 0;
  let unlisteners: Array<() => void> = [];

  const STATUS_POLL_INTERVAL_MS = 3_000;
  const GALLERY_POLL_INTERVAL_MS = 20_000;
  const GALLERY_PAGE_SIZE = 500;
  const GALLERY_MAX_PAGE_SIZE = 5000;
  const UPDATE_NOTIFICATION_STORAGE_KEY = "screenshot-uploader.last-update-notification-day";

  let queue = $derived(status ? summarizeQueues(status) : null);
  let sources = $derived(status ? summarizeSources(status) : null);
  let uploading = $derived(queue?.uploading ?? 0);
  let waiting = $derived(queue?.waiting ?? 0);
  let failed = $derived(queue?.failed ?? 0);
  let navBadge = $derived(uploading + waiting);
  let primaryAccount = $derived(status?.accounts[0] ?? null);
  let connectedTargets = $derived(status ? countConnectedTargets(status) : 0);
  let emptyGalleryOnboarding = $derived(
    view === "gallery" && galleryItems !== null && galleryItems.length === 0 && !galleryError,
  );
  let pageMeta = $derived(emptyGalleryOnboarding ? OVERVIEW_META : PAGE_META[view]);

  let updateDownloadPercent = $derived.by(() => {
    const progress = updateDownloadProgress;
    if (!progress || !progress.totalBytes || progress.totalBytes <= 0) return 0;
    return Math.max(0, Math.min(100, (progress.downloadedBytes / progress.totalBytes) * 100));
  });

  let steamConfigId = $derived(status?.steam.configId ?? null);
  let nvidiaConfigId = $derived(status?.nvidia.configId ?? null);
  let steamPending = $derived(steamBusy || (steamConfigId ? (pending[steamConfigId] ?? false) : false));
  let nvidiaPending = $derived(nvidiaBusy || (nvidiaConfigId ? (pending[nvidiaConfigId] ?? false) : false));
  let steamOpeningDrive = $derived(steamConfigId ? (openingDrive[steamConfigId] ?? false) : false);
  let nvidiaOpeningDrive = $derived(nvidiaConfigId ? (openingDrive[nvidiaConfigId] ?? false) : false);

  let health = $derived.by((): { tone: string; label: string; title: string } => {
    if (!status) return { tone: "neutral", label: "Starting…", title: "Connecting to the background service." };
    if (!status.running) {
      return { tone: "red", label: "Service stopped", title: "The background service is not running." };
    }
    const issueCount = sources?.issues ?? 0;
    if (issueCount > 0) {
      return {
        tone: "warn",
        label: issueCount === 1 ? "1 source needs attention" : `${issueCount} sources need attention`,
        title: "Open Sources to reconnect a source or retry an upload.",
      };
    }
    if (failed > 0) {
      return {
        tone: "warn",
        label: failed === 1 ? "1 upload failed" : `${failed} uploads failed`,
        title: "Review failed uploads in Activity.",
      };
    }
    if ((sources?.enabled ?? 0) > 0) {
      return { tone: "ok", label: "All systems operational", title: "Automatic backup is running." };
    }
    return { tone: "neutral", label: "Ready for a source", title: "Add a source to begin backing up images." };
  });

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

  function sameUpdateStatus(a: UpdateStatus, b: UpdateStatus): boolean {
    return (
      a.currentVersion === b.currentVersion &&
      a.latestVersion === b.latestVersion &&
      a.updateAvailable === b.updateAvailable &&
      a.releaseUrl === b.releaseUrl
    );
  }

  function handleAutomaticUpdateStatus(next: UpdateStatus): void {
    const previous = updateStatus;
    updateStatus = next;
    if (!next.updateAvailable || previous?.latestVersion !== next.latestVersion) {
      downloadedUpdate = null;
      if (!next.updateAvailable) updateDownloadProgress = null;
    }
    if (previous && sameUpdateStatus(previous, next)) return;
    if (!next.updateAvailable) return;
    if (shouldNotifyUpdateToday()) {
      markUpdateNotifiedToday();
      updateDismissed = false;
      notify("info", `Screenshot Uploader ${next.latestVersion} is available.`, 9000);
    }
  }

  function navigate(next: AppView): void {
    view = next;
    if (next === "gallery") void loadGallery(false);
    try {
      history.replaceState(null, "", `#${next}`);
    } catch {
      // Hash updates are optional; navigation still works if the URL cannot change.
    }
    void tick().then(() => {
      document.querySelector<HTMLElement>(".app-main")?.scrollTo({ top: 0 });
    });
  }

  async function loadGallery(reportError = false) {
    if (galleryLoading || galleryLoadingMore) return;
    galleryLoading = true;
    try {
      const loaded = galleryItems?.length ?? 0;
      const limit = Math.min(Math.max(loaded, GALLERY_PAGE_SIZE), GALLERY_MAX_PAGE_SIZE);
      const page = await api.getGallery(0, limit);
      galleryItems = page.items;
      galleryTotal = page.total;
      galleryError = null;
    } catch (err) {
      const message = errorMessage(err);
      galleryError = message;
      if (reportError && galleryItems) {
        notify("error", `Could not refresh the gallery: ${message}`, 8000);
      }
    } finally {
      galleryLoading = false;
    }
  }

  async function loadMoreGallery() {
    if (galleryLoading || galleryLoadingMore) return;
    const loaded = galleryItems?.length ?? 0;
    if (loaded >= galleryTotal) return;
    galleryLoadingMore = true;
    try {
      const page = await api.getGallery(loaded, GALLERY_PAGE_SIZE);
      const existing = new Set((galleryItems ?? []).map((item) => item.jobId));
      const appended = page.items.filter((item) => !existing.has(item.jobId));
      galleryItems = [...(galleryItems ?? []), ...appended];
      galleryTotal = page.total;
      galleryError = null;
    } catch (err) {
      const message = errorMessage(err);
      galleryError = message;
      notify("error", `Could not load more screenshots: ${message}`, 8000);
    } finally {
      galleryLoadingMore = false;
    }
  }

  async function refresh(silent = true) {
    const seq = ++fetchSeq;
    try {
      const next = await api.getStatus();
      if (!mounted || seq !== fetchSeq) return;
      status = next;
      if (next.updateStatus) handleAutomaticUpdateStatus(next.updateStatus);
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
    if (view === "gallery") void loadGallery(false);
  }

  function pollingAllowed(): boolean {
    return mounted && pageVisible && nativeWindowVisible;
  }

  async function readNativeWindowVisible(): Promise<boolean | null> {
    try {
      const currentWindow = getCurrentWindow();
      const [visible, minimized] = await Promise.all([
        currentWindow.isVisible(),
        currentWindow.isMinimized(),
      ]);
      return visible && !minimized;
    } catch {
      return null;
    }
  }

  function stopPollingTimers() {
    if (pollTimer !== undefined) {
      window.clearInterval(pollTimer);
      pollTimer = undefined;
    }
    if (galleryPollTimer !== undefined) {
      window.clearInterval(galleryPollTimer);
      galleryPollTimer = undefined;
    }
  }

  function startPollingTimers() {
    if (!pollingAllowed()) return;
    if (pollTimer === undefined) {
      pollTimer = window.setInterval(() => {
        if (pollingAllowed() && !connecting) void refresh(true);
      }, STATUS_POLL_INTERVAL_MS);
    }
    if (galleryPollTimer === undefined) {
      galleryPollTimer = window.setInterval(() => {
        if (pollingAllowed() && view === "gallery" && status?.running && !connecting && !galleryLoading) {
          void loadGallery(false);
        }
      }, GALLERY_POLL_INTERVAL_MS);
    }
  }

  function syncPolling() {
    if (!mounted) return;
    if (pollingAllowed()) {
      if (!pollingRunning) {
        pollingRunning = true;
        startPollingTimers();
        if (!initialized) {
          initialized = true;
          void initialize();
        } else {
          if (!connecting) void refresh(true);
          if (view === "gallery") void loadGallery(false);
        }
      } else {
        startPollingTimers();
      }
    } else if (pollingRunning) {
      pollingRunning = false;
      stopPollingTimers();
    }
  }

  async function refreshNativeVisibility() {
    const seq = ++visibilityCheckSeq;
    const visible = await readNativeWindowVisible();
    if (!mounted || disposed || seq !== visibilityCheckSeq) return;
    if (visible !== null) nativeWindowVisible = visible;
    syncPolling();
  }

  onMount(() => {
    mounted = true;
    disposed = false;
    pageVisible = typeof document !== "undefined" ? document.visibilityState !== "hidden" : true;
    const handleVisibilityChange = () => {
      pageVisible = document.visibilityState !== "hidden";
      if (pageVisible) {
        void refreshNativeVisibility();
      } else {
        syncPolling();
      }
    };
    const handleFocus = () => {
      windowFocused = true;
      nativeWindowVisible = true;
      syncPolling();
    };
    const handleBlur = () => {
      windowFocused = false;
      syncPolling();
    };
    const handleHashChange = () => {
      view = viewFromHash();
      if (view === "gallery") void loadGallery(false);
    };
    document.addEventListener("visibilitychange", handleVisibilityChange);
    window.addEventListener("focus", handleFocus);
    window.addEventListener("blur", handleBlur);
    window.addEventListener("hashchange", handleHashChange);

    let tauriSetupDisposed = false;
    void (async () => {
      try {
        const currentWindow = getCurrentWindow();
        const [unlistenFocus, unlistenResized, unlistenVisibility, unlistenUpdateDownload] =
          await Promise.all([
            currentWindow.onFocusChanged(({ payload: focused }) => {
              windowFocused = focused;
              if (focused) nativeWindowVisible = true;
              syncPolling();
              if (focused) void refreshNativeVisibility();
            }),
            currentWindow.onResized(() => {
              void refreshNativeVisibility();
            }),
            listen<boolean>("window-visibility", (event) => {
              nativeWindowVisible = event.payload;
              if (event.payload) {
                windowFocused = true;
                syncPolling();
              } else {
                syncPolling();
              }
            }),
            listen<UpdateDownloadProgress>("update-download-progress", (event) => {
              if (updateDownloading) updateDownloadProgress = event.payload;
            }),
          ]);
        if (tauriSetupDisposed) {
          unlistenFocus();
          unlistenResized();
          unlistenVisibility();
          unlistenUpdateDownload();
          return;
        }
        unlisteners.push(
          unlistenFocus,
          unlistenResized,
          unlistenVisibility,
          unlistenUpdateDownload,
        );
      } catch {
        // Browser-only development falls back to document visibility/focus events.
      }
    })();

    void (async () => {
      const seq = ++visibilityCheckSeq;
      const native = await readNativeWindowVisible();
      if (!mounted || tauriSetupDisposed || seq !== visibilityCheckSeq) return;
      if (native !== null) nativeWindowVisible = native;
      syncPolling();
    })();

    return () => {
      mounted = false;
      disposed = true;
      tauriSetupDisposed = true;
      document.removeEventListener("visibilitychange", handleVisibilityChange);
      window.removeEventListener("focus", handleFocus);
      window.removeEventListener("blur", handleBlur);
      window.removeEventListener("hashchange", handleHashChange);
      for (const unlisten of unlisteners) unlisten();
      unlisteners = [];
      pollingRunning = false;
      stopPollingTimers();
    };
  });

  async function checkUpdates() {
    if (updateChecking || updateDownloading) return;
    updateChecking = true;
    try {
      const result = await api.checkForUpdates();
      if (!mounted) return;
      const previous = updateStatus;
      updateStatus = result;
      if (!result.updateAvailable || previous?.latestVersion !== result.latestVersion) {
        downloadedUpdate = null;
        if (!result.updateAvailable) updateDownloadProgress = null;
      }
      if (result.updateAvailable) {
        updateDismissed = false;
      } else {
        notify("success", `Screenshot Uploader ${result.currentVersion} is up to date.`);
      }
    } catch (err) {
      notify("error", `Could not check for updates: ${errorMessage(err)}`, 9000);
    } finally {
      updateChecking = false;
    }
  }

  async function downloadUpdate() {
    if (updateDownloading || !updateStatus?.updateAvailable) return;
    updateDownloading = true;
    updateDownloadProgress = {
      downloadedBytes: 0,
      totalBytes: updateStatus.downloadSize,
    };
    downloadedUpdate = null;
    try {
      const result = await api.downloadUpdate();
      if (!mounted) return;
      downloadedUpdate = result;
      notify(
        "success",
        `Downloaded ${result.fileName}. Run the installer from your Downloads folder to update.`,
        12000,
      );
    } catch (err) {
      notify("error", `Could not download the update: ${errorMessage(err)}`, 12000);
    } finally {
      updateDownloading = false;
      updateDownloadProgress = null;
    }
  }

  async function openUpdateFolder() {
    if (openingUpdateFolder) return;
    openingUpdateFolder = true;
    try {
      await api.openUpdateFolder();
    } catch (err) {
      notify("error", `Could not open the downloads folder: ${errorMessage(err)}`, 9000);
    } finally {
      openingUpdateFolder = false;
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
    if (view === "gallery") void loadGallery(false);
    notify("success", edited ? `Updated “${saved.name}”.` : `Added “${saved.name}”.`);
  }

  async function openGalleryDrive(item: GalleryItem) {
    try {
      await api.openGalleryInDrive(item.jobId);
    } catch (err) {
      notify("error", `Could not open in Google Drive: ${errorMessage(err)}`, 10000);
    }
  }

  async function openGalleryFile(item: GalleryItem) {
    try {
      await api.openGalleryFile(item.jobId);
    } catch (err) {
      notify("error", `Could not open the screenshot: ${errorMessage(err)}`, 9000);
    }
  }

  async function revealGalleryFile(item: GalleryItem) {
    try {
      await api.revealGalleryFile(item.jobId);
    } catch (err) {
      notify("error", `Could not show the screenshot in the file manager: ${errorMessage(err)}`, 9000);
    }
  }

  async function copyGalleryLink(item: GalleryItem) {
    if (!item.remoteFileId) return;
    try {
      await api.copyGalleryLink(item.jobId);
      notify("success", "Google Drive link copied.");
    } catch (err) {
      notify("error", `Could not copy the link: ${errorMessage(err)}`, 8000);
    }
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

  function setJobPending(id: number, value: boolean) {
    if (value) jobPending = { ...jobPending, [id]: true };
    else {
      const next = { ...jobPending };
      delete next[id];
      jobPending = next;
    }
  }

  async function retryJob(item: UploadActivity) {
    if (jobPending[item.jobId]) return;
    setJobPending(item.jobId, true);
    try {
      await api.retryJob(item.jobId);
      await refresh(true);
      notify("info", `Retrying “${item.fileName}”.`);
    } catch (err) {
      notify("error", `Could not retry “${item.fileName}”: ${errorMessage(err)}`, 8000);
      await refresh(true);
    } finally {
      setJobPending(item.jobId, false);
    }
  }

  async function showActivityFile(item: UploadActivity) {
    try {
      await api.revealGalleryFile(item.jobId);
    } catch (err) {
      notify("error", `Could not show “${item.fileName}” in the file manager: ${errorMessage(err)}`, 9000);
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
          "Connected, but the OS keychain was unavailable. The token was saved to a fallback file in the app’s local data directory (Windows DPAPI-encrypted for your user; owner-only permissions on macOS/Linux).",
          14000,
        );
      } else {
        notify("success", `“${name}” is connected to Google Drive.`);
      }
    } catch (err) {
      notify("error", `Could not connect “${name}”: ${errorMessage(err)}`, 12000);
    } finally {
      connecting = null;
      await refresh(true);
      syncPolling();
    }
  }

  function askRemove(view: ConfigView) {
    confirmState = {
      title: `Remove “${view.config.name}”?`,
      message:
        "Its watcher, pending queue entries, upload/gallery history, and cached thumbnails will be removed. Local files and files already uploaded to Google Drive are not deleted.",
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
        const outcome = await api.revokeAccount(account.permissionId);
        confirmState = null;
        await refresh(true);
        if (outcome.warning) {
          notify("warning", outcome.warning, 16000);
        } else {
          notify("info", `Revoked Google access for ${label}.`);
        }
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
    const id = steamConfigId;
    if (id) void connectTarget(id, "Steam Screenshots");
  }

  function retrySteam() {
    const id = steamConfigId;
    if (id) void retryTarget(id, "Steam Screenshots");
  }

  function openSteamDrive() {
    const id = steamConfigId;
    if (id) void openDriveTarget(id, "Steam Screenshots");
  }

  function disconnectSteam() {
    const id = steamConfigId;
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
    const id = nvidiaConfigId;
    if (id) void connectTarget(id, "NVIDIA Screenshots");
  }

  function retryNvidia() {
    const id = nvidiaConfigId;
    if (id) void retryTarget(id, "NVIDIA Screenshots");
  }

  function openNvidiaDrive() {
    const id = nvidiaConfigId;
    if (id) void openDriveTarget(id, "NVIDIA Screenshots");
  }

  function disconnectNvidia() {
    const id = nvidiaConfigId;
    if (id) askDisconnectTarget(id, "NVIDIA Screenshots");
  }

  async function toggleAutostart(enabled: boolean) {
    if (autostartBusy) return;
    const previous = autostart;
    autostart = enabled;
    autostartBusy = true;
    try {
      autostart = await api.setAutostart(enabled);
      notify(
        "success",
        autostart ? "Screenshot Uploader will launch at login in the background." : "Launch at login disabled.",
      );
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

  async function openPrivacyPolicy() {
    try {
      await api.openPrivacyPolicy();
    } catch (err) {
      notify("error", `Could not open the privacy policy: ${errorMessage(err)}`, 9000);
    }
  }

  async function toggleAutoUpdateCheck(enabled: boolean) {
    if (autoUpdateBusy) return;
    autoUpdateBusy = true;
    try {
      await api.setAutoUpdateCheck(enabled);
      await refresh(true);
      notify(
        "success",
        enabled
          ? "Automatic update checks enabled."
          : "Automatic update checks disabled. Manual checks still work.",
      );
    } catch (err) {
      notify("error", `Could not update automatic update checks: ${errorMessage(err)}`, 9000);
      await refresh(true);
    } finally {
      autoUpdateBusy = false;
    }
  }

  async function toggleSteamLookupOnline(enabled: boolean) {
    if (steamLookupBusy) return;
    steamLookupBusy = true;
    try {
      await api.setSteamLookupOnline(enabled);
      await refresh(true);
      notify(
        "success",
        enabled
          ? "Online Steam game-name lookup enabled. AppIDs are sent to store.steampowered.com only when no local name is found."
          : "Online Steam game-name lookup disabled. Local Steam manifests and cached names are used.",
        9000,
      );
    } catch (err) {
      notify("error", `Could not update Steam online lookup: ${errorMessage(err)}`, 9000);
      await refresh(true);
    } finally {
      steamLookupBusy = false;
    }
  }

  function askClearThumbnails() {
    confirmState = {
      title: "Clear cached thumbnails?",
      message:
        "Cached gallery thumbnails will be deleted from local app data and recreated as you browse. Original screenshots and files already uploaded to Google Drive are not affected.",
      confirmLabel: "Clear thumbnails",
      danger: false,
      action: async () => {
        const outcome = await api.clearThumbnailCache();
        confirmState = null;
        await refresh(true);
        if (view === "gallery") void loadGallery(false);
        const count = outcome.removedFiles;
        notify("success", `Cleared ${count} cached thumbnail${count === 1 ? "" : "s"}.`);
      },
    };
  }

  function askClearHistory() {
    confirmState = {
      title: "Clear upload history?",
      message:
        "Completed upload history (uploaded, failed, and canceled items) will be removed from Activity and Gallery, along with their cached thumbnails. Queued, uploading, and retrying jobs are kept. Local screenshots and files already uploaded to Google Drive are not deleted.",
      confirmLabel: "Clear history",
      danger: true,
      action: async () => {
        const outcome = await api.clearUploadHistory();
        confirmState = null;
        await refresh(true);
        if (view === "gallery") void loadGallery(false);
        const count = outcome.removedJobs;
        notify("success", `Cleared ${count} history item${count === 1 ? "" : "s"}.`);
      },
    };
  }

  async function quitApp() {
    try {
      await api.quitApp();
    } catch (err) {
      notify("error", `Could not quit: ${errorMessage(err)}`);
    }
  }
</script>

<div class="app-shell">
  <aside class="sidebar" aria-label="Navigation">
    <div class="brand">
      <div class="brand-mark" aria-hidden="true"><Icon name="upload" size={20} strokeWidth={2} /></div>
      <div class="brand-copy">
        <div class="brand-name">Screenshot Uploader</div>
        <div class="brand-caption">BACKUP CONSOLE</div>
      </div>
    </div>

    <div class="nav-label">WORKSPACE</div>
    <nav class="nav" aria-label="Workspace">
      {#each WORKSPACE_NAV as item (item.id)}
        <button
          class="nav-item {view === item.id ? 'active' : ''}"
          type="button"
          aria-current={view === item.id ? "page" : undefined}
          title={item.label}
          onclick={() => navigate(item.id)}
        >
          <Icon name={item.icon} size={18} />
          <span class="nav-text">{item.label}</span>
          {#if item.id === "activity" && navBadge > 0}
            <span class="nav-badge" title={`${navBadge} in the upload queue`}>{navBadge > 99 ? "99+" : navBadge}</span>
          {/if}
        </button>
      {/each}
    </nav>
    <div class="nav-separator"></div>
    <nav class="nav" aria-label="Configuration">
      <button
        class="nav-item {view === 'settings' ? 'active' : ''}"
        type="button"
        aria-current={view === "settings" ? "page" : undefined}
        title="Settings"
        onclick={() => navigate("settings")}
      >
        <Icon name="settings" size={18} />
        <span class="nav-text">Settings</span>
      </button>
    </nav>

    <div class="sidebar-spacer"></div>

    <div class="tray-note">
      <div class="tray-note-top">
        <span class="dot {!status ? 'pending' : status.running ? '' : 'off'}"></span>
        <span>{!status ? "Checking background service" : status.running ? "Running in the background" : "Background service stopped"}</span>
      </div>
      <p>
        {!status
          ? "Connecting to Screenshot Uploader…"
          : status.running
            ? "Uploads continue when you close this window."
            : "Restart the app to resume automatic uploads."}
      </p>
    </div>

    <button class="account" type="button" title="Manage Google accounts" onclick={() => navigate("settings")}>
      {#if primaryAccount}
        <span class="avatar">{accountInitials(primaryAccount)}</span>
        <span class="account-copy">
          <strong>{primaryAccount.displayName || accountName(primaryAccount)}</strong>
          <span>{primaryAccount.email && primaryAccount.displayName ? primaryAccount.email : "Google Drive account"}</span>
        </span>
      {:else if connectedTargets > 0}
        <span class="avatar empty"><Icon name="drive" size={15} /></span>
        <span class="account-copy">
          <strong>Google Drive</strong>
          <span>Connected</span>
        </span>
      {:else}
        <span class="avatar empty"><Icon name="drive" size={15} /></span>
        <span class="account-copy">
          <strong>Google Drive</strong>
          <span>Not connected</span>
        </span>
      {/if}
      <Icon name="more" size={16} />
    </button>
  </aside>

  <div class="workspace">
    <header class="main-head">
      <div class="page-heading">
        <h1 class="page-title">{pageMeta.title}</h1>
        <p class="page-subtitle">{pageMeta.subtitle}</p>
      </div>
      <div class="head-actions">
        {#if status && view !== "gallery"}
          <span class="service-pill {health.tone}" title={health.title}>
            <span class="dot"></span>
            <span class="service-label">{health.label}</span>
          </span>
        {/if}
        <button
          class="button primary"
          type="button"
          onclick={() => openConfig(null)}
          disabled={!status || loading || connecting !== null}
        >
          <Icon name="plus" size={16} strokeWidth={2} /> Add source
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
          <div class="state-icon"><Icon name="alert" size={26} /></div>
          <h2>Could not reach the uploader service</h2>
          <p>{loadError ?? "The background service did not respond."}</p>
          <button class="button primary" type="button" onclick={() => void initialize()}>Try again</button>
        </section>
      {:else}
        <div class="content-wrap">
          {#if !status.oauthConfigured}
            <div class="banner warning" role="status">
              <Icon name="alert" size={18} />
              <div class="banner-copy">
                <strong>Google sign-in is not configured in this build.</strong>
                <span>
                  Rebuild with <code>SU_GOOGLE_CLIENT_ID</code> and <code>SU_GOOGLE_CLIENT_SECRET</code>, or install
                  an official release. You can still prepare folders now.
                </span>
              </div>
            </div>
          {/if}

          {#if updateStatus?.updateAvailable && !updateDismissed}
            <div class="banner update" role="status">
              <Icon name="download" size={18} />
              <div class="banner-copy">
                <strong>Screenshot Uploader {updateStatus.latestVersion} is available</strong>
                <span>
                  {#if downloadedUpdate}
                    Downloaded {downloadedUpdate.fileName}. Run the installer to finish updating.
                  {:else if updateDownloading}
                    Downloading {updateStatus.installerName ?? "the installer"}…
                    {#if updateDownloadProgress}
                      {formatBytes(updateDownloadProgress.downloadedBytes)}{#if updateDownloadProgress.totalBytes}
                        of {formatBytes(updateDownloadProgress.totalBytes)}{/if}
                    {/if}
                  {:else}
                    You are using version {updateStatus.currentVersion}. Download the verified installer from the app
                    and run it to update.
                  {/if}
                </span>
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
              <div class="banner-actions">
                {#if downloadedUpdate}
                  <button
                    class="button primary small"
                    type="button"
                    onclick={() => void openUpdateFolder()}
                    disabled={openingUpdateFolder}
                  >
                    {#if openingUpdateFolder}
                      <span class="spinner small"></span> Opening…
                    {:else}
                      <Icon name="folder" size={14} /> Open folder
                    {/if}
                  </button>
                  <button
                    class="button secondary small"
                    type="button"
                    onclick={() => void downloadUpdate()}
                    disabled={updateDownloading}
                  >
                    <Icon name="download" size={14} /> Download again
                  </button>
                {:else}
                  <button
                    class="button primary small"
                    type="button"
                    onclick={() => void downloadUpdate()}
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
                  onclick={() => void openUpdateRelease()}
                  disabled={updateOpening}
                >
                  {#if updateOpening}
                    <span class="spinner small"></span> Opening…
                  {:else}
                    <Icon name="external" size={14} /> View release on GitHub
                  {/if}
                </button>
                <button
                  class="button ghost small"
                  type="button"
                  onclick={() => (updateDismissed = true)}
                  disabled={updateOpening || updateDownloading}
                >
                  Dismiss
                </button>
              </div>
            </div>
          {/if}

          {#if view === "gallery"}
            {#if emptyGalleryOnboarding}
              <OverviewView
                {status}
                onAddSource={() => openConfig(null)}
                onNavigate={navigate}
              />
            {:else}
              <GalleryView
                {status}
                items={galleryItems}
                totalCount={galleryTotal}
                loading={galleryLoading}
                loadingMore={galleryLoadingMore}
                error={galleryError}
                onRefresh={() => void loadGallery(false)}
                onLoadMore={() => void loadMoreGallery()}
                onOpenDrive={(item) => void openGalleryDrive(item)}
                onOpenFile={(item) => void openGalleryFile(item)}
                onRevealFile={(item) => void revealGalleryFile(item)}
                onCopyLink={(item) => void copyGalleryLink(item)}
                onAddSource={() => openConfig(null)}
                onNavigateSources={() => navigate("sources")}
                onNavigateActivity={() => navigate("activity")}
              />
            {/if}
          {:else if view === "activity"}
            <ActivityView
              {status}
              onRetryJob={(item) => void retryJob(item)}
              onShowFile={(item) => void showActivityFile(item)}
              busyJobs={jobPending}
            />
          {:else if view === "sources"}
            <SourcesView
              {status}
              {pending}
              {openingDrive}
              connecting={connecting !== null}
              {steamPending}
              {nvidiaPending}
              {steamOpeningDrive}
              {nvidiaOpeningDrive}
              onAddFolder={() => openConfig(null)}
              onToggleConfig={(configView, enabled) => void toggleConfig(configView, enabled)}
              onConnectConfig={(configView) => connectConfig(configView)}
              onOpenDrive={(id, name) => void openDriveTarget(id, name)}
              onRetryTarget={(id, name) => void retryTarget(id, name)}
              onEditConfig={(config) => openConfig(config)}
              onRemoveConfig={(configView) => askRemove(configView)}
              onDisconnectConfig={(configView) => askDisconnect(configView)}
              onToggleSteam={(enabled) => void toggleSteam(enabled)}
              onSelectSteamAccount={(userId) => void selectSteamAccount(userId)}
              onSelectSteamGoogleAccount={(accountId) => void selectSteamGoogleAccount(accountId)}
              onConnectSteam={connectSteam}
              onOpenSteamDrive={openSteamDrive}
              onDisconnectSteam={disconnectSteam}
              onRetrySteam={retrySteam}
              onToggleNvidia={(enabled) => void toggleNvidia(enabled)}
              onChooseNvidiaFolder={() => void chooseNvidiaFolder()}
              onRedetectNvidia={() => void redetectNvidia()}
              onSelectNvidiaGoogleAccount={(accountId) => void selectNvidiaGoogleAccount(accountId)}
              onConnectNvidia={connectNvidia}
              onOpenNvidiaDrive={openNvidiaDrive}
              onDisconnectNvidia={disconnectNvidia}
              onRetryNvidia={retryNvidia}
            />
          {:else}
            <SettingsView
              {status}
              {autostart}
              {autostartBusy}
              {updateStatus}
              {updateChecking}
              {updateOpening}
              {updateDownloading}
              {updateDownloadProgress}
              {updateDownloadPercent}
              {downloadedUpdate}
              {openingUpdateFolder}
              {autoUpdateBusy}
              {steamLookupBusy}
              appVersion={APP_VERSION}
              onToggleAutostart={(enabled) => void toggleAutostart(enabled)}
              onToggleAutoUpdateCheck={(enabled) => void toggleAutoUpdateCheck(enabled)}
              onToggleSteamLookupOnline={(enabled) => void toggleSteamLookupOnline(enabled)}
              onCheckUpdates={() => void checkUpdates()}
              onDownloadUpdate={() => void downloadUpdate()}
              onOpenUpdateFolder={() => void openUpdateFolder()}
              onOpenRelease={() => void openUpdateRelease()}
              onOpenPrivacyPolicy={() => void openPrivacyPolicy()}
              onOpenLog={() => void openLog()}
              onQuit={() => void quitApp()}
              onRevokeAccount={(account) => askRevokeAccount(account)}
              onNavigateSources={() => navigate("sources")}
              onClearThumbnails={askClearThumbnails}
              onClearHistory={askClearHistory}
            />
          {/if}
        </div>
      {/if}
    </main>

    <footer class="statusbar">
      <div class="statusbar-left">
        <span class="dot {!status ? 'pending' : status.running ? '' : 'off'}"></span>
        <span>{!status ? "Connecting to background service" : status.running ? "Background service running" : "Background service stopped"}</span>
        <span class="statusbar-divider"></span>
        <span>Launch at login {autostart ? "enabled" : "disabled"}</span>
      </div>
      <div class="statusbar-right">
        <span class="version">v{APP_VERSION}</span>
        <button
          class="status-link"
          type="button"
          onclick={() => void checkUpdates()}
          disabled={updateChecking || updateDownloading || !status}
        >
          {#if updateChecking}<span class="spinner tiny"></span>{/if}
          {updateChecking ? "Checking…" : "Check for updates"}
        </button>
        <button class="status-link" type="button" onclick={() => void openLog()} disabled={!status}>
          Open log
        </button>
      </div>
    </footer>
  </div>
</div>

{#if configModal}
  <ConfigModal
    config={configModal.config}
    accounts={status?.accounts ?? []}
    oauthConfigured={status?.oauthConfigured ?? false}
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
      <span class="toast-icon"><Icon name={toastIcon(toast.kind)} size={16} /></span>
      <p>{toast.message}</p>
      <button class="toast-close" type="button" aria-label="Dismiss notification" onclick={() => dismissToast(toast.id)}>
        <Icon name="x" size={14} />
      </button>
    </div>
  {/each}
</div>
