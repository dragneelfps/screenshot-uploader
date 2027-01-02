<script lang="ts">
  import type { UploadActivity } from "./types";
  import Icon from "./Icon.svelte";
  import PreviewImage from "./PreviewImage.svelte";
  import { activityImageUrl, folderHint, formatBytes, isIndeterminate, progressPercent, progressText, relativeTime, stateInfo, thumbnailStyle } from "./ui";

  let {
    items,
    totalCount,
    compact = false,
    live = false,
    onViewAll = undefined,
    title = "Recent activity",
    subtitle = "Live progress across all sources",
    emptyTitle = "No uploads yet",
    emptyDetail = "New images will appear here as soon as they are picked up.",
    showFooter = true,
    onRetry = undefined,
    onShowFile = undefined,
    busyJobs = {},
  }: {
    items: UploadActivity[];
    totalCount: number;
    compact?: boolean;
    live?: boolean;
    onViewAll?: (() => void) | undefined;
    title?: string;
    subtitle?: string;
    emptyTitle?: string;
    emptyDetail?: string;
    showFooter?: boolean;
    onRetry?: ((item: UploadActivity) => void) | undefined;
    onShowFile?: ((item: UploadActivity) => void) | undefined;
    busyJobs?: Record<number, boolean>;
  } = $props();

  function rowStatus(item: UploadActivity): string {
    if (item.state === "uploading" && item.bytesTotal > 0) {
      return `Uploading ${progressPercent(item)}%`;
    }
    return stateInfo(item.state).label;
  }

  function rowDetail(item: UploadActivity): string {
    if (item.state === "uploading" || item.state === "retry_wait") {
      return progressText(item);
    }
    const when = relativeTime(item.updatedAt);
    const base = item.state === "failed" && item.bytesTotal > 0 ? formatBytes(item.bytesTotal) : progressText(item);
    return [base, when].filter(Boolean).join(" · ");
  }

  function hasProgressBar(item: UploadActivity): boolean {
    if (item.state === "uploading" || item.state === "retry_wait") return true;
    return item.state === "failed" && item.bytesTotal > 0 && item.bytesUploaded > 0;
  }

  let viewItems = $derived(
    items.map((item) => ({
      ...item,
      tone: stateInfo(item.state).tone,
      hint: folderHint(item.relativePath),
      statusText: rowStatus(item),
      detailText: rowDetail(item),
      percent: progressPercent(item),
      indeterminate: isIndeterminate(item),
      showBar: hasProgressBar(item),
    })),
  );
</script>

<section class="panel activity-panel {compact ? 'compact' : ''}" aria-label="Upload activity">
  <div class="panel-head">
    <div>
      <div class="panel-title">{title}</div>
      <div class="panel-subtitle">{subtitle}</div>
    </div>
    <div class="panel-head-right">
      {#if live}
        <span class="live-label"><span class="dot"></span>LIVE</span>
      {/if}
      {#if onViewAll}
        <button class="text-link" type="button" onclick={onViewAll}>
          View all <Icon name="arrow" size={13} />
        </button>
      {/if}
    </div>
  </div>

  {#if items.length === 0}
    <div class="panel-empty">
      <span class="empty-icon"><Icon name="image" size={22} /></span>
      <strong>{emptyTitle}</strong>
      <p>{emptyDetail}</p>
    </div>
  {:else}
    <div class="activity-list">
      {#each viewItems as item (item.jobId)}
        <div class="activity-row">
          {#if item.sourceMissing}
            <span class="thumb" style={thumbnailStyle(item)} aria-hidden="true"></span>
          {:else}
            <PreviewImage
              src={activityImageUrl(item)}
              version={item.updatedAt}
              alt=""
              loading="lazy"
              wrapperClass="thumb actual"
            >
              {#snippet fallback(_retry: () => void)}
                <span class="thumb" style={thumbnailStyle(item)} aria-hidden="true"></span>
              {/snippet}
            </PreviewImage>
          {/if}
          <div class="activity-main">
            <span class="file-name" title={item.relativePath}>{item.fileName}</span>
            <span class="file-meta" title={`${item.configName}${item.hint ? ` · ${item.hint}` : ""}`}>
              {item.configName}{#if item.hint} · {item.hint}{/if}
            </span>
            {#if item.showBar}
              <div
                class="activity-progress"
                role="progressbar"
                aria-label={`Upload progress for ${item.fileName}`}
                aria-valuemin="0"
                aria-valuemax="100"
                aria-valuenow={item.percent}
              >
                <span
                  class="activity-progress-fill {item.tone} {item.indeterminate ? 'indeterminate' : ''}"
                  style={`width: ${item.indeterminate ? 35 : item.percent}%`}
                ></span>
              </div>
            {/if}
            {#if item.error}
              <div class="activity-error" title={item.error}>
                <Icon name="alert" size={13} />
                <span>{item.error}</span>
              </div>
            {/if}
          </div>
          <div class="activity-right">
            <span class="activity-state {item.tone}"><span class="status-dot"></span>{item.statusText}</span>
            <span class="activity-time" title={item.detailText}>{item.detailText}</span>
          </div>
          {#if (onShowFile && !item.sourceMissing) || (onRetry && item.canRetry)}
            <div class="activity-actions">
              {#if onRetry && item.canRetry}
                <button
                  class="text-link activity-action"
                  type="button"
                  onclick={() => onRetry?.(item)}
                  disabled={busyJobs[item.jobId] ?? false}
                  title={`Retry ${item.fileName}`}
                >
                  {#if busyJobs[item.jobId]}
                    <span class="spinner small"></span> Retrying…
                  {:else}
                    <Icon name="refresh" size={12} /> Retry
                  {/if}
                </button>
              {/if}
              {#if onShowFile && !item.sourceMissing}
                <button
                  class="text-link activity-action"
                  type="button"
                  onclick={() => onShowFile?.(item)}
                  title={`Show ${item.fileName} in file manager`}
                >
                  <Icon name="folder" size={12} /> Show file
                </button>
              {/if}
            </div>
          {/if}
        </div>
      {/each}
    </div>
    {#if showFooter}
      <div class="activity-footer">
        {totalCount} {totalCount === 1 ? "upload" : "uploads"} in recent history
      </div>
    {/if}
  {/if}
</section>
