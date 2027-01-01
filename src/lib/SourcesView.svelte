<script lang="ts">
  import type { AppStatus, Config, ConfigView } from "./types";
  import FolderRow from "./FolderRow.svelte";
  import Icon from "./Icon.svelte";
  import IntegrationCard from "./IntegrationCard.svelte";
  import { countConnectedTargets, summarizeSources } from "./ui";

  let {
    status,
    pending,
    openingDrive,
    connecting,
    steamPending,
    nvidiaPending,
    steamOpeningDrive,
    nvidiaOpeningDrive,
    onAddFolder,
    onToggleConfig,
    onConnectConfig,
    onOpenDrive,
    onRetryTarget,
    onEditConfig,
    onRemoveConfig,
    onDisconnectConfig,
    onToggleSteam,
    onSelectSteamAccount,
    onSelectSteamGoogleAccount,
    onConnectSteam,
    onOpenSteamDrive,
    onDisconnectSteam,
    onRetrySteam,
    onToggleNvidia,
    onChooseNvidiaFolder,
    onRedetectNvidia,
    onSelectNvidiaGoogleAccount,
    onConnectNvidia,
    onOpenNvidiaDrive,
    onDisconnectNvidia,
    onRetryNvidia,
  }: {
    status: AppStatus;
    pending: Record<string, boolean>;
    openingDrive: Record<string, boolean>;
    connecting: boolean;
    steamPending: boolean;
    nvidiaPending: boolean;
    steamOpeningDrive: boolean;
    nvidiaOpeningDrive: boolean;
    onAddFolder: () => void;
    onToggleConfig: (view: ConfigView, enabled: boolean) => void;
    onConnectConfig: (view: ConfigView) => void;
    onOpenDrive: (id: string, name: string) => void;
    onRetryTarget: (id: string, name: string) => void;
    onEditConfig: (config: Config) => void;
    onRemoveConfig: (view: ConfigView) => void;
    onDisconnectConfig: (view: ConfigView) => void;
    onToggleSteam: (enabled: boolean) => void;
    onSelectSteamAccount: (userId: string) => void;
    onSelectSteamGoogleAccount: (accountId: string | null) => void;
    onConnectSteam: () => void;
    onOpenSteamDrive: () => void;
    onDisconnectSteam: () => void;
    onRetrySteam: () => void;
    onToggleNvidia: (enabled: boolean) => void;
    onChooseNvidiaFolder: () => void;
    onRedetectNvidia: () => void;
    onSelectNvidiaGoogleAccount: (accountId: string | null) => void;
    onConnectNvidia: () => void;
    onOpenNvidiaDrive: () => void;
    onDisconnectNvidia: () => void;
    onRetryNvidia: () => void;
  } = $props();

  let showIntegrationHelp = $state(false);
  let sources = $derived(summarizeSources(status));
  let connectedTargets = $derived(countConnectedTargets(status));
  let hasEnabledIntegration = $derived(status.steam.enabled || status.nvidia.enabled);
  let folderCountLabel = $derived(
    status.configs.length === 1 ? "1 folder · subfolders included" : `${status.configs.length} folders · subfolders included`,
  );
  let integrationSummary = $derived(
    sources.detectedIntegrations === 1
      ? "1 of 2 integrations detected"
      : `${sources.detectedIntegrations} of 2 integrations detected`,
  );
  let accountSummary = $derived.by(() => {
    const count = status.accounts.length;
    if (count > 0) {
      return count === 1 ? "1 Google account connected" : `${count} Google accounts connected`;
    }
    if (connectedTargets > 0) return "Google Drive connected";
    return "Google Drive not connected";
  });

  let summary = $derived.by(() => {
    if (sources.issues > 0) {
      return {
        tone: "warn",
        icon: "alert",
        title:
          sources.issues === 1
            ? "1 source needs attention"
            : `${sources.issues} sources need attention`,
        detail: "Open a source and choose Manage to reconnect or retry.",
      };
    }
    if (sources.enabled === 0) {
      return {
        tone: "neutral",
        icon: "layers",
        title: "No sources are active yet",
        detail: "Enable an integration or add a folder to start backing up new images.",
      };
    }
    if (sources.enabled < sources.configured) {
      return {
        tone: "ok",
        icon: "check-circle",
        title: `${sources.enabled} of ${sources.configured} sources are active`,
        detail: "Paused sources keep their queues until you resume.",
      };
    }
    return {
      tone: "ok",
      icon: "check-circle",
      title: `${sources.enabled} of ${sources.configured} sources are active`,
      detail: "Everything configured is watching normally.",
    };
  });
</script>

