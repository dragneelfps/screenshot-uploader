<script lang="ts">
  import type { ConfigView } from "./types";
  import { accountName, accountSummary, accountStorage } from "./account";
  import Icon from "./Icon.svelte";

  let {
    view,
    pending,
    openingDrive,
    disabled,
    oauthConfigured,
    onToggle,
    onConnect,
    onOpenDrive,
    onRetry,
    onEdit,
    onRemove,
    onDisconnect,
  }: {
    view: ConfigView;
    pending: boolean;
    openingDrive: boolean;
    disabled: boolean;
    oauthConfigured: boolean;
    onToggle: (enabled: boolean) => void;
    onConnect: () => void;
    onOpenDrive: () => void;
    onRetry: () => void;
    onEdit: () => void;
    onRemove: () => void;
    onDisconnect: () => void;
  } = $props();

  type Badge = { key: string; count: number; label: string; tone: string };

  let state = $derived(stateFor(view));
  let notice = $derived(noticeFor(view));
  let badges = $derived(queueBadges(view));
  let isConnected = $derived(view.connected || view.authReady);
  let accountText = $derived(
    view.account
      ? accountSummary(view.account)
      : isConnected
        ? "Reconnect to identify account"
        : "Not connected",
  );

  function stateFor(configView: ConfigView): { label: string; tone: string } {
    if (!configView.config.enabled) return { label: "Paused", tone: "paused" };
    if (!configView.authReady && !configView.connected) return { label: "Not connected", tone: "warn" };
    if (!configView.authReady) return { label: "Authentication required", tone: "warn" };
    if (!configView.watcherActive) {
      return {
        label: configView.runtimeError ? "Watcher offline" : "Starting watcher…",
        tone: configView.runtimeError ? "error" : "warn",
      };
    }
    return { label: "Watching for images", tone: "ok" };
  }

  function queueBadges(configView: ConfigView): Badge[] {
    const q = configView.queue;
    const list: Badge[] = [];
    if (q.uploading > 0) list.push({ key: "uploading", count: q.uploading, label: "uploading", tone: "blue" });
    if (q.queued > 0) list.push({ key: "queued", count: q.queued, label: "queued", tone: "neutral" });
    if (q.retryWait > 0) list.push({ key: "retry", count: q.retryWait, label: "waiting to retry", tone: "amber" });
    if (q.failed > 0) list.push({ key: "failed", count: q.failed, label: "failed", tone: "red" });
    if (q.uploaded > 0) list.push({ key: "uploaded", count: q.uploaded, label: "uploaded", tone: "green" });
    return list;
  }

  function noticeFor(configView: ConfigView): { text: string; tone: "info" | "warning" | "error" } | null {
    if (!configView.config.enabled) return null;
    if (!configView.connected && !configView.authReady) {
      return { text: "Connect this folder to Google Drive to start uploading new images.", tone: "info" };
    }
    if (!configView.authReady) {
      return {
        text: configView.runtimeError ?? "Google Drive authorization needs attention. Reconnect this folder.",
        tone: "warning",
      };
    }
    if (configView.runtimeError) return { text: configView.runtimeError, tone: "error" };
    if (configView.queue.lastError) {
      return { text: configView.queue.lastError, tone: configView.queue.failed > 0 ? "error" : "warning" };
    }
    return null;
  }

  function formatWhen(iso: string | null): string {
    if (!iso) return "";
    const date = new Date(iso);
    if (Number.isNaN(date.getTime())) return "";
    return new Intl.DateTimeFormat(undefined, {
      day: "numeric",
      month: "short",
      hour: "2-digit",
      minute: "2-digit",
    }).format(date);
  }
</script>

