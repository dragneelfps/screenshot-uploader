<script lang="ts">
  import type { AccountView, SteamView } from "./types";
  import { accountName, accountStorage } from "./account";
  import Icon from "./Icon.svelte";

  let {
    steam,
    accounts,
    oauthConfigured,
    pending,
    openingDrive,
    disabled,
    onToggle,
    onSelectAccount,
    onSelectGoogleAccount,
    onConnect,
    onOpenDrive,
    onDisconnect,
    onRetry,
  }: {
    steam: SteamView;
    accounts: AccountView[];
    oauthConfigured: boolean;
    pending: boolean;
    openingDrive: boolean;
    disabled: boolean;
    onToggle: (enabled: boolean) => void;
    onSelectAccount: (userId: string) => void;
    onSelectGoogleAccount: (accountId: string | null) => void;
    onConnect: () => void;
    onOpenDrive: () => void;
    onDisconnect: () => void;
    onRetry: () => void;
  } = $props();

  type Badge = { key: string; count: number; label: string; tone: string };

  let canEnable = $derived(steam.available && steam.accounts.length > 0);
  let active = $derived(steam.enabled && steam.configId !== null);
  let selected = $derived(steam.accounts.find((account) => account.id === steam.selectedUserId) ?? null);
  let state = $derived(stateFor(steam, selected !== null));
  let badges = $derived(queueBadges(steam.queue));
  let notice = $derived(noticeFor(steam));
  let blocked = $derived(disabled || pending);

  function stateFor(value: SteamView, hasSelected: boolean): { label: string; tone: string } {
    if (!value.available || value.accounts.length === 0) return { label: "Steam not available", tone: "paused" };
    if (!value.enabled) return { label: "Ready to enable", tone: "accent" };
    if (value.needsAccount || !hasSelected) return { label: "Choose a Steam account", tone: "warn" };
    if (!value.configId) return { label: "Screenshot folder unavailable", tone: "error" };
    if (!value.connected && !value.authReady) return { label: "Google Drive not connected", tone: "warn" };
    if (!value.authReady) return { label: "Authentication required", tone: "warn" };
    if (!value.watcherActive) {
      return {
        label: value.runtimeError ? "Steam watcher offline" : "Starting Steam watcher…",
        tone: value.runtimeError ? "error" : "warn",
      };
    }
    return { label: "Watching Steam screenshots", tone: "ok" };
  }

  function queueBadges(queue: SteamView["queue"]): Badge[] {
    const list: Badge[] = [];
    if (queue.uploading > 0) list.push({ key: "uploading", count: queue.uploading, label: "uploading", tone: "blue" });
    if (queue.queued > 0) list.push({ key: "queued", count: queue.queued, label: "queued", tone: "neutral" });
    if (queue.retryWait > 0) list.push({ key: "retry", count: queue.retryWait, label: "waiting to retry", tone: "amber" });
    if (queue.failed > 0) list.push({ key: "failed", count: queue.failed, label: "failed", tone: "red" });
    if (queue.uploaded > 0) list.push({ key: "uploaded", count: queue.uploaded, label: "uploaded", tone: "green" });
    return list;
  }

  function noticeFor(value: SteamView): { text: string; tone: "info" | "warning" | "error" } | null {
    if (!value.enabled) {
      if (!value.available || value.accounts.length === 0) {
        return {
          text: value.discoveryError ?? "Steam installation with screenshots was not found on this computer.",
          tone: "warning",
        };
      }
      return null;
    }
    if (value.needsAccount) {
      return {
        text: "Multiple Steam accounts were found. Choose the account whose screenshots should be uploaded.",
        tone: "info",
      };
    }
    if (!value.configId) {
      return {
        text: value.discoveryError ?? "The Steam screenshots folder is not available.",
        tone: "error",
      };
    }
    if (!value.connected && !value.authReady) {
      return {
        text: "Connect Google Drive once. Existing screenshots are queued and will upload after you connect.",
        tone: "info",
      };
    }
    if (!value.authReady) {
      return {
        text: value.runtimeError ?? "Google Drive authorization needs attention. Reconnect to resume Steam uploads.",
        tone: "warning",
      };
    }
    if (value.runtimeError) return { text: value.runtimeError, tone: "error" };
    if (value.queue.lastError) {
      return { text: value.queue.lastError, tone: value.queue.failed > 0 ? "error" : "warning" };
    }
    return null;
  }

  function accountLabel(account: SteamView["accounts"][number]): string {
    return account.personaName || account.accountName || `Steam user ${account.id}`;
  }

  function handleToggle(event: Event) {
    onToggle((event.currentTarget as HTMLInputElement).checked);
  }
</script>

