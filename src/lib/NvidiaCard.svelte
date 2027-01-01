<script lang="ts">
  import type { AccountView, NvidiaView } from "./types";
  import { accountName, accountStorage } from "./account";
  import Icon from "./Icon.svelte";

  let {
    nvidia,
    accounts,
    oauthConfigured,
    pending,
    openingDrive,
    disabled,
    onToggle,
    onChooseFolder,
    onRedetect,
    onSelectGoogleAccount,
    onConnect,
    onOpenDrive,
    onDisconnect,
    onRetry,
  }: {
    nvidia: NvidiaView;
    accounts: AccountView[];
    oauthConfigured: boolean;
    pending: boolean;
    openingDrive: boolean;
    disabled: boolean;
    onToggle: (enabled: boolean) => void;
    onChooseFolder: () => void;
    onRedetect: () => void;
    onSelectGoogleAccount: (accountId: string | null) => void;
    onConnect: () => void;
    onOpenDrive: () => void;
    onDisconnect: () => void;
    onRetry: () => void;
  } = $props();

  type Badge = { key: string; count: number; label: string; tone: string };

  let canEnable = $derived(nvidia.available);
  let active = $derived(nvidia.enabled && nvidia.configId !== null);
  let state = $derived(stateFor(nvidia));
  let badges = $derived(queueBadges(nvidia.queue));
  let notice = $derived(noticeFor(nvidia));
  let blocked = $derived(disabled || pending);

  function stateFor(value: NvidiaView): { label: string; tone: string } {
    if (!value.available) return { label: "NVIDIA gallery not found", tone: "warn" };
    if (!value.enabled) return { label: "Ready to enable", tone: "accent" };
    if (!value.configId) return { label: "Gallery folder unavailable", tone: "error" };
    if (!value.connected && !value.authReady) return { label: "Google Drive not connected", tone: "warn" };
    if (!value.authReady) return { label: "Authentication required", tone: "warn" };
    if (!value.watcherActive) {
      return {
        label: value.runtimeError ? "NVIDIA watcher offline" : "Starting NVIDIA watcher…",
        tone: value.runtimeError ? "error" : "warn",
      };
    }
    return { label: "Watching NVIDIA screenshots", tone: "ok" };
  }

  function queueBadges(queue: NvidiaView["queue"]): Badge[] {
    const list: Badge[] = [];
    if (queue.uploading > 0) list.push({ key: "uploading", count: queue.uploading, label: "uploading", tone: "blue" });
    if (queue.queued > 0) list.push({ key: "queued", count: queue.queued, label: "queued", tone: "neutral" });
    if (queue.retryWait > 0) list.push({ key: "retry", count: queue.retryWait, label: "waiting to retry", tone: "amber" });
    if (queue.failed > 0) list.push({ key: "failed", count: queue.failed, label: "failed", tone: "red" });
    if (queue.uploaded > 0) list.push({ key: "uploaded", count: queue.uploaded, label: "uploaded", tone: "green" });
    return list;
  }

  function noticeFor(value: NvidiaView): { text: string; tone: "info" | "warning" | "error" } | null {
    if (!value.available) {
      return {
        text:
          value.discoveryError ??
          "NVIDIA gallery folder was not found. Choose the folder where NVIDIA saves screenshots.",
        tone: value.manualRoot ? "error" : "warning",
      };
    }
    if (!value.enabled) return null;
    if (!value.configId) {
      return {
        text: value.discoveryError ?? "The NVIDIA gallery folder is not available.",
        tone: "error",
      };
    }
    if (!value.connected && !value.authReady) {
      return {
        text: "Connect Google Drive once. Existing NVIDIA screenshots are queued and will upload after you connect.",
        tone: "info",
      };
    }
    if (!value.authReady) {
      return {
        text: value.runtimeError ?? "Google Drive authorization needs attention. Reconnect to resume NVIDIA uploads.",
        tone: "warning",
      };
    }
    if (value.runtimeError) return { text: value.runtimeError, tone: "error" };
    if (value.queue.lastError) {
      return { text: value.queue.lastError, tone: value.queue.failed > 0 ? "error" : "warning" };
    }
    return null;
  }

  function handleToggle(event: Event) {
    onToggle((event.currentTarget as HTMLInputElement).checked);
  }
</script>

