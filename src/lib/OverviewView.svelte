<script lang="ts">
  import type { AppStatus, AppView, ConfigView, QueueStats } from "./types";
  import { accountName, accountStorage } from "./account";
  import ActivityPanel from "./ActivityPanel.svelte";
  import Icon from "./Icon.svelte";
  import { countConnectedTargets, formatBytes, sortActivity, summarizeQueues, summarizeSources } from "./ui";

  let {
    status,
    onAddSource,
    onNavigate,
  }: {
    status: AppStatus;
    onAddSource: () => void;
    onNavigate: (view: AppView) => void;
  } = $props();

  let queue = $derived(summarizeQueues(status));
  let sources = $derived(summarizeSources(status));
  let sorted = $derived(sortActivity(status.activity));
  let recent = $derived(sorted.slice(0, 4));
  let hasLive = $derived(status.activity.some((item) => item.state === "uploading" || item.state === "retry_wait"));
  let primaryAccount = $derived(status.accounts[0] ?? null);
  let extraAccounts = $derived(Math.max(0, status.accounts.length - 1));
  let connectedTargets = $derived(countConnectedTargets(status));
  let driveConnected = $derived(primaryAccount !== null || connectedTargets > 0);

  let hero = $derived.by(() => {
    if (!status.running) {
      return {
        tone: "red",
        eyebrow: "SERVICE STOPPED",
        title: "Uploads are paused.",
        body: "The background service is not running. Restart Screenshot Uploader to resume automatic backups.",
      };
    }
    if (sources.issues > 0 || queue.failed > 0) {
      const parts: string[] = [];
      if (sources.issues > 0) {
        parts.push(
          sources.issues === 1
            ? "1 source needs a connection or retry"
            : `${sources.issues} sources need a connection or retry`,
        );
      }
      if (queue.failed > 0) {
        parts.push(queue.failed === 1 ? "1 upload failed" : `${queue.failed} uploads failed`);
      }
      return {
        tone: "amber",
        eyebrow: "SOME SOURCES NEED ATTENTION",
        title: "A few things need your attention.",
        body: `${parts.join(" · ")}. Open Sources to put everything back on track.`,
      };
    }
    if (sources.enabled === 0) {
      return {
        tone: "neutral",
        eyebrow: "READY WHEN YOU ARE",
        title: "Add your first source.",
        body: "Choose a folder or enable an automatic integration to start backing up new captures.",
      };
    }
    return {
      tone: "green",
      eyebrow: "AUTOMATIC BACKUP IS ON",
      title: "Your captures are safe.",
      body:
        sources.enabled === 1
          ? "1 source is being watched. New screenshots upload automatically, even when this window is closed."
          : `${sources.enabled} sources are being watched. New screenshots upload automatically, even when this window is closed.`,
    };
  });

  let queueDetail = $derived.by(() => {
    const pending = queue.uploading + queue.waiting;
    if (pending > 0) return `${queue.uploading} active · ${queue.waiting} waiting`;
    if (queue.failed > 0) return queue.failed === 1 ? "1 failed upload" : `${queue.failed} failed uploads`;
    return "Everything is up to date";
  });

  let uploadedDetail = $derived(queue.uploaded > 0 ? "across all sources" : "No uploads yet");

  type OverviewSource = {
    key: string;
    icon: string;
    color: string;
    title: string;
    subtitle: string;
    detail: string;
    titleAttr?: string;
  };

  function targetDetail(queueStats: QueueStats, active: boolean): string {
    const pending = queueStats.uploading + queueStats.queued + queueStats.retryWait;
    if (active && pending > 0) return pending === 1 ? "1 in queue" : `${pending} in queue`;
    if (queueStats.failed > 0) return `${queueStats.failed} failed`;
    if (queueStats.uploaded > 0) return `${queueStats.uploaded} uploaded`;
    return active ? "Watching" : "Paused";
  }

  function shortLocalPath(path: string): string {
    const parts = path.split(/[\\/]/).filter(Boolean);
    return parts.length <= 2 ? path : parts.slice(-2).join(" / ");
  }

  function folderSource(view: ConfigView): OverviewSource {
    const active = view.config.enabled;
    const issue = active && (!view.authReady || Boolean(view.runtimeError) || view.queue.failed > 0);
    return {
      key: view.config.id,
      icon: "folder",
      color: !active ? "off" : issue ? "warn" : "cyan",
      title: view.config.name,
      subtitle: shortLocalPath(view.config.localRoot),
      detail: targetDetail(view.queue, active),
      titleAttr: view.config.localRoot,
    };
  }

  let overviewSources = $derived.by(() => {
    const list: OverviewSource[] = [];
    const steam = status.steam;
    list.push({
      key: "steam",
      icon: "gamepad",
      color: !steam.enabled ? "off" : !steam.available ? "warn" : "accent",
      title: "Steam Screenshots",
      subtitle: !steam.available
        ? "Steam not detected"
        : steam.selectedAccountName || "Detected automatically",
      detail: targetDetail(steam.queue, steam.enabled),
    });
    const nvidia = status.nvidia;
    list.push({
      key: "nvidia",
      icon: "camera",
      color: !nvidia.enabled ? "off" : !nvidia.available ? "warn" : "green",
      title: "NVIDIA Screenshots",
      subtitle: !nvidia.available
        ? "Gallery not found"
        : nvidia.gallerySource === "manual"
          ? "Manual gallery folder"
          : "Gallery detected automatically",
      detail: targetDetail(nvidia.queue, nvidia.enabled),
    });
    for (const view of status.configs) list.push(folderSource(view));
    return list;
  });

  let visibleSources = $derived(overviewSources.slice(0, 4));

  let drivePercent = $derived.by(() => {
    if (
      !primaryAccount ||
      primaryAccount.storageLimit == null ||
      primaryAccount.storageLimit <= 0 ||
      primaryAccount.storageUsage == null
    ) {
      return null;
    }
    return Math.max(0, Math.min(100, (primaryAccount.storageUsage / primaryAccount.storageLimit) * 100));
  });

  let driveFree = $derived.by(() => {
    if (!primaryAccount || primaryAccount.storageLimit == null || primaryAccount.storageUsage == null) return "";
    return formatBytes(Math.max(0, primaryAccount.storageLimit - primaryAccount.storageUsage));
  });

  let flowCaption = $derived(
    !status.running ? "Backup paused" : driveConnected ? "Synced to Google Drive" : "Ready to connect",
  );
