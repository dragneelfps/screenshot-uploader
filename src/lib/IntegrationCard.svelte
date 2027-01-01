<script lang="ts">
  import type { AccountView, NvidiaView, SteamAccount, SteamView } from "./types";
  import { accountName, accountStorage } from "./account";
  import Icon from "./Icon.svelte";

  let {
    kind,
    value,
    accounts,
    oauthConfigured,
    pending,
    openingDrive,
    disabled,
    onToggle,
    onConnect,
    onOpenDrive,
    onDisconnect,
    onRetry,
    onSelectSteamUser = undefined,
    onSelectSteamGoogleAccount = undefined,
    onChooseNvidiaFolder = undefined,
    onRedetectNvidia = undefined,
    onSelectNvidiaGoogleAccount = undefined,
  }: {
    kind: "steam" | "nvidia";
    value: SteamView | NvidiaView;
    accounts: AccountView[];
    oauthConfigured: boolean;
    pending: boolean;
    openingDrive: boolean;
    disabled: boolean;
    onToggle: (enabled: boolean) => void;
    onConnect: () => void;
    onOpenDrive: () => void;
    onDisconnect: () => void;
    onRetry: () => void;
    onSelectSteamUser?: ((userId: string) => void) | undefined;
    onSelectSteamGoogleAccount?: ((accountId: string | null) => void) | undefined;
    onChooseNvidiaFolder?: (() => void) | undefined;
    onRedetectNvidia?: (() => void) | undefined;
    onSelectNvidiaGoogleAccount?: ((accountId: string | null) => void) | undefined;
  } = $props();

  type StateTone = "ok" | "paused" | "warn" | "error" | "accent";
  type NoticeTone = "info" | "warning" | "error";

  let expanded = $state(false);

  let steam = $derived(kind === "steam" ? (value as SteamView) : null);
  let nvidia = $derived(kind === "nvidia" ? (value as NvidiaView) : null);
  let blocked = $derived(disabled || pending);
  let canEnable = $derived(
    kind === "steam"
      ? Boolean(steam?.available && (steam?.accounts.length ?? 0) > 0)
      : Boolean(nvidia?.available),
  );

  let title = $derived(kind === "steam" ? "Steam Screenshots" : "NVIDIA Screenshots");
  let subtitle = $derived(
    kind === "steam" ? "Organized automatically by game" : "Organized by game or capture profile",
  );
  let drivePattern = $derived(
    kind === "steam" ? `${value.remoteRoot} / <Game Name>` : `${value.remoteRoot} / <Game or Profile>`,
  );
  let connected = $derived(value.connected || value.authReady);
  let active = $derived(value.enabled && value.configId !== null);
  let selectedSteam = $derived(
    steam ? (steam.accounts.find((account) => account.id === steam?.selectedUserId) ?? null) : null,
  );

  let meta = $derived.by(() => {
    if (kind === "steam" && steam) {
      if (!steam.available) return "Not detected on this computer";
      if (steam.selectedAccountName) return `${steam.selectedAccountName} · Detected automatically`;
      if (steam.accounts.length > 0) return "Choose which Steam account to use";
      return "No account with screenshots found";
    }
    if (nvidia) {
      if (!nvidia.available) return "Gallery folder was not found";
      return nvidia.gallerySource === "manual" ? "Using a manual folder" : "Detected automatically";
    }
    return "";
  });

  let statusState = $derived.by((): { label: string; tone: StateTone } => {
    if (kind === "steam" && steam) {
      if (!steam.available || steam.accounts.length === 0) return { label: "Unavailable", tone: "paused" };
      if (!steam.enabled) return { label: "Paused", tone: "paused" };
      if (steam.needsAccount || !steam.selectedUserId || !selectedSteam) {
        return { label: "Needs account", tone: "warn" };
      }
      if (!steam.configId) return { label: "Folder unavailable", tone: "error" };
      if (!steam.connected && !steam.authReady) return { label: "Not connected", tone: "warn" };
      if (!steam.authReady) return { label: "Auth required", tone: "warn" };
      if (!steam.watcherActive) {
        return {
          label: steam.runtimeError ? "Watcher offline" : "Starting…",
          tone: steam.runtimeError ? "error" : "warn",
        };
      }
      return { label: "Watching", tone: "ok" };
    }
    if (nvidia) {
      if (!nvidia.available) return { label: "Gallery not found", tone: "warn" };
      if (!nvidia.enabled) return { label: "Paused", tone: "paused" };
      if (!nvidia.configId) return { label: "Folder unavailable", tone: "error" };
      if (!nvidia.connected && !nvidia.authReady) return { label: "Not connected", tone: "warn" };
      if (!nvidia.authReady) return { label: "Auth required", tone: "warn" };
      if (!nvidia.watcherActive) {
        return {
          label: nvidia.runtimeError ? "Watcher offline" : "Starting…",
          tone: nvidia.runtimeError ? "error" : "warn",
        };
      }
      return { label: "Watching", tone: "ok" };
    }
    return { label: "Paused", tone: "paused" };
  });

  let notice = $derived.by((): { text: string; tone: NoticeTone } | null => {
    if (kind === "steam" && steam) {
      if (!steam.enabled) {
        if (!steam.available || steam.accounts.length === 0) {
          return {
            text: steam.discoveryError ?? "Steam installation with screenshots was not found on this computer.",
            tone: "warning",
          };
        }
        return null;
      }
      if (steam.needsAccount) {
        return {
          text: "Choose the Steam account whose screenshots should be uploaded.",
          tone: "info",
        };
      }
      if (!steam.configId) {
        return {
          text: steam.discoveryError ?? "The Steam screenshots folder is not available.",
          tone: "error",
        };
      }
      if (!steam.connected && !steam.authReady) {
        return {
          text: "Connect Google Drive once. Existing screenshots are queued and upload after you connect.",
          tone: "info",
        };
      }
      if (!steam.authReady) {
        return {
          text: steam.runtimeError ?? "Google Drive authorization needs attention. Reconnect to resume Steam uploads.",
          tone: "warning",
        };
      }
      if (steam.runtimeError) return { text: steam.runtimeError, tone: "error" };
      if (steam.queue.lastError) {
        return { text: steam.queue.lastError, tone: steam.queue.failed > 0 ? "error" : "warning" };
      }
      return null;
    }
    if (nvidia) {
      if (!nvidia.available) {
        return {
          text:
            nvidia.discoveryError ??
            "NVIDIA gallery folder was not found. Choose the folder where NVIDIA saves screenshots.",
          tone: nvidia.manualRoot ? "error" : "warning",
        };
      }
      if (!nvidia.enabled) return null;
      if (!nvidia.configId) {
        return {
          text: nvidia.discoveryError ?? "The NVIDIA gallery folder is not available.",
          tone: "error",
        };
      }
      if (!nvidia.connected && !nvidia.authReady) {
        return {
          text: "Connect Google Drive once. Existing NVIDIA screenshots are queued and upload after you connect.",
          tone: "info",
        };
      }
      if (!nvidia.authReady) {
        return {
          text: nvidia.runtimeError ?? "Google Drive authorization needs attention. Reconnect to resume NVIDIA uploads.",
          tone: "warning",
        };
      }
      if (nvidia.runtimeError) return { text: nvidia.runtimeError, tone: "error" };
      if (nvidia.queue.lastError) {
        return { text: nvidia.queue.lastError, tone: nvidia.queue.failed > 0 ? "error" : "warning" };
      }
      return null;
    }
    return null;
  });

  let badges = $derived.by(() => {
    const q = value.queue;
    const list: { key: string; count: number; label: string; tone: string }[] = [];
    if (q.uploading > 0) list.push({ key: "uploading", count: q.uploading, label: "uploading", tone: "blue" });
    if (q.queued > 0) list.push({ key: "queued", count: q.queued, label: "queued", tone: "neutral" });
    if (q.retryWait > 0) list.push({ key: "retry", count: q.retryWait, label: "retrying", tone: "amber" });
    if (q.failed > 0) list.push({ key: "failed", count: q.failed, label: "failed", tone: "red" });
    if (q.uploaded > 0) list.push({ key: "uploaded", count: q.uploaded, label: "uploaded", tone: "green" });
    return list;
  });

  let footerCount = $derived(
    value.queue.uploaded > 0
      ? `${value.queue.uploaded} uploaded`
      : active && value.watcherActive
        ? "Ready to upload"
        : "No uploads yet",
  );
  let canRetry = $derived(
    value.queue.failed > 0 || value.queue.retryWait > 0 || value.queue.canceled > 0,
  );

  function accountLabel(account: SteamAccount): string {
    return account.personaName || account.accountName || `Steam user ${account.id}`;
  }

  function toggleTitle(): string | undefined {
    if (!canEnable) {
      return kind === "steam"
        ? "Steam installation or account not found"
        : "NVIDIA gallery folder not found";
    }
    return value.enabled ? `Pause ${title}` : `Enable ${title}`;
  }

  function handleToggle(event: Event) {
    onToggle((event.currentTarget as HTMLInputElement).checked);
  }

  function chooseGoogleAccount(accountId: string | null) {
    if (kind === "steam") onSelectSteamGoogleAccount?.(accountId);
    else onSelectNvidiaGoogleAccount?.(accountId);
  }