<article class="steam-card nvidia-card config-card {nvidia.enabled ? 'enabled' : 'paused'}">
  <div class="steam-head">
    <div class="steam-title">
      <span class="steam-mark nvidia-mark"><Icon name="camera" size={23} /></span>
      <div class="card-title-text">
        <div class="steam-heading-line">
          <h3>NVIDIA Screenshots</h3>
          <span class="integration-pill">Automatic integration</span>
        </div>
        <p>Upload NVIDIA App screenshots to Drive, organized by game or capture profile.</p>
      </div>
    </div>

    <label class="steam-toggle" title={!canEnable ? "NVIDIA gallery folder not found" : undefined}>
      <span class="steam-toggle-text">Enable Upload for NVIDIA Screenshots</span>
      <input
        type="checkbox"
        checked={nvidia.enabled}
        disabled={blocked || !canEnable}
        aria-label="Enable Upload for NVIDIA Screenshots"
        onchange={handleToggle}
      />
      <span class="switch-track"><span class="switch-thumb"></span></span>
    </label>
  </div>

  <div class="steam-account-row nvidia-folder-row">
    <span class="steam-account">
      <span class="steam-account-label">Gallery folder</span>
      {#if nvidia.galleryRoot}
        <strong class="nvidia-folder-path" title={nvidia.galleryRoot}>{nvidia.galleryRoot}</strong>
        {#if nvidia.gallerySource === "manual"}
          <span class="account-id">Manual folder</span>
        {:else}
          <span class="account-tag">Detected from NVIDIA</span>
        {/if}
      {:else}
        <span class="muted">Not found yet</span>
      {/if}
    </span>
    <span class="folder-actions">
      <button class="button ghost subtle" type="button" onclick={onChooseFolder} disabled={blocked}>
        <Icon name="folder" size={14} /> Choose NVIDIA folder
      </button>
      {#if nvidia.manualRoot}
        <button class="button ghost subtle" type="button" onclick={onRedetect} disabled={blocked}>
          <Icon name="refresh" size={14} /> Re-detect
        </button>
      {/if}
    </span>
  </div>

  <div class="path-grid steam-path-grid">
    <div class="path-row">
      <span class="path-label"><Icon name="folder" size={14} /> Local</span>
      <span class="path-value mono" title={nvidia.galleryRoot ?? ""}>
        {nvidia.galleryRoot ?? "NVIDIA gallery folder not found"}
      </span>
    </div>
    <div class="path-row">
      <span class="path-label"><Icon name="drive" size={14} /> Drive</span>
      <span class="path-value" title={`${nvidia.remoteRoot}/<Game or Profile Name>/...`}>
        {nvidia.remoteRoot}/<span class="muted">&lt;Game or Profile Name&gt;</span>/…
      </span>
    </div>
    <div class="path-row">
      <span class="path-label"><Icon name="drive" size={14} /> Account</span>
      <span class="path-value">
        {#if accounts.length > 0}
          <select
            class="account-select"
            aria-label="Google account for NVIDIA screenshots"
            value={nvidia.account?.permissionId ?? ""}
            disabled={blocked}
            onchange={(event) => onSelectGoogleAccount((event.currentTarget as HTMLSelectElement).value || null)}
          >
            <option value="">Not selected</option>
            {#each accounts as account (account.permissionId)}
              <option value={account.permissionId}>{accountName(account)}</option>
            {/each}
          </select>
          {#if nvidia.account?.storageUsage != null}
            <span class="muted"> · {accountStorage(nvidia.account)}</span>
          {/if}
        {:else}
          <span class="muted">Not connected</span>
        {/if}
      </span>
    </div>
  </div>

  {#if nvidia.enabled && active}
    <div class="card-status steam-status">
      <div class="status-line">
        <span class="state-badge {state.tone}"><span class="status-dot"></span>{state.label}</span>
        {#each badges as badge (badge.key)}
          <span class="queue-badge {badge.tone}"><b>{badge.count}</b> {badge.label}</span>
        {/each}
        {#if nvidia.queue.lastSuccess}
          <span class="last-upload">
            <Icon name="clock" size={13} /> Last upload
            {new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" }).format(new Date(nvidia.queue.lastSuccess))}
          </span>
        {/if}
      </div>
    </div>
  {/if}

  {#if notice}
    <div class="notice {notice.tone}" role="status">
      <Icon name={notice.tone === "info" ? "info" : "alert"} size={16} />
      <span>{notice.text}</span>
    </div>
  {/if}

  {#if nvidia.enabled && active}
    <div class="card-actions">
      <div class="primary-actions">
        <button
          class="button {nvidia.connected || nvidia.authReady ? 'secondary' : 'primary'}"
          type="button"
          onclick={onConnect}
          disabled={blocked || !oauthConfigured}
          title={!oauthConfigured ? "This build has no Google OAuth client" : undefined}
        >
          <Icon name="link" size={16} />
          {nvidia.connected || nvidia.authReady ? "Reconnect" : "Connect Google Drive"}
        </button>
        {#if nvidia.connected || nvidia.authReady}
          <button
            class="button ghost"
            type="button"
            onclick={onOpenDrive}
            disabled={blocked || openingDrive || !oauthConfigured}
            title={!oauthConfigured ? "This build has no Google OAuth client" : "Open NVIDIA Screenshots in Google Drive"}
          >
            {#if openingDrive}<span class="spinner small dark"></span>{:else}<Icon name="external" size={15} />{/if}
            Open in Google Drive
          </button>
          <button class="button ghost" type="button" onclick={onDisconnect} disabled={blocked}>Unbind</button>
        {/if}
        {#if nvidia.queue.failed > 0 || nvidia.queue.retryWait > 0 || nvidia.queue.canceled > 0}
          <button class="button ghost" type="button" onclick={onRetry} disabled={blocked}>
            {#if pending}<span class="spinner small dark"></span>{:else}<Icon name="refresh" size={15} />{/if}
            Retry queue
          </button>
        {/if}
      </div>
      <span class="steam-reuses">Adds to <code>{nvidia.remoteRoot}</code> without touching your other folders</span>
    </div>
  {/if}
</article>