<article class="steam-card config-card {steam.enabled ? 'enabled' : 'paused'}">
  <div class="steam-head">
    <div class="steam-title">
      <span class="steam-mark"><Icon name="gamepad" size={23} /></span>
      <div class="card-title-text">
        <div class="steam-heading-line">
          <h3>Steam Screenshots</h3>
          <span class="integration-pill">Automatic integration</span>
        </div>
        <p>Upload Steam game screenshots to Drive, organized by game name.</p>
      </div>
    </div>

    <label class="steam-toggle" title={!canEnable ? "Steam installation or account not found" : undefined}>
      <span class="steam-toggle-text">Enable Upload for Steam Screenshots</span>
      <input
        type="checkbox"
        checked={steam.enabled}
        disabled={blocked || !canEnable}
        aria-label="Enable Upload for Steam Screenshots"
        onchange={handleToggle}
      />
      <span class="switch-track"><span class="switch-thumb"></span></span>
    </label>
  </div>

  <div class="steam-account-row">
    <span class="steam-account">
      <span class="steam-account-label">Steam account</span>
      {#if selected}
        <strong>{steam.selectedAccountName}</strong>
        <span class="account-id">ID {steam.selectedUserId}</span>
        {#if selected.mostRecent}
          <span class="account-tag">Last used</span>
        {/if}
      {:else if steam.accounts.length > 0}
        <span class="muted">Not selected yet</span>
      {:else}
        <span class="muted">No account with screenshots found</span>
      {/if}
    </span>
    <span class="steam-auto-note">
      {#if steam.available}
        <span class="auto-dot"></span> Detected automatically
      {:else}
        <span class="auto-dot off"></span> Steam not detected
      {/if}
    </span>
  </div>

  <div class="path-grid steam-path-grid">
    <div class="path-row">
      <span class="path-label"><Icon name="folder" size={14} /> Local</span>
      <span class="path-value mono" title={steam.screenshotsPath ?? ""}>
        {steam.screenshotsPath ?? "Steam account not selected"}
      </span>
    </div>
    <div class="path-row">
      <span class="path-label"><Icon name="drive" size={14} /> Drive</span>
      <span class="path-value" title={`${steam.remoteRoot}/<Game Name> [AppID]/...`}>
        {steam.remoteRoot}/<span class="muted">&lt;Game Name&gt; [AppID]</span>/…
      </span>
    </div>
    <div class="path-row">
      <span class="path-label"><Icon name="drive" size={14} /> Account</span>
      <span class="path-value">
        {#if accounts.length > 0}
          <select
            class="account-select"
            aria-label="Google account for Steam screenshots"
            value={steam.account?.permissionId ?? ""}
            disabled={blocked}
            onchange={(event) => onSelectGoogleAccount((event.currentTarget as HTMLSelectElement).value || null)}
          >
            <option value="">Not selected</option>
            {#each accounts as account (account.permissionId)}
              <option value={account.permissionId}>{accountName(account)}</option>
            {/each}
          </select>
          {#if steam.account?.storageUsage != null}
            <span class="muted"> · {accountStorage(steam.account)}</span>
          {/if}
        {:else}
          <span class="muted">Not connected</span>
        {/if}
      </span>
    </div>
  </div>

  {#if steam.enabled && steam.needsAccount}
    <div class="account-chooser">
      <span class="account-chooser-label">Which Steam account should be used?</span>
      <div class="account-options">
        {#each steam.accounts as account (account.id)}
          <button
            type="button"
            class="account-option {account.id === steam.selectedUserId ? 'selected' : ''}"
            onclick={() => onSelectAccount(account.id)}
            disabled={blocked}
          >
            <span class="account-avatar">{accountLabel(account).slice(0, 1).toUpperCase()}</span>
            <span class="account-option-text">
              <strong>{accountLabel(account)}</strong>
              <small>ID {account.id}{account.mostRecent ? " · Last used" : ""}</small>
            </span>
            {#if account.id === steam.selectedUserId}<Icon name="check" size={16} />{/if}
          </button>
        {/each}
      </div>
    </div>
  {/if}

  {#if steam.enabled && active}
    <div class="card-status steam-status">
      <div class="status-line">
        <span class="state-badge {state.tone}"><span class="status-dot"></span>{state.label}</span>
        {#each badges as badge (badge.key)}
          <span class="queue-badge {badge.tone}"><b>{badge.count}</b> {badge.label}</span>
        {/each}
        {#if steam.queue.lastSuccess}
          <span class="last-upload">
            <Icon name="clock" size={13} /> Last upload
            {new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" }).format(new Date(steam.queue.lastSuccess))}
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

  {#if steam.enabled && active}
    <div class="card-actions">
      <div class="primary-actions">
        <button
          class="button {steam.connected || steam.authReady ? 'secondary' : 'primary'}"
          type="button"
          onclick={onConnect}
          disabled={blocked || !oauthConfigured}
          title={!oauthConfigured ? "This build has no Google OAuth client" : undefined}
        >
          <Icon name="link" size={16} />
          {steam.connected || steam.authReady ? "Reconnect" : "Connect Google Drive"}
        </button>
        {#if steam.connected || steam.authReady}
          <button
            class="button ghost"
            type="button"
            onclick={onOpenDrive}
            disabled={blocked || openingDrive || !oauthConfigured}
            title={!oauthConfigured ? "This build has no Google OAuth client" : "Open Steam Screenshots in Google Drive"}
          >
            {#if openingDrive}<span class="spinner small dark"></span>{:else}<Icon name="external" size={15} />{/if}
            Open in Google Drive
          </button>
          <button class="button ghost" type="button" onclick={onDisconnect} disabled={blocked}>Unbind</button>
        {/if}
        {#if steam.queue.failed > 0 || steam.queue.retryWait > 0 || steam.queue.canceled > 0}
          <button class="button ghost" type="button" onclick={onRetry} disabled={blocked}>
            {#if pending}<span class="spinner small dark"></span>{:else}<Icon name="refresh" size={15} />{/if}
            Retry queue
          </button>
        {/if}
      </div>
      <span class="steam-reuses">Adds to <code>{steam.remoteRoot}</code> without touching your other folders</span>
    </div>
  {/if}
</article>
