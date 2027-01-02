<script lang="ts">
  import type { AppStatus, UploadActivity } from "./types";
  import ActivityPanel from "./ActivityPanel.svelte";
  import Icon from "./Icon.svelte";
  import { sortActivity, stateInfo } from "./ui";

  let {
    status,
    onRetryJob = undefined,
    onShowFile = undefined,
    busyJobs = {},
  }: {
    status: AppStatus;
    onRetryJob?: ((item: UploadActivity) => void) | undefined;
    onShowFile?: ((item: UploadActivity) => void) | undefined;
    busyJobs?: Record<number, boolean>;
  } = $props();

  type Filter = "all" | "active" | "uploaded" | "failed" | "canceled";

  let filter = $state<Filter>("all");
  let query = $state("");

  const FILTER_LABELS: Record<Filter, string> = {
    all: "All uploads",
    active: "Active",
    uploaded: "Uploaded",
    failed: "Failed",
    canceled: "Canceled",
  };

  let summary = $derived(status.activityCounts);
  let sorted = $derived(sortActivity(status.activity));
  let hasLive = $derived(summary.uploading > 0 || summary.retryWait > 0);

  function matchesFilter(item: UploadActivity, activeFilter: Filter): boolean {
    switch (activeFilter) {
      case "active":
        return item.state === "uploading" || item.state === "queued" || item.state === "retry_wait";
      case "uploaded":
        return item.state === "uploaded";
      case "failed":
        return item.state === "failed";
      case "canceled":
        return item.state === "canceled";
      case "all":
      default:
        return true;
    }
  }

  let counts = $derived.by(() => ({
    all: summary.total,
    active: summary.uploading + summary.queued + summary.retryWait,
    uploaded: summary.uploaded,
    failed: summary.failed,
    canceled: summary.canceled,
  }));

  let filtered = $derived.by(() => {
    const search = query.trim().toLowerCase();
    return sorted.filter((item) => {
      if (!matchesFilter(item, filter)) return false;
      if (!search) return true;
      const haystack = `${item.fileName} ${item.configName} ${item.relativePath} ${stateInfo(item.state).label}`;
      return haystack.toLowerCase().includes(search);
    });
  });

  let panelSubtitle = $derived.by(() => {
    if (query.trim().length > 0) {
      return `Showing ${filtered.length} of ${sorted.length} loaded uploads.`;
    }
    if (filter === "all") {
      return counts.all > sorted.length
        ? `Showing the latest ${sorted.length} of ${counts.all} uploads.`
        : "Live progress and recent status for individual files.";
    }
    return `Showing ${filtered.length} of ${counts[filter]} ${FILTER_LABELS[filter].toLowerCase()} uploads.`;
  });
</script>

<section class="summary-strip activity-summary" aria-label="Activity overview">
  <div class="summary-lead">
    <span class="summary-check {summary.failed > 0 ? 'warn' : ''}">
      <Icon name={summary.failed > 0 ? "alert" : "check-circle"} size={20} />
    </span>
    <div>
      <strong>{summary.total} {summary.total === 1 ? "upload" : "uploads"} in history</strong>
      <span>Live progress and outcomes across every source.</span>
    </div>
  </div>
  <div class="summary-item"><Icon name="queue" size={15} />{summary.uploading} uploading</div>
  <div class="summary-item"><Icon name="clock" size={15} />{summary.queued + summary.retryWait} waiting</div>
  {#if summary.failed > 0}
    <div class="summary-item attention"><Icon name="alert" size={15} />{summary.failed} failed</div>
  {/if}
  {#if summary.canceled > 0}
    <div class="summary-item"><Icon name="x" size={15} />{summary.canceled} canceled</div>
  {/if}
  <div class="summary-item"><Icon name="check-circle" size={15} />{summary.uploaded} uploaded</div>
</section>

<div class="activity-toolbar">
  <div class="filter-tabs" role="group" aria-label="Filter uploads">
    {#each Object.keys(FILTER_LABELS) as key (key)}
      <button
        class="filter-tab {filter === key ? 'active' : ''}"
        type="button"
        aria-pressed={filter === key}
        onclick={() => (filter = key as Filter)}
      >
        {FILTER_LABELS[key as Filter]}
        <span class="filter-count">{counts[key as Filter]}</span>
      </button>
    {/each}
  </div>
  <div class="search-box">
    <Icon name="search" size={15} />
    <input
      type="search"
      bind:value={query}
      placeholder="Search files or sources"
      aria-label="Search upload activity"
    />
    {#if query}
      <button class="search-clear" type="button" aria-label="Clear search" onclick={() => (query = "")}>
        <Icon name="x" size={13} />
      </button>
    {/if}
  </div>
</div>

<ActivityPanel
  items={filtered}
  totalCount={counts[filter]}
  live={hasLive}
  showFooter={false}
  title={FILTER_LABELS[filter]}
  subtitle={panelSubtitle}
  emptyTitle={summary.total === 0 ? "No uploads yet" : "No uploads match these filters"}
  emptyDetail={summary.total === 0
    ? "New images from your folders and game captures will show up here."
    : "Try another search or choose a different filter."}
  onRetry={onRetryJob}
  {onShowFile}
  {busyJobs}
/>