</script>

<section class="hero hero-{hero.tone}" aria-label="Backup status">
  <div class="hero-copy">
    <div class="eyebrow"><span class="dot"></span>{hero.eyebrow}</div>
    <h2>{hero.title}</h2>
    <p>{hero.body}</p>
  </div>
  <div class="hero-flow" aria-hidden="true">
    <div class="flow-sources">
      <span class="flow-source"><Icon name="gamepad" size={16} /></span>
      <span class="flow-source green"><Icon name="camera" size={16} /></span>
      <span class="flow-source cyan"><Icon name="folder" size={16} /></span>
    </div>
    <span class="flow-line"></span>
    <span class="flow-drive"><Icon name="drive" size={25} /></span>
    <span class="flow-caption">{flowCaption}</span>
  </div>
</section>

<section class="stats" aria-label="Backup summary">
  <div class="stat-card">
    <span class="stat-icon green"><Icon name="cloud" size={22} /></span>
    <div class="stat-copy">
      <div class="stat-label">Uploaded</div>
      <div class="stat-line">
        <span class="stat-value">{queue.uploaded}</span>
        <span class="stat-detail">{uploadedDetail}</span>
      </div>
    </div>
  </div>
  <div class="stat-card">
    <span class="stat-icon {queue.failed > 0 ? 'red' : ''}"><Icon name="queue" size={22} /></span>
    <div class="stat-copy">
      <div class="stat-label">Upload queue</div>
      <div class="stat-line">
        <span class="stat-value">{queue.uploading + queue.waiting}</span>
        <span class="stat-detail">{queueDetail}</span>
      </div>
    </div>
  </div>
  <div class="stat-card">
    <span class="stat-icon amber"><Icon name="layers" size={22} /></span>
    <div class="stat-copy">
      <div class="stat-label">Active sources</div>
      <div class="stat-line">
        <span class="stat-value">{sources.enabled}</span>
        <span class="stat-detail">{sources.configured} configured in total</span>
      </div>
    </div>
  </div>