<article class="config-card {view.config.enabled ? '' : 'paused'}">
  <div class="card-head">
    <div class="card-title">
      <span class="folder-tile"><Icon name="folder" size={21} /></span>
      <div class="card-title-text">
        <h3>{view.config.name}</h3>
        <div class="destination">
          <span class="provider-pill"><Icon name="drive" size={13} /> Google Drive</span>
          <span class="destination-arrow">→</span>
          <span class="destination-path">{view.config.remoteRoot}</span>
        </div>
      </div>
    </div>
    <div class="card-controls">
      <span class="switch-label">{view.config.enabled ? "Enabled" : "Paused"}</span>
      <label class="switch" title={view.config.enabled ? "Pause this folder" : "Enable this folder"}>
        <input
          type="checkbox"
          checked={view.config.enabled}
          disabled={disabled}
          aria-label={`Enable ${view.config.name}`}
          onchange={(event) => onToggle((event.currentTarget as HTMLInputElement).checked)}
        />
        <span class="switch-track"><span class="switch-thumb"></span></span>
      </label>
    </div>
  </div>

  <div class="path-grid">
    <div class="path-row">
      <span class="path-label"><Icon name="folder" size={14} /> Local</span>
      <span class="path-value mono" title={view.config.localRoot}>{view.config.localRoot}</span>
    </div>
    <div class="path-row">
      <span class="path-label"><Icon name="drive" size={14} /> Drive</span>
      <span class="path-value" title={view.config.remoteRoot}>{view.config.remoteRoot}</span>
    </div>
    <div class="path-row">
      <span class="path-label"><Icon name="drive" size={14} /> Account</span>
      <span class="path-value" title={accountText}>{accountText}</span>
    </div>
  </div>

  <div class="card-status">
    <div class="status-line">
      <span class="state-badge {state.tone}"><span class="status-dot"></span>{state.label}</span>
      {#each badges as badge (badge.key)}
        <span class="queue-badge {badge.tone}"><b>{badge.count}</b> {badge.label}</span>
      {/each}
      {#if view.queue.lastSuccess}
        <span class="last-upload"><Icon name="clock" size={13} /> Last upload {formatWhen(view.queue.lastSuccess)}</span>
      {/if}
    </div>
    {#if notice}
      <div class="notice {notice.tone}" role="status">
        <Icon name={notice.tone === "info" ? "info" : "alert"} size={16} />
        <span>{notice.text}</span>
      </div>
    {/if}
  </div>

  <div class="card-actions">
    <div class="primary-actions">
      <button
        class="button {isConnected ? 'secondary' : 'primary'}"
        type="button"
        onclick={onConnect}
        disabled={disabled || !oauthConfigured}
        title={!oauthConfigured ? "This build has no Google OAuth client" : undefined}
      >
        <Icon name="link" size={16} />
        {isConnected ? "Reconnect" : "Connect Google Drive"}
      </button>
      {#if isConnected}
        <button
          class="button ghost"
          type="button"
          onclick={onOpenDrive}
          disabled={disabled || openingDrive || !oauthConfigured}
          title={!oauthConfigured ? "This build has no Google OAuth client" : "Open the destination folder in Google Drive"}
        >
          {#if openingDrive}<span class="spinner small dark"></span>{:else}<Icon name="external" size={15} />{/if}
          Open in Google Drive
        </button>
        <button class="button ghost" type="button" onclick={onDisconnect} disabled={disabled}>Unbind</button>
      {/if}
      {#if view.queue.failed > 0 || view.queue.retryWait > 0 || view.queue.canceled > 0}
        <button class="button ghost" type="button" onclick={onRetry} disabled={disabled}>
          {#if pending}<span class="spinner small dark"></span>{:else}<Icon name="refresh" size={15} />{/if}
          Retry queue
        </button>
      {/if}
    </div>
    <div class="secondary-actions">
      <button class="button ghost subtle" type="button" onclick={onEdit} disabled={disabled}>
        <Icon name="edit" size={15} /> Edit
      </button>
      <button class="button ghost subtle" type="button" onclick={onRemove} disabled={disabled}>
        <Icon name="trash" size={15} /> Remove
      </button>
    </div>
  </div>
</article>