</script>

<article class="integration-card {kind} {expanded ? 'expanded' : ''} {value.enabled ? '' : 'paused'}" aria-label={title}>
  <div class="integration-top">
    <span class="integration-icon {kind}"><Icon name={kind === "steam" ? "gamepad" : "camera"} size={21} /></span>
    <div class="integration-name">
      <strong>{title}</strong>
      <span>{subtitle}</span>
    </div>
    <label class="switch" title={toggleTitle()}>
      <input
        type="checkbox"
        checked={value.enabled}
        disabled={blocked || !canEnable}
        aria-label={`Enable uploads for ${title}`}
        onchange={handleToggle}
      />
      <span class="switch-track"><span class="switch-thumb"></span></span>
    </label>
  </div>

  <div class="integration-status">
    <span class="status-chip {statusState.tone}"><span class="status-dot"></span>{statusState.label}</span>
    <span class="detected" title={meta}>{meta}</span>
  </div>

  {#if notice}
    <div class="notice {notice.tone}" role="status">
      <Icon name={notice.tone === "info" ? "info" : "alert"} size={15} />
      <span>{notice.text}</span>
    </div>
  {/if}

  <div class="destination-box">
    <div class="destination-label">Drive destination</div>
    <div class="destination-value">
      <Icon name="drive" size={13} />
      <span title={drivePattern}>{drivePattern}</span>
    </div>
  </div>

  <div class="integration-footer">
    <span>{footerCount}</span>
    <button
      class="text-link manage-toggle"
      type="button"
      aria-expanded={expanded}
      aria-controls={`integration-details-${kind}`}
      onclick={() => (expanded = !expanded)}
    >
      {expanded ? "Close" : "Manage"}
      <span class="chevron-wrap {expanded ? 'open' : ''}"><Icon name="chevron" size={13} /></span>
    </button>
  </div>

  {#if expanded}
    <div class="integration-details" id={`integration-details-${kind}`}>
      {#if steam}
        <div class="detail-grid">
          <div class="detail-row">
            <span class="detail-label">Steam account</span>
            {#if steam.accounts.length > 0}
              <div class="select-inline">
                <select
                  class="field-select"
                  aria-label="Steam account"
                  value={selectedSteam ? (steam.selectedUserId ?? "") : ""}
                  disabled={blocked}
                  onchange={(event) => {
                    const userId = (event.currentTarget as HTMLSelectElement).value;
                    if (userId) onSelectSteamUser?.(userId);
                  }}
                >
                  {#if !selectedSteam}
                    <option value="" disabled>Choose a Steam account</option>
                  {/if}
                  {#each steam.accounts as account (account.id)}
                    <option value={account.id}>
                      {accountLabel(account)} — ID {account.id}{account.mostRecent ? " · Last used" : ""}
                    </option>
                  {/each}
                </select>
                <Icon name="chevron" size={14} />
              </div>
              {#if selectedSteam?.mostRecent}
                <span class="detail-sub">Last used by Steam</span>
              {/if}
            {:else}
              <span class="detail-empty">No Steam account with screenshots found</span>
            {/if}
          </div>

          <div class="detail-row">
            <span class="detail-label">Local folder</span>
            <code class="detail-path" title={steam.screenshotsPath ?? ""}>
              {steam.screenshotsPath ?? "Steam account not selected"}
            </code>
            <span class="detail-sub">{steam.available ? "Detected automatically" : "Steam not detected"}</span>
          </div>
        </div>
      {/if}

      {#if nvidia}
        <div class="detail-grid">
          <div class="detail-row">
            <span class="detail-label">Gallery folder</span>
            <code class="detail-path" title={nvidia.galleryRoot ?? ""}>
              {nvidia.galleryRoot ?? "NVIDIA gallery folder not found"}
            </code>
            <div class="inline-actions">
              <button class="button secondary small" type="button" onclick={onChooseNvidiaFolder} disabled={blocked}>
                <Icon name="folder" size={14} /> Choose folder
              </button>
              {#if nvidia.manualRoot}
                <button class="button ghost small" type="button" onclick={onRedetectNvidia} disabled={blocked}>
                  <Icon name="refresh" size={14} /> Re-detect
                </button>
              {/if}
            </div>
            {#if nvidia.gallerySource === "manual"}
              <span class="detail-sub">Using a manually selected folder</span>
            {:else if nvidia.available}
              <span class="detail-sub">Detected automatically from NVIDIA</span>
            {/if}
          </div>
        </div>
      {/if}

      <div class="detail-grid single">
        <div class="detail-row">
          <span class="detail-label">Google account</span>
          {#if accounts.length > 0}
            <div class="select-inline">
              <select
                class="field-select"
                aria-label={`Google account for ${title}`}
                value={value.account?.permissionId ?? ""}
                disabled={blocked}
                onchange={(event) =>
                  chooseGoogleAccount((event.currentTarget as HTMLSelectElement).value || null)}
              >
                <option value="">Not selected</option>
                {#each accounts as account (account.permissionId)}
                  <option value={account.permissionId}>{accountName(account)}</option>
                {/each}
              </select>
              <Icon name="chevron" size={14} />
            </div>
            {#if value.account?.storageUsage != null}
              <span class="detail-sub">{accountStorage(value.account)}</span>
            {:else if connected && !value.account}
              <span class="detail-sub">Currently using an existing Google sign-in</span>
            {/if}
          {:else if connected}
            <span class="detail-text">Connected</span>
            <span class="detail-sub">Using this source’s existing Google authorization</span>
          {:else}
            <span class="detail-empty">Not connected</span>
          {/if}
        </div>
      </div>

      {#if value.enabled && active}
        <div class="detail-status">
          {#each badges as badge (badge.key)}
            <span class="queue-badge {badge.tone}"><b>{badge.count}</b> {badge.label}</span>
          {/each}
          {#if value.queue.lastSuccess}
            <span class="last-upload">
              <Icon name="clock" size={13} /> Last upload {new Intl.DateTimeFormat(undefined, {
                day: "numeric",
                month: "short",
                hour: "2-digit",
                minute: "2-digit",
              }).format(new Date(value.queue.lastSuccess))}
            </span>
          {/if}
        </div>
      {/if}

      <div class="integration-actions">
        <div class="primary-actions">
          <button
            class="button {connected ? 'secondary' : 'primary'} small"
            type="button"
            onclick={onConnect}
            disabled={blocked || !oauthConfigured}
            title={!oauthConfigured ? "This build has no Google OAuth client" : undefined}
          >
            <Icon name="link" size={15} />
            {connected ? "Reconnect" : "Connect Google Drive"}
          </button>
          {#if connected}
            <button
              class="button ghost small"
              type="button"
              onclick={onOpenDrive}
              disabled={blocked || openingDrive || !oauthConfigured}
              title={!oauthConfigured ? "This build has no Google OAuth client" : `Open ${title} in Google Drive`}
            >
              {#if openingDrive}
                <span class="spinner small"></span> Opening…
              {:else}
                <Icon name="external" size={14} /> Open in Google Drive
              {/if}
            </button>
            <button class="button ghost small" type="button" onclick={onDisconnect} disabled={blocked}>
              Unbind
            </button>
          {/if}
          {#if canRetry}
            <button class="button ghost small" type="button" onclick={onRetry} disabled={blocked}>
              {#if pending}
                <span class="spinner small"></span> Retrying…
              {:else}
                <Icon name="refresh" size={14} /> Retry queue
              {/if}
            </button>
          {/if}
        </div>
        <span class="reuse-note">Adds to <code>{value.remoteRoot}</code> without touching your other folders</span>
      </div>
    </div>
  {/if}
</article>
