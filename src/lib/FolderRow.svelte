<script lang="ts">
  import type { ConfigView } from "./types";
  import { accountSummary } from "./account";
  import Icon from "./Icon.svelte";
  import { fullDateTime } from "./ui";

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

  type StateTone = "ok" | "warn" | "error" | "paused";
  type Badge = { key: string; count: number; label: string; tone: string };

  let expanded = $state(false);
  let isConnected = $derived(view.connected || view.authReady);
  let accountText = $derived(
    view.account ? accountSummary(view.account) : isConnected ? "Connected · existing Google sign-in" : "Not connected",
  );
  let configState = $derived(stateFor(view));
  let notice = $derived(noticeFor(view));
  let badges = $derived(queueBadges(view));
  let hasIssue = $derived(
    view.config.enabled && (!view.authReady || Boolean(view.runtimeError) || view.queue.failed > 0),
  );
  let iconTone = $derived(!view.config.enabled ? "off" : hasIssue ? "warn" : "cyan");
  let activityText = $derived.by(() => {
    const q = view.queue;
    const pendingCount = q.uploading + q.queued + q.retryWait;
    if (pendingCount > 0) return `${pendingCount} in queue`;
    if (q.failed > 0) return `${q.failed} failed`;
    if (q.uploaded > 0) return `${q.uploaded} uploaded`;
    return view.config.enabled ? "No uploads yet" : "Paused";
  });
  let canRetry = $derived(view.queue.failed > 0 || view.queue.retryWait > 0 || view.queue.canceled > 0);

  function stateFor(configView: ConfigView): { label: string; tone: StateTone } {
    if (!configView.config.enabled) return { label: "Paused", tone: "paused" };
    if (!configView.authReady && !configView.connected) return { label: "Not connected", tone: "warn" };
    if (!configView.authReady) return { label: "Auth required", tone: "warn" };
    if (!configView.watcherActive) {
      return {
        label: configView.runtimeError ? "Watcher offline" : "Starting…",
        tone: configView.runtimeError ? "error" : "warn",
      };
    }
    return { label: "Watching", tone: "ok" };
  }

  function queueBadges(configView: ConfigView): Badge[] {
    const q = configView.queue;
    const list: Badge[] = [];
    if (q.uploading > 0) list.push({ key: "uploading", count: q.uploading, label: "uploading", tone: "blue" });
    if (q.queued > 0) list.push({ key: "queued", count: q.queued, label: "queued", tone: "neutral" });
    if (q.retryWait > 0) list.push({ key: "retry", count: q.retryWait, label: "retrying", tone: "amber" });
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

  function handleToggle(event: Event) {
    onToggle((event.currentTarget as HTMLInputElement).checked);
  }
</script>

<article class="folder-item {view.config.enabled ? '' : 'paused'} {expanded ? 'expanded' : ''}">
  <div class="folder-row">
    <label
      class="switch"
      title={view.config.enabled ? `Pause ${view.config.name}` : `Enable ${view.config.name}`}
    >
      <input
        type="checkbox"
        checked={view.config.enabled}
        disabled={disabled}
        aria-label={`Enable ${view.config.name}`}
        onchange={handleToggle}
      />
      <span class="switch-track"><span class="switch-thumb"></span></span>
    </label>

    <span class="source-icon {iconTone}"><Icon name="folder" size={16} /></span>

    <div class="folder-main">
      <strong title={view.config.name}>{view.config.name}</strong>
      <span title={view.config.localRoot}>{view.config.localRoot}</span>
    </div>

    <div class="folder-destination">
      <span>Drive destination</span>
      <strong title={view.config.remoteRoot}>{view.config.remoteRoot}</strong>
    </div>

    <div class="folder-activity" title={activityText}>{activityText}</div>

    <span class="status-chip {configState.tone}" title={configState.label}>
      <span class="status-dot"></span><span class="status-label">{configState.label}</span>
    </span>

    <button
      class="icon-button more-btn"
      type="button"
      aria-label={expanded ? `Close details for ${view.config.name}` : `Manage ${view.config.name}`}
      aria-expanded={expanded}
      aria-controls={`folder-details-${view.config.id}`}
      title={expanded ? "Close details" : "Manage folder"}
      onclick={() => (expanded = !expanded)}
    >
      <Icon name={expanded ? "x" : "more"} size={16} />
    </button>
  </div>

  {#if expanded}
    <div class="folder-details" id={`folder-details-${view.config.id}`}>
      <div class="detail-grid">
        <div class="detail-row">
          <span class="detail-label">Local folder</span>
          <code class="detail-path" title={view.config.localRoot}>{view.config.localRoot}</code>
          <span class="detail-sub">Subfolders included</span>
        </div>
        <div class="detail-row">
          <span class="detail-label">Drive destination</span>
          <span class="detail-text">{view.config.remoteRoot}</span>
          <span class="detail-sub">{view.config.includeExtensions.length} image formats</span>
        </div>
        <div class="detail-row">
          <span class="detail-label">Google account</span>
          <span class="detail-text">{accountText}</span>
        </div>
        <div class="detail-row">
          <span class="detail-label">Last upload</span>
          <span class="detail-text">
            {view.queue.lastSuccess ? fullDateTime(view.queue.lastSuccess) : "No uploads yet"}
          </span>
        </div>
      </div>

      {#if notice}
        <div class="notice {notice.tone}" role="status">
          <Icon name={notice.tone === "info" ? "info" : "alert"} size={15} />
          <span>{notice.text}</span>
        </div>
      {/if}

      {#if badges.length > 0}
        <div class="detail-status">
          {#each badges as badge (badge.key)}
            <span class="queue-badge {badge.tone}"><b>{badge.count}</b> {badge.label}</span>
          {/each}
        </div>
      {/if}

      <div class="folder-actions">
        <div class="primary-actions">
          <button
            class="button {isConnected ? 'secondary' : 'primary'} small"
            type="button"
            onclick={onConnect}
            disabled={disabled || !oauthConfigured}
            title={!oauthConfigured ? "This build has no Google OAuth client" : undefined}
          >
            <Icon name="link" size={15} />
            {isConnected ? "Reconnect" : "Connect Google Drive"}
          </button>
          {#if isConnected}
            <button
              class="button ghost small"
              type="button"
              onclick={onOpenDrive}
              disabled={disabled || openingDrive || !oauthConfigured}
              title={!oauthConfigured ? "This build has no Google OAuth client" : "Open the destination folder in Google Drive"}
            >
              {#if openingDrive}
                <span class="spinner small"></span> Opening…
              {:else}
                <Icon name="external" size={14} /> Open in Google Drive
              {/if}
            </button>
          {/if}
          {#if canRetry}
            <button class="button ghost small" type="button" onclick={onRetry} disabled={disabled}>
              {#if pending}
                <span class="spinner small"></span> Retrying…
              {:else}
                <Icon name="refresh" size={14} /> Retry queue
              {/if}
            </button>
          {/if}
        </div>
        <div class="secondary-actions">
          <button class="button ghost small" type="button" onclick={onEdit} disabled={disabled}>
            <Icon name="edit" size={14} /> Edit
          </button>
          {#if isConnected}
            <button class="button ghost small" type="button" onclick={onDisconnect} disabled={disabled}>
              Unbind
            </button>
          {/if}
          <button class="button ghost small quiet-danger" type="button" onclick={onRemove} disabled={disabled}>
            <Icon name="trash" size={14} /> Remove
          </button>
        </div>
      </div>
    </div>
  {/if}
</article>
