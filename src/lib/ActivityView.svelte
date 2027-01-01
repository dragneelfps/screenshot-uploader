<script lang="ts">
  import type { AppStatus, UploadActivity } from "./types";
  import ActivityPanel from "./ActivityPanel.svelte";
  import Icon from "./Icon.svelte";
  import { sortActivity, stateInfo, summarizeQueues } from "./ui";

  let { status }: { status: AppStatus } = $props();

  type Filter = "all" | "active" | "uploaded" | "attention";

  let filter = $state<Filter>("all");
  let query = $state("");

  const FILTER_LABELS: Record<Filter, string> = {
    all: "All uploads",
    active: "Active",
    uploaded: "Uploaded",
    attention: "Needs attention",
  };

  let queue = $derived(summarizeQueues(status));
  let sorted = $derived(sortActivity(status.activity));
  let hasLive = $derived(sorted.some((item) => item.state === "uploading" || item.state === "retry_wait"));

  function matchesFilter(item: UploadActivity, activeFilter: Filter): boolean {
    switch (activeFilter) {
      case "active":
        return item.state === "uploading" || item.state === "queued" || item.state === "retry_wait";
      case "uploaded":
        return item.state === "uploaded";
      case "attention":
        return item.state === "failed" || item.state === "canceled";
      case "all":
      default:
        return true;
    }
  }

  let counts = $derived.by(() => {
    const result = { all: sorted.length, active: 0, uploaded: 0, attention: 0 };
    for (const item of sorted) {
      if (matchesFilter(item, "active")) result.active += 1;
      if (matchesFilter(item, "uploaded")) result.uploaded += 1;
      if (matchesFilter(item, "attention")) result.attention += 1;
    }
    return result;
  });

  let filtered = $derived.by(() => {
    const search = query.trim().toLowerCase();
    return sorted.filter((item) => {
      if (!matchesFilter(item, filter)) return false;
      if (!search) return true;
      const haystack = `${item.fileName} ${item.configName} ${item.relativePath} ${stateInfo(item.state).label}`;
      return haystack.toLowerCase().includes(search);
    });
  });

  let filteredResult = $derived(query.trim().length > 0 || filter !== "all");
  let panelSubtitle = $derived(
    filteredResult
      ? `Showing ${filtered.length} of ${sorted.length} recent uploads`
      : "Live progress and recent status for individual files.",
  );
</script>

<section class="summary-strip activity-summary" aria-label="Activity overview">
  <div class="summary-lead">
    <span class="summary-check {queue.failed > 0 ? 'warn' : ''}">
      <Icon name={queue.failed > 0 ? "alert" : "check-circle"} size={20} />
    </span>
    <div>
      <strong>{status.activity.length} {status.activity.length === 1 ? "upload" : "uploads"} in recent history</strong>
      <span>Live progress from every source.</span>
    </div>
  </div>
  <div class="summary-item"><Icon name="queue" size={15} />{queue.uploading} uploading</div>
  <div class="summary-item"><Icon name="clock" size={15} />{queue.waiting} waiting</div>
  {#if queue.failed > 0}
    <div class="summary-item attention"><Icon name="alert" size={15} />{queue.failed} failed</div>
  {/if}
  <div class="summary-item"><Icon name="check-circle" size={15} />{queue.uploaded} uploaded</div>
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
  totalCount={sorted.length}
  live={hasLive}
  showFooter={false}
  title={filter === "all" ? "All uploads" : FILTER_LABELS[filter]}
  subtitle={panelSubtitle}
  emptyTitle={sorted.length === 0 ? "No uploads yet" : "No uploads match these filters"}
  emptyDetail={sorted.length === 0
    ? "New images from your folders and game captures will show up here."
    : "Try another search or choose a different filter."}
/>