<section class="summary-strip sources-summary" aria-label="Sources summary">
  <div class="summary-lead">
    <span class="summary-check {summary.tone}"><Icon name={summary.icon} size={20} /></span>
    <div>
      <strong>{summary.title}</strong>
      <span>{summary.detail}</span>
    </div>
  </div>
  <div class="summary-item"><Icon name="layers" size={15} />{integrationSummary}</div>
  <div class="summary-item"><Icon name="drive" size={15} />{accountSummary}</div>
</section>

<div class="section-head">
  <div class="section-head-main">
    <span class="section-title">Automatic integrations</span>
    <span class="section-caption">Set up once. We organize screenshots by game.</span>
  </div>
  <button
    class="text-link"
    type="button"
    aria-expanded={showIntegrationHelp}
    onclick={() => (showIntegrationHelp = !showIntegrationHelp)}
  >
    How integrations work
    <span class="chevron-wrap {showIntegrationHelp ? 'open' : ''}"><Icon name="chevron" size={13} /></span>
  </button>
</div>

{#if showIntegrationHelp}
  <div class="integration-help">
    <Icon name="info" size={16} />
    <p>
      Steam screenshots are grouped by game name and AppID. NVIDIA captures are grouped by game or capture
      profile. Both integrations reuse your connected Google accounts and leave your custom folders untouched.
    </p>
  </div>
{/if}

<section class="integration-grid" aria-label="Automatic integrations">
  <IntegrationCard
    kind="steam"
    value={status.steam}
    accounts={status.accounts}
    oauthConfigured={status.oauthConfigured}
    pending={steamPending}
    openingDrive={steamOpeningDrive}
    disabled={connecting}
    onToggle={onToggleSteam}
    onConnect={onConnectSteam}
    onOpenDrive={onOpenSteamDrive}
    onDisconnect={onDisconnectSteam}
    onRetry={onRetrySteam}
    onSelectSteamUser={onSelectSteamAccount}
    onSelectSteamGoogleAccount={onSelectSteamGoogleAccount}
  />
  <IntegrationCard
    kind="nvidia"
    value={status.nvidia}
    accounts={status.accounts}
    oauthConfigured={status.oauthConfigured}
    pending={nvidiaPending}
    openingDrive={nvidiaOpeningDrive}
    disabled={connecting}
    onToggle={onToggleNvidia}
    onConnect={onConnectNvidia}
    onOpenDrive={onOpenNvidiaDrive}
    onDisconnect={onDisconnectNvidia}
    onRetry={onRetryNvidia}
    onChooseNvidiaFolder={onChooseNvidiaFolder}
    onRedetectNvidia={onRedetectNvidia}
    onSelectNvidiaGoogleAccount={onSelectNvidiaGoogleAccount}
  />
</section>

<div class="section-head">
  <div class="section-head-main">
    <span class="section-title">Custom folders</span>
    <span class="section-caption">{folderCountLabel}</span>
  </div>
  <button class="text-link" type="button" onclick={onAddFolder} disabled={connecting}>
    <Icon name="plus" size={13} /> Add folder
  </button>
</div>

{#if status.configs.length === 0}
  <section class="folders-empty">
    <span class="empty-icon folder-empty-icon"><Icon name="folder" size={23} /></span>
    <div class="folders-empty-copy">
      <h3>{hasEnabledIntegration ? "Automatic integrations are handled above" : "No custom folders are being watched yet"}</h3>
      <p>
        {hasEnabledIntegration
          ? "Steam and NVIDIA screenshots upload automatically to their own Drive folders. Add a folder here if you also want to upload other images."
          : "Add a folder of screenshots or images. Anything new, including images in nested folders, is uploaded to Google Drive automatically."}
      </p>
      <div class="empty-steps">
        <span><b>1</b> Choose a folder</span>
        <span><b>2</b> Connect Google Drive</span>
        <span><b>3</b> Let it run in the tray</span>
      </div>
    </div>
    <button class="button primary small" type="button" onclick={onAddFolder} disabled={connecting}>
      <Icon name="plus" size={15} /> Add your first folder
    </button>
  </section>
{:else}
  <section class="folder-panel" aria-label="Custom folders">
    {#each status.configs as view (view.config.id)}
      <FolderRow
        {view}
        pending={pending[view.config.id] ?? false}
        openingDrive={openingDrive[view.config.id] ?? false}
        disabled={(pending[view.config.id] ?? false) || connecting}
        oauthConfigured={status.oauthConfigured}
        onToggle={(enabled) => onToggleConfig(view, enabled)}
        onConnect={() => onConnectConfig(view)}
        onOpenDrive={() => onOpenDrive(view.config.id, view.config.name)}
        onRetry={() => onRetryTarget(view.config.id, view.config.name)}
        onEdit={() => onEditConfig(view.config)}
        onRemove={() => onRemoveConfig(view)}
        onDisconnect={() => onDisconnectConfig(view)}
      />
    {/each}
  </section>
{/if}
