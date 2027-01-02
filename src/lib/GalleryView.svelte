<script lang="ts">
  import { onDestroy, tick } from "svelte";
  import type { AppStatus, GalleryItem } from "./types";
  import Icon from "./Icon.svelte";
  import PreviewImage from "./PreviewImage.svelte";
  import {
    countConnectedTargets,
    formatBytes,
    fullDateTime,
    galleryFullImageUrl,
    galleryImageUrl,
    gallerySupportsFullResolution,
    relativeTime,
    summarizeQueues,
    summarizeSources,
  } from "./ui";

  type RetryPreview = () => void;

  let {
    status,
    items,
    totalCount = 0,
    loading,
    loadingMore = false,
    error,
    onRefresh,
    onLoadMore = undefined,
    onOpenDrive,
    onOpenFile,
    onRevealFile,
    onCopyLink,
    onAddSource,
    onNavigateSources,
    onNavigateActivity,
  }: {
    status: AppStatus;
    items: GalleryItem[] | null;
    totalCount?: number;
    loading: boolean;
    loadingMore?: boolean;
    error: string | null;
    onRefresh: () => void;
    onLoadMore?: (() => void) | undefined;
    onOpenDrive: (item: GalleryItem) => void;
    onOpenFile: (item: GalleryItem) => void;
    onRevealFile: (item: GalleryItem) => void;
    onCopyLink: (item: GalleryItem) => void;
    onAddSource: () => void;
    onNavigateSources: () => void;
    onNavigateActivity: () => void;
  } = $props();

  type GalleryMode = "timeline" | "grid";
  type GalleryFilter = "all" | "steam" | "nvidia" | "folder";
  type SortOrder = "newest" | "oldest";
  type StateTone = "green" | "blue" | "amber" | "red" | "neutral";
  type DayStatus = { ok: boolean; label: string; icon: "check" | "clock" | "alert" | "x" };
  type TimelineGroup = {
    key: string;
    kicker: string;
    title: string;
    items: GalleryItem[];
    featured: GalleryItem | null;
    rest: GalleryItem[];
    status: DayStatus;
    today: boolean;
  };
  type IndexedGalleryItem = { item: GalleryItem; search: string; created: number };

  const PAGE_SIZE = 30;
  const VIEW_STORAGE_KEY = "screenshot-uploader.gallery-view";
  const FILTERS: { id: GalleryFilter; label: string }[] = [
    { id: "all", label: "All screenshots" },
    { id: "steam", label: "Steam" },
    { id: "nvidia", label: "NVIDIA" },
    { id: "folder", label: "Folders" },
  ];

  function storedViewMode(): GalleryMode {
    try {
      return window.localStorage.getItem(VIEW_STORAGE_KEY) === "grid" ? "grid" : "timeline";
    } catch {
      return "timeline";
    }
  }

  let viewMode = $state<GalleryMode>(storedViewMode());
  let filter = $state<GalleryFilter>("all");
  let query = $state("");
  let appliedQuery = $state("");
  let queryTimer: number | undefined;
  let sortOrder = $state<SortOrder>("newest");
  let visibleLimit = $state(PAGE_SIZE);
  let selectedId = $state<number | null>(null);
  let lightboxOpen = $state(false);
  let lightboxFallback = $state(false);
  let lightboxFailed = $state(false);
  let lightboxCloseButton = $state<HTMLButtonElement>();
  let lightboxReturnFocus: HTMLElement | null = null;

  let allItems = $derived(items ?? []);
  let queue = $derived(summarizeQueues(status));
  let sources = $derived(summarizeSources(status));
  let connectedTargets = $derived(countConnectedTargets(status));

  let latestUpload = $derived.by(() => {
    const times = [
      ...status.configs.map((view) => view.queue.lastSuccess),
      status.steam.enabled ? status.steam.queue.lastSuccess : null,
      status.nvidia.enabled ? status.nvidia.queue.lastSuccess : null,
    ].filter((value): value is string => Boolean(value));
    if (times.length === 0) return "";
    return times.sort((left, right) => Date.parse(right) - Date.parse(left))[0];
  });

  let statusStrip = $derived.by((): {
    tone: "green" | "amber" | "red" | "neutral";
    icon: string;
    title: string;
    detail: string;
    action: "sources" | "activity" | null;
  } => {
    if (!status.running) {
      return {
        tone: "red",
        icon: "alert",
        title: "Backup service stopped",
        detail: "Restart the app to resume automatic uploads.",
        action: null,
      };
    }
    if (sources.issues > 0) {
      return {
        tone: "amber",
        icon: "alert",
        title: sources.issues === 1 ? "1 source needs attention" : `${sources.issues} sources need attention`,
        detail: "Open Sources to reconnect a source or retry an upload.",
        action: "sources",
      };
    }
    if (queue.failed > 0) {
      return {
        tone: "amber",
        icon: "alert",
        title: queue.failed === 1 ? "1 upload failed" : `${queue.failed} uploads failed`,
        detail: "Review failed uploads in Activity.",
        action: "activity",
      };
    }
    if (sources.enabled === 0) {
      return {
        tone: "neutral",
        icon: "layers",
        title: "Ready for a source",
        detail: "Add a source to start backing up screenshots.",
        action: null,
      };
    }
    return {
      tone: "green",
      icon: "check-circle",
      title: "Automatic backup is active",
      detail: `${sources.enabled} active ${sources.enabled === 1 ? "source" : "sources"} · ${sources.connected} connected`,
      action: null,
    };
  });

  let accountStrip = $derived.by(() => {
    const count = status.accounts.length;
    if (count > 0) {
      return count === 1 ? "1 Google account connected" : `${count} Google accounts connected`;
    }
    return connectedTargets > 0 ? "Google Drive connected" : "Google Drive not connected";
  });

  function matchesFilter(item: GalleryItem, value: GalleryFilter): boolean {
    switch (value) {
      case "steam":
        return item.isSteam;
      case "nvidia":
        return item.isNvidia;
      case "folder":
        return !item.isSteam && !item.isNvidia;
      case "all":
      default:
        return true;
    }
  }

  function createdTime(item: GalleryItem): number {
    const value = Date.parse(item.imageCreatedAt);
    return Number.isFinite(value) ? value : 0;
  }

  let counts = $derived.by(() => {
    const result: Record<GalleryFilter, number> = { all: 0, steam: 0, nvidia: 0, folder: 0 };
    for (const item of allItems) {
      result.all += 1;
      if (item.isSteam) result.steam += 1;
      else if (item.isNvidia) result.nvidia += 1;
      else result.folder += 1;
    }
    return result;
  });

  let indexedItems = $derived.by((): IndexedGalleryItem[] =>
    allItems.map((item) => ({
      item,
      search:
        `${item.fileName} ${item.title} ${item.configName} ${item.relativePath} ${item.destination}`.toLowerCase(),
      created: createdTime(item),
    })),
  );

  let sortedItems = $derived.by(() => {
    const items = [...indexedItems];
    const direction = sortOrder === "newest" ? 1 : -1;
    items.sort((left, right) => {
      const delta = right.created - left.created;
      if (delta !== 0) return direction === 1 ? delta : -delta;
      const idDelta = right.item.jobId - left.item.jobId;
      return direction === 1 ? idDelta : -idDelta;
    });
    return items;
  });

  let filtered = $derived.by(() => {
    const search = appliedQuery;
    const list: GalleryItem[] = [];
    for (const entry of sortedItems) {
      if (!matchesFilter(entry.item, filter)) continue;
      if (search && !entry.search.includes(search)) continue;
      list.push(entry.item);
    }
    return list;
  });

  let visibleItems = $derived(filtered.slice(0, visibleLimit));

  let effectiveSelectedId = $derived(
    selectedId !== null && filtered.some((item) => item.jobId === selectedId)
      ? selectedId
      : (filtered[0]?.jobId ?? null),
  );

  let selectedItem = $derived(
    filtered.find((item) => item.jobId === effectiveSelectedId) ?? null,
  );

  let selectedPosition = $derived(
    selectedItem ? filtered.findIndex((item) => item.jobId === selectedItem?.jobId) + 1 : 0,
  );

  function dayKey(date: Date): string {
    return `${date.getFullYear()}-${date.getMonth()}-${date.getDate()}`;
  }

  function localDayNumber(date: Date): number {
    return Math.floor(Date.UTC(date.getFullYear(), date.getMonth(), date.getDate()) / 86_400_000);
  }

  function isValidDate(date: Date): boolean {
    return !Number.isNaN(date.getTime());
  }

  function dateFromIso(iso: string): Date {
    return new Date(iso);
  }

  function formatKicker(date: Date, now: Date): string {
    const options: Intl.DateTimeFormatOptions =
      date.getFullYear() === now.getFullYear()
        ? { month: "short", day: "numeric" }
        : { month: "short", day: "numeric", year: "numeric" };
    return new Intl.DateTimeFormat(undefined, options).format(date);
  }

  function dayTitle(date: Date, now: Date): string {
    const difference = localDayNumber(now) - localDayNumber(date);
    if (difference === 0) return "Today";
    if (difference === 1) return "Yesterday";
    return new Intl.DateTimeFormat(undefined, { weekday: "long" }).format(date);
  }

  function groupStatus(groupItems: GalleryItem[]): DayStatus {
    if (groupItems.every((item) => item.state === "uploaded")) {
      return { ok: true, label: "All backed up", icon: "check" };
    }
    if (groupItems.some((item) => item.state === "failed")) {
      return { ok: false, label: "Needs attention", icon: "alert" };
    }
    if (groupItems.some((item) => item.state === "uploading")) {
      return { ok: false, label: "Uploading…", icon: "clock" };
    }
    if (groupItems.some((item) => item.state === "canceled")) {
      return { ok: false, label: "Canceled", icon: "x" };
    }
    return { ok: false, label: "Pending upload", icon: "clock" };
  }

  let timelineGroups = $derived.by((): TimelineGroup[] => {
    const map = new Map<string, GalleryItem[]>();
    for (const item of visibleItems) {
      const date = dateFromIso(item.imageCreatedAt);
      const safeDate = isValidDate(date) ? date : new Date(0);
      const key = dayKey(safeDate);
      const existing = map.get(key);
      if (existing) existing.push(item);
      else map.set(key, [item]);
    }
    const now = new Date();
    const groups: TimelineGroup[] = [];
    for (const [key, groupItems] of map) {
      const date = dateFromIso(groupItems[0].imageCreatedAt);
      const safeDate = isValidDate(date) ? date : new Date(0);
      const hasFeature = groupItems.length >= 3;
      groups.push({
        key,
        kicker: formatKicker(safeDate, now),
        title: dayTitle(safeDate, now),
        items: groupItems,
        featured: hasFeature ? groupItems[0] : null,
        rest: hasFeature ? groupItems.slice(1) : groupItems,
        status: groupStatus(groupItems),
        today: localDayNumber(now) - localDayNumber(safeDate) === 0,
      });
    }
    return groups;
  });

  function preserveSelection() {
    selectedId = effectiveSelectedId;
  }

  function selectFilter(next: GalleryFilter) {
    if (filter === next) return;
    preserveSelection();
    filter = next;
    visibleLimit = PAGE_SIZE;
  }

  function scheduleQuery(value: string) {
    if (queryTimer !== undefined) window.clearTimeout(queryTimer);
    const normalized = value.trim().toLowerCase();
    if (!normalized) {
      queryTimer = undefined;
      appliedQuery = "";
      return;
    }
    queryTimer = window.setTimeout(() => {
      queryTimer = undefined;
      appliedQuery = normalized;
    }, 120);
  }

  function handleQueryInput(event: Event) {
    preserveSelection();
    query = (event.currentTarget as HTMLInputElement).value;
    visibleLimit = PAGE_SIZE;
    scheduleQuery(query);
  }

  function clearQuery() {
    preserveSelection();
    if (queryTimer !== undefined) {
      window.clearTimeout(queryTimer);
      queryTimer = undefined;
    }
    query = "";
    appliedQuery = "";
    visibleLimit = PAGE_SIZE;
  }

  onDestroy(() => {
    if (queryTimer !== undefined) window.clearTimeout(queryTimer);
  });

  function toggleSort() {
    preserveSelection();
    sortOrder = sortOrder === "newest" ? "oldest" : "newest";
    visibleLimit = PAGE_SIZE;
  }

  function setViewMode(next: GalleryMode) {
    if (viewMode === next) return;
    preserveSelection();
    viewMode = next;
    try {
      window.localStorage.setItem(VIEW_STORAGE_KEY, next);
    } catch {
      // The selected view still applies for this session.
    }
  }

  function selectItem(jobId: number) {
    selectedId = jobId;
  }

  function loadMore() {
    const needsServerPage =
      allItems.length < totalCount &&
      (visibleLimit + PAGE_SIZE >= allItems.length || visibleItems.length >= filtered.length);
    visibleLimit += PAGE_SIZE;
    if (needsServerPage) onLoadMore?.();
  }

  function previewVersion(item: GalleryItem): string {
    return item.imageModifiedAt ?? item.imageCreatedAt;
  }

  function resetLightboxImage() {
    lightboxFallback = false;
    lightboxFailed = false;
  }

  async function openLightbox() {
    if (!selectedItem) return;
    lightboxReturnFocus =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    resetLightboxImage();
    lightboxOpen = true;
    await tick();
    lightboxCloseButton?.focus();
  }

  function closeLightbox() {
    if (!lightboxOpen) return;
    lightboxOpen = false;
    resetLightboxImage();
    const target = lightboxReturnFocus;
    lightboxReturnFocus = null;
    target?.focus();
  }

  function lightboxImageSrc(item: GalleryItem): string {
    if (lightboxFailed) return "";
    if (lightboxFallback || !gallerySupportsFullResolution(item)) {
      return galleryImageUrl(item);
    }
    return galleryFullImageUrl(item);
  }

  function handleLightboxImageError(item: GalleryItem) {
    if (!lightboxFallback && gallerySupportsFullResolution(item)) {
      lightboxFallback = true;
      return;
    }
    lightboxFailed = true;
  }

  function navigateLightbox(direction: -1 | 1) {
    if (!selectedItem || filtered.length < 2) return;
    const index = filtered.findIndex((item) => item.jobId === selectedItem?.jobId);
    if (index < 0) return;
    const next = filtered[(index + direction + filtered.length) % filtered.length];
    if (!next) return;
    selectedId = next.jobId;
    resetLightboxImage();
  }

  function handleWindowKeydown(event: KeyboardEvent) {
    if (!lightboxOpen) return;
    if (event.key === "Escape") {
      event.preventDefault();
      closeLightbox();
    } else if (event.key === "ArrowLeft") {
      event.preventDefault();
      navigateLightbox(-1);
    } else if (event.key === "ArrowRight") {
      event.preventDefault();
      navigateLightbox(1);
    }
  }

  function lightboxCaption(item: GalleryItem): string {
    if (!gallerySupportsFullResolution(item)) {
      return `Showing the generated JPEG preview for ${formatLabel(item.fileName)}.`;
    }
    if (lightboxFallback) {
      return "Showing the thumbnail because the full-size image could not be loaded.";
    }
    return `Full-size preview · ${dimensions(item) || formatLabel(item.fileName)}`;
  }

  function sourceIcon(item: GalleryItem): string {
    return item.isSteam ? "gamepad" : item.isNvidia ? "camera" : "folder";
  }

  function sourceKind(item: GalleryItem): "steam" | "nvidia" | "folder" {
    return item.isSteam ? "steam" : item.isNvidia ? "nvidia" : "folder";
  }

  function sourceTag(item: GalleryItem): string {
    return item.isSteam ? "Steam" : item.isNvidia ? "NVIDIA" : "Folder";
  }

  function dimensions(item: GalleryItem): string {
    return item.width && item.height ? `${item.width} × ${item.height}` : "";
  }

  function formatLabel(fileName: string): string {
    const match = /\.([a-z0-9]+)$/i.exec(fileName);
    return match ? match[1].toUpperCase() : "IMAGE";
  }

  function originalFolder(item: GalleryItem): string {
    if (item.isSteam) return "Steam library";
    if (item.isNvidia) return `${item.title} · NVIDIA gallery`;
    return item.configName;
  }

  function stateMeta(state: string): { label: string; tone: StateTone; icon: string } {
    switch (state) {
      case "uploaded":
        return { label: "Uploaded", tone: "green", icon: "check" };
      case "uploading":
        return { label: "Uploading", tone: "blue", icon: "clock" };
      case "retry_wait":
        return { label: "Retrying", tone: "amber", icon: "clock" };
      case "failed":
        return { label: "Failed", tone: "red", icon: "alert" };
      case "canceled":
        return { label: "Canceled", tone: "neutral", icon: "x" };
      case "queued":
      default:
        return { label: "Queued", tone: "neutral", icon: "clock" };
    }
  }

  function formatCapturedLong(iso: string): string {
    const date = dateFromIso(iso);
    if (!isValidDate(date)) return "";
    const now = new Date();
    const difference = localDayNumber(now) - localDayNumber(date);
    const datePart =
      difference === 0
        ? "Today"
        : difference === 1
          ? "Yesterday"
          : new Intl.DateTimeFormat(undefined, {
              month: "short",
              day: "numeric",
              year: date.getFullYear() === now.getFullYear() ? undefined : "numeric",
            }).format(date);
    const time = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" }).format(date);
    return `${datePart}, ${time}`;
  }

  function captureBadge(iso: string): string {
    const date = dateFromIso(iso);
    if (!isValidDate(date)) return "";
    const now = new Date();
    const delta = Math.max(0, now.getTime() - date.getTime());
    const hour = 3_600_000;
    const day = 86_400_000;
    if (delta < 60_000) return "just now";
    if (delta < hour) return `${Math.floor(delta / 60_000)} min ago`;
    if (delta < day) return `${Math.floor(delta / hour)} hr ago`;
    const difference = localDayNumber(now) - localDayNumber(date);
    if (difference === 1) return "Yesterday";
    return new Intl.DateTimeFormat(undefined, {
      month: "short",
      day: "numeric",
      year: date.getFullYear() === now.getFullYear() ? undefined : "numeric",
    }).format(date);
  }