</section>

<div class="dashboard-grid">
  <ActivityPanel
    items={recent}
    totalCount={status.activityCounts.total}
    compact
    live={hasLive}
    onViewAll={() => onNavigate("activity")}
    emptyTitle="No uploads yet"
    emptyDetail="New images from your folders and game captures will show up here."
  />

  <aside class="panel sources-panel" aria-label="Your sources">
    <div class="panel-head">
      <div>
        <div class="panel-title">Your sources</div>
        <div class="panel-subtitle">{sources.enabled} active of {sources.configured}</div>
      </div>
      <div class="panel-head-right">
        <button class="text-link" type="button" onclick={() => onNavigate("sources")}>
          Manage <Icon name="arrow" size={13} />
        </button>
      </div>
    </div>

    <div class="source-mini-list">
      {#each visibleSources as source (source.key)}
        <button class="source-mini" type="button" onclick={() => onNavigate("sources")} title={source.titleAttr}>
          <span class="source-icon {source.color}"><Icon name={source.icon} size={16} /></span>
          <span class="source-mini-copy">
            <strong>{source.title}</strong>
            <span>{source.subtitle}</span>
          </span>
          <span class="mini-count">{source.detail}</span>
        </button>
      {/each}
    </div>

    {#if primaryAccount}
      <div class="drive-card">
        <div class="drive-head">
          <span class="drive-title"><Icon name="drive" size={15} /> Google Drive</span>
          <span class="drive-connected">CONNECTED</span>
        </div>
        <div class="drive-account-row">
          <span class="drive-account" title={accountName(primaryAccount)}>
            {accountName(primaryAccount)}{#if extraAccounts > 0} <b>+{extraAccounts}</b>{/if}
          </span>
          {#if primaryAccount.storageUsage != null}
            <span class="drive-usage">{formatBytes(primaryAccount.storageUsage)} used</span>
          {/if}
        </div>
        {#if drivePercent != null}
          <div class="storage-bar" aria-label="Google Drive storage used"><span style={`width:${drivePercent}%`}></span></div>
          <div class="storage-copy">
            <span>{accountStorage(primaryAccount)}</span>
            <span>{driveFree} free</span>
          </div>
        {:else}
          <div class="storage-copy">
            <span>Shared sign-in for folders and integrations</span>
          </div>
        {/if}
      </div>
    {:else if driveConnected}
      <div class="drive-card">
        <div class="drive-head">
          <span class="drive-title"><Icon name="drive" size={15} /> Google Drive</span>
          <span class="drive-connected">CONNECTED</span>
        </div>
        <div class="drive-account-row">
          <span class="drive-account">Connected through your sources</span>
        </div>
        <div class="storage-copy">
          <span>{connectedTargets} {connectedTargets === 1 ? "source" : "sources"} authorized with existing sign-ins</span>
        </div>
      </div>
    {:else}
      <div class="drive-card disconnected">
        <div class="drive-head">
          <span class="drive-title"><Icon name="drive" size={15} /> Google Drive</span>
          <span class="drive-off">NOT CONNECTED</span>
        </div>
        <p>Connect a source to sign in and start uploading.</p>
        <button class="text-link drive-cta" type="button" onclick={() => onNavigate("sources")}>
          Go to sources <Icon name="arrow" size={13} />
        </button>
      </div>
    {/if}

    <div class="side-panel-footer">
      <span class="secure-note"><Icon name="shield" size={13} />drive.file access only</span>
      <button class="text-link" type="button" onclick={() => onNavigate("settings")}>
        Accounts <Icon name="arrow" size={13} />
      </button>
    </div>
  </aside>
</div>