</script>

{#snippet media(item: GalleryItem, allowRetry: boolean)}
  <PreviewImage
    src={galleryImageUrl(item)}
    version={previewVersion(item)}
    alt={`${item.title} — ${item.fileName}`}
    loading="lazy"
  >
    {#snippet fallback(retry: RetryPreview)}
      <span class="gallery-image-fallback {sourceKind(item)}">
        <Icon name={sourceIcon(item)} size={28} />
        <span>Preview unavailable</span>
        {#if allowRetry}
          <button
            class="text-link gallery-preview-retry"
            type="button"
            onclick={(event) => {
              event.stopPropagation();
              retry();
            }}
          >
            Retry preview
          </button>
        {/if}
      </span>
    {/snippet}
  </PreviewImage>
{/snippet}

<svelte:window onkeydown={handleWindowKeydown} />

{#if loading && items === null}
  <section class="panel gallery-state" aria-live="polite">
    <span class="spinner large"></span>
    <strong>Loading screenshots…</strong>
    <p>Reading your gallery and image capture dates.</p>
  </section>
{:else if error && items === null}
  <section class="panel gallery-state error">
    <span class="empty-icon state-error-icon"><Icon name="alert" size={22} /></span>
    <strong>Could not load the gallery</strong>
    <p>{error}</p>
    <button class="button primary small" type="button" onclick={onRefresh}>
      <Icon name="refresh" size={14} /> Try again
    </button>
  </section>
{:else if allItems.length === 0}
  <section class="panel gallery-state">
    <span class="empty-icon"><Icon name="image" size={24} /></span>
    <strong>No screenshots yet</strong>
    <p>New screenshots picked up from your folders and game integrations will appear here.</p>
    <button class="button primary small" type="button" onclick={onAddSource}>
      <Icon name="plus" size={15} /> Add a source
    </button>
  </section>
{:else}
  {#if error}
    <div class="banner warning gallery-error-banner" role="status">
      <Icon name="alert" size={17} />
      <div class="banner-copy">
        <strong>Could not refresh the gallery.</strong>
        <span>{error}</span>
      </div>
      <button class="button ghost small" type="button" onclick={onRefresh} disabled={loading}>Retry</button>
    </div>
  {/if}

  <section class="gallery-status-strip" aria-label="Backup status">
    <div class="gallery-status-lead">
      <span class="gallery-status-icon {statusStrip.tone}">
        <Icon name={statusStrip.icon} size={17} />
      </span>
      <div>
        <strong>{statusStrip.title}</strong>
        <span>{statusStrip.detail}</span>
      </div>
    </div>
    <div class="gallery-status-items">
      <span class="gallery-status-item">
        <Icon name="queue" size={14} /><b>{queue.uploading + queue.waiting}</b> in queue
      </span>
      <span class="gallery-status-item">
        <Icon name="clock" size={14} />{latestUpload ? `Last upload ${relativeTime(latestUpload)}` : "No uploads yet"}
      </span>
      <span class="gallery-status-item">
        <Icon name="drive" size={14} />{accountStrip}
      </span>
      {#if statusStrip.action === "sources"}
        <button class="text-link" type="button" onclick={onNavigateSources}>
          Review sources <Icon name="arrow" size={13} />
        </button>
      {:else if statusStrip.action === "activity"}
        <button class="text-link" type="button" onclick={onNavigateActivity}>
          Review activity <Icon name="arrow" size={13} />
        </button>
      {/if}
    </div>
  </section>

  <div class="gallery-toolbar final-toolbar">
    <div class="gallery-chips" role="group" aria-label="Filter screenshots">
      {#each FILTERS as option (option.id)}
        <button
          class="gallery-chip {filter === option.id ? 'active' : ''}"
          type="button"
          aria-pressed={filter === option.id}
          onclick={() => selectFilter(option.id)}
        >
          {option.label}
          <span class="gallery-chip-count">{counts[option.id]}</span>
        </button>
      {/each}
    </div>
    <div class="gallery-tools">
      <div class="search-box gallery-search">
        <Icon name="search" size={14} />
        <input
          type="search"
          value={query}
          oninput={handleQueryInput}
          placeholder="Search game or file…"
          aria-label="Search screenshots"
        />
        {#if query}
          <button class="search-clear" type="button" aria-label="Clear search" onclick={clearQuery}>
            <Icon name="x" size={13} />
          </button>
        {/if}
      </div>
      <div class="view-switch labeled" role="group" aria-label="Gallery view">
        <button
          class="view-choice {viewMode === 'timeline' ? 'active' : ''}"
          type="button"
          aria-pressed={viewMode === "timeline"}
          onclick={() => setViewMode("timeline")}
        >
          <Icon name="clock" size={13} /> Timeline
        </button>
        <button
          class="view-choice {viewMode === 'grid' ? 'active' : ''}"
          type="button"
          aria-pressed={viewMode === "grid"}
          onclick={() => setViewMode("grid")}
        >
          <Icon name="grid" size={13} /> Grid
        </button>
      </div>
      <button
        class="sort-button"
        type="button"
        onclick={toggleSort}
        title="Sorted by image capture time. Click to reverse."
      >
        {sortOrder === "newest" ? "Newest first" : "Oldest first"}
        <Icon name="chevron" size={12} />
      </button>
    </div>
  </div>

  <div class="gallery-layout final-timeline-layout">
    {#if viewMode === "timeline"}
      <div class="final-timeline-column">
        {#if visibleItems.length === 0}
          <div class="panel panel-empty gallery-filter-empty">
            <span class="empty-icon"><Icon name="search" size={21} /></span>
            <strong>No screenshots match these filters</strong>
            <p>Try another search or choose a different source.</p>
          </div>
        {:else}
          {#each timelineGroups as group (group.key)}
            <section class="timeline-group" aria-label={`${group.title}, ${group.kicker}`}>
              <div class="timeline-rail {group.today ? '' : 'yesterday'}">
                <div class="day-kicker">{group.kicker}</div>
                <div class="day-title">{group.title}</div>
                <div class="day-count">{group.items.length} {group.items.length === 1 ? "capture" : "captures"}</div>
                <div class="day-backup {group.status.ok ? '' : 'pending'}">
                  <Icon name={group.status.icon} size={10} /> {group.status.label}
                </div>
              </div>
              <div class="timeline-mosaic {group.featured ? '' : 'few'} {group.rest.length === 1 && !group.featured ? 'single' : ''}">
                {#if group.featured}
                  <button
                    type="button"
                    class="mosaic-card featured {effectiveSelectedId === group.featured.jobId ? 'selected' : ''}"
                    title={group.featured.fileName}
                    onclick={() => selectItem(group.featured!.jobId)}
                  >
                    {@render media(group.featured, false)}
                    <span class="source-pill {sourceKind(group.featured)}">
                      <Icon name={sourceIcon(group.featured)} size={11} />{sourceTag(group.featured)}
                    </span>
                    {#if effectiveSelectedId === group.featured.jobId}
                      <span class="selected-check"><Icon name="check" size={13} /></span>
                    {/if}
                    <span class="mosaic-caption">
                      <span>
                        <strong>{group.featured.title}</strong>
                        <span>{group.featured.fileName}</span>
                        <span class="featured-meta-row">
                          <span class="featured-tags">
                            <b>{group.featured.configName}</b>
                            {#if dimensions(group.featured)}<b>{dimensions(group.featured)}</b>{/if}
                            <b>{formatBytes(group.featured.bytesTotal)}</b>
                          </span>
                        </span>
                      </span>
                      <span class="featured-time">{formatCapturedLong(group.featured.imageCreatedAt)}</span>
                    </span>
                  </button>
                {/if}
                {#each group.rest as item (item.jobId)}
                  <button
                    type="button"
                    class="mosaic-card {effectiveSelectedId === item.jobId ? 'selected' : ''}"
                    title={item.fileName}
                    onclick={() => selectItem(item.jobId)}
                  >
                    {@render media(item, false)}
                    <span class="source-pill {sourceKind(item)}">
                      <Icon name={sourceIcon(item)} size={11} />{sourceTag(item)}
                    </span>
                    {#if effectiveSelectedId === item.jobId}
                      <span class="selected-check"><Icon name="check" size={13} /></span>
                    {/if}
                    <span class="small-caption">
                      <strong>{item.title}</strong>
                      <span>{captureBadge(item.imageCreatedAt)} · {formatBytes(item.bytesTotal)}</span>
                    </span>
                  </button>
                {/each}
              </div>
            </section>
          {/each}
        {/if}
        <div class="timeline-footnote">
          <span>
            Showing {visibleItems.length} of {filtered.length} {filtered.length === 1 ? "screenshot" : "screenshots"}{#if totalCount > allItems.length}
              (loaded {allItems.length} of {totalCount} total){/if} · Sorted by capture time
          </span>
          {#if filtered.length > visibleItems.length || allItems.length < totalCount}
            <button class="text-link" type="button" onclick={loadMore} disabled={loadingMore}>
              {#if loadingMore}
                <span class="spinner tiny"></span> Loading…
              {:else}
                Load {Math.min(PAGE_SIZE, Math.max(filtered.length - visibleItems.length, PAGE_SIZE))} more
              {/if}
            </button>
          {/if}
        </div>
      </div>
    {:else}
      <div class="grid-column">
        {#if visibleItems.length === 0}
          <div class="panel panel-empty gallery-filter-empty">
            <span class="empty-icon"><Icon name="search" size={21} /></span>
            <strong>No screenshots match these filters</strong>
            <p>Try another search or choose a different source.</p>
          </div>
        {:else}
          <div class="photo-grid">
            {#each visibleItems as item (item.jobId)}
              <button
                type="button"
                class="photo-card {effectiveSelectedId === item.jobId ? 'selected' : ''}"
                title={item.fileName}
                onclick={() => selectItem(item.jobId)}
              >
                {@render media(item, false)}
                <span class="source-pill {sourceKind(item)}">
                  <Icon name={sourceIcon(item)} size={11} />{sourceTag(item)}
                </span>
                {#if effectiveSelectedId === item.jobId}
                  <span class="selected-check"><Icon name="check" size={13} /></span>
                {/if}
                <span class="card-caption">
                  <span class="card-caption-text">
                    <strong>{item.title}</strong>
                    <span>{item.fileName}</span>
                  </span>
                  <span class="card-time">{captureBadge(item.imageCreatedAt)}</span>
                </span>
              </button>
            {/each}
          </div>
        {/if}
        <div class="timeline-footnote">
          <span>
            Showing {visibleItems.length} of {filtered.length} {filtered.length === 1 ? "screenshot" : "screenshots"}{#if totalCount > allItems.length}
              (loaded {allItems.length} of {totalCount} total){/if} · Sorted by capture time
          </span>
          {#if filtered.length > visibleItems.length || allItems.length < totalCount}
            <button class="text-link" type="button" onclick={loadMore} disabled={loadingMore}>
              {#if loadingMore}
                <span class="spinner tiny"></span> Loading…
              {:else}
                Load {Math.min(PAGE_SIZE, Math.max(filtered.length - visibleItems.length, PAGE_SIZE))} more
              {/if}
            </button>
          {/if}
        </div>
      </div>
    {/if}

    {#if selectedItem}
      <aside class="inspector" aria-label="Screenshot details">
        <div class="inspector-media">
          {@render media(selectedItem, true)}
          <span class="source-pill {sourceKind(selectedItem)}">
            <Icon name={sourceIcon(selectedItem)} size={11} />{sourceTag(selectedItem)}
          </span>
          <span class="inspector-index">{selectedPosition} of {filtered.length}</span>
          <button
            class="inspector-zoom"
            type="button"
            aria-label={`View ${selectedItem.fileName} full size`}
            title="View full size"
            onclick={() => void openLightbox()}
          >
            <Icon name="expand" size={13} />
          </button>
        </div>
        <div class="inspector-body">
          <div class="inspector-title-row">
            <div>
              <h2 class="inspector-title">{selectedItem.fileName}</h2>
              <div class="inspector-game">{selectedItem.title} · {selectedItem.configName}</div>
            </div>
            <button
              class="icon-btn"
              type="button"
              title="Refresh gallery"
              aria-label="Refresh gallery"
              onclick={onRefresh}
              disabled={loading}
            >
              {#if loading}
                <span class="spinner tiny"></span>
              {:else}
                <Icon name="refresh" size={14} />
              {/if}
            </button>
          </div>
          <div class="inspector-status">
            <span class="mini-chip {stateMeta(selectedItem.state).tone}">
              <Icon name={stateMeta(selectedItem.state).icon} size={11} />{stateMeta(selectedItem.state).label}
            </span>
            {#if dimensions(selectedItem)}
              <span class="mini-chip neutral">{dimensions(selectedItem)}</span>
            {/if}
          </div>
          <div class="meta-list">
            <div class="meta-row">
              <span class="meta-row-label">Captured</span>
              <span class="meta-row-value">{formatCapturedLong(selectedItem.imageCreatedAt)}</span>
            </div>
            <div class="meta-row">
              <span class="meta-row-label">{selectedItem.state === "uploaded" ? "Uploaded" : "Last activity"}</span>
              <span class="meta-row-value">{fullDateTime(selectedItem.uploadedAt)}</span>
            </div>
            <div class="meta-row">
              <span class="meta-row-label">File size</span>
              <span class="meta-row-value">{formatBytes(selectedItem.bytesTotal)}</span>
            </div>
            <div class="meta-row">
              <span class="meta-row-label">Format</span>
              <span class="meta-row-value">{formatLabel(selectedItem.fileName)}</span>
            </div>
            <div class="meta-row">
              <span class="meta-row-label">Original folder</span>
              <span class="meta-row-value">{originalFolder(selectedItem)}</span>
            </div>
          </div>
          <div class="dest-box">
            <div class="dest-label"><Icon name="drive" size={12} /> Google Drive location</div>
            <div class="dest-path">{selectedItem.destination}</div>
          </div>
          {#if selectedItem.error}
            <div class="notice error inspector-notice" title={selectedItem.error}>
              <Icon name="alert" size={14} /><span>{selectedItem.error}</span>
            </div>
          {/if}
          <div class="inspector-actions">
            <button
              class="button primary small wide"
              type="button"
              onclick={() => onOpenDrive(selectedItem)}
              disabled={!selectedItem.remoteFileId}
              title={!selectedItem.remoteFileId ? "Upload this screenshot to Google Drive to open it there." : undefined}
            >
              <Icon name="external" size={14} /> Open in Google Drive
            </button>
            <button
              class="button secondary tiny-action"
              type="button"
              onclick={() => onCopyLink(selectedItem)}
              disabled={!selectedItem.remoteFileId}
              title={!selectedItem.remoteFileId ? "Upload this screenshot to Google Drive to copy its link." : undefined}
            >
              <Icon name="link" size={12} /> Copy link
            </button>
            <button class="button secondary tiny-action" type="button" onclick={() => onRevealFile(selectedItem)}>
              <Icon name="folder" size={12} /> Show file
            </button>
            <button class="button secondary tiny-action" type="button" onclick={() => void openLightbox()}>
              <Icon name="expand" size={12} /> View full size
            </button>
            <button class="button secondary tiny-action" type="button" onclick={() => onOpenFile(selectedItem)}>
              <Icon name="image" size={12} /> Open file
            </button>
          </div>
        </div>
      </aside>
    {:else}
      <aside class="inspector inspector-empty" aria-label="Screenshot details">
        <span class="empty-icon"><Icon name="image" size={21} /></span>
        <strong>No screenshot selected</strong>
        <p>Choose a screenshot to inspect its capture time, size, and Drive location.</p>
      </aside>
    {/if}
  </div>
{/if}

{#if lightboxOpen && selectedItem}
  <div
    class="lightbox-backdrop"
    role="presentation"
    onclick={(event) => {
      if (event.target === event.currentTarget) closeLightbox();
    }}
  >
    <div
      class="lightbox"
      role="dialog"
      aria-modal="true"
      aria-label={`Full-size preview of ${selectedItem.fileName}`}
      tabindex="-1"
    >
      <div class="lightbox-head">
        <div class="lightbox-title">
          <strong>{selectedItem.fileName}</strong>
          <span>{selectedItem.title} · {selectedItem.configName}</span>
        </div>
        <div class="lightbox-controls">
          <button
            class="icon-btn"
            type="button"
            aria-label="Previous screenshot"
            title="Previous screenshot (←)"
            onclick={() => navigateLightbox(-1)}
            disabled={filtered.length < 2}
          >
            <Icon name="chevron-left" size={16} />
          </button>
          <button
            class="icon-btn"
            type="button"
            aria-label="Next screenshot"
            title="Next screenshot (→)"
            onclick={() => navigateLightbox(1)}
            disabled={filtered.length < 2}
          >
            <Icon name="chevron-right" size={16} />
          </button>
          <button
            class="icon-btn lightbox-close"
            type="button"
            aria-label="Close full-size preview"
            title="Close (Esc)"
            onclick={closeLightbox}
            bind:this={lightboxCloseButton}
          >
            <Icon name="x" size={16} />
          </button>
        </div>
      </div>
      <div class="lightbox-stage">
        {#if lightboxFailed}
          <div class="lightbox-fallback" role="status">
            <Icon name="image" size={28} />
            <strong>Full-size preview unavailable</strong>
            <span>The local screenshot could not be loaded. It may have been moved or deleted.</span>
          </div>
        {:else}
          <img
            class="lightbox-image"
            src={lightboxImageSrc(selectedItem)}
            alt={`${selectedItem.title} — ${selectedItem.fileName}, full size`}
            decoding="async"
            draggable="false"
            onerror={() => handleLightboxImageError(selectedItem)}
          />
        {/if}
      </div>
      <div class="lightbox-foot">
        <span>{lightboxCaption(selectedItem)}</span>
        <span>{selectedPosition} of {filtered.length}</span>
      </div>
    </div>
  </div>
{/if}
