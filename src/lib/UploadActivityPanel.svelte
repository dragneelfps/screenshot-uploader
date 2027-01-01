<script lang="ts">
  import type { UploadActivity } from "./types";
  import Icon from "./Icon.svelte";

  let { activity }: { activity: UploadActivity[] } = $props();

  function stateInfo(state: string): { label: string; tone: string } {
    switch (state) {
      case "uploading":
        return { label: "Uploading", tone: "blue" };
      case "uploaded":
        return { label: "Uploaded", tone: "green" };
      case "retry_wait":
        return { label: "Retrying", tone: "amber" };
      case "failed":
        return { label: "Failed", tone: "red" };
      case "canceled":
        return { label: "Canceled", tone: "neutral" };
      case "queued":
      default:
        return { label: "Queued", tone: "neutral" };
    }
  }

  function percent(item: UploadActivity): number {
    if (item.state === "uploaded") return 100;
    if (item.state !== "uploading" && item.state !== "retry_wait" && item.state !== "failed") return 0;
    if (item.bytesTotal <= 0) return 0;
    return Math.max(0, Math.min(100, Math.round((item.bytesUploaded / item.bytesTotal) * 100)));
  }

  function isIndeterminate(item: UploadActivity): boolean {
    return item.state === "uploading" && item.bytesTotal <= 0;
  }

  function formatBytes(bytes: number): string {
    if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
    if (bytes < 1024) return `${Math.round(bytes)} B`;
    const units = ["KB", "MB", "GB", "TB"];
    let value = bytes / 1024;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
      value /= 1024;
      unit += 1;
    }
    const digits = value >= 100 ? 0 : value >= 10 ? 1 : 2;
    return `${value.toFixed(digits)} ${units[unit]}`;
  }

  function progressText(item: UploadActivity): string {
    switch (item.state) {
      case "uploaded":
        return item.bytesTotal > 0 ? `Complete · ${formatBytes(item.bytesTotal)}` : "Complete";
      case "uploading":
        if (item.bytesTotal > 0) {
          return `${percent(item)}% · ${formatBytes(item.bytesUploaded)} of ${formatBytes(item.bytesTotal)}`;
        }
        return "Preparing upload…";
      case "retry_wait":
        if (item.bytesTotal > 0 && item.bytesUploaded > 0) {
          return `Paused at ${percent(item)}% · retry scheduled`;
        }
        return "Waiting to retry";
      case "failed":
        if (item.bytesTotal > 0 && item.bytesUploaded > 0) {
          return `Stopped at ${percent(item)}%`;
        }
        return "Upload failed";
      case "canceled":
        return "Canceled";
      case "queued":
      default:
        return item.attempts > 0 ? "Waiting for another attempt" : "Waiting in queue";
    }
  }

  function folderHint(relativePath: string): string {
    const normalized = relativePath.replace(/\\/g, "/");
    const index = normalized.lastIndexOf("/");
    return index > 0 ? normalized.slice(0, index) : "";
  }
</script>

<section class="activity-panel" aria-label="Upload activity">
  <div class="activity-panel-head">
    <div>
      <h2>Upload activity</h2>
      <p>Live progress and recent status for individual files.</p>
    </div>
    <span class="activity-count">{activity.length} recent</span>
  </div>

  <div class="activity-list">
    {#each activity as item (item.jobId)}
      <div class="activity-row">
        <span class="activity-file-icon {item.isSteam ? 'steam' : item.isNvidia ? 'nvidia' : ''}">
          <Icon name={item.isSteam ? "gamepad" : item.isNvidia ? "camera" : "file"} size={17} />
        </span>
        <div class="activity-main">
          <div class="activity-top">
            <div class="activity-name">
              <strong title={item.relativePath}>{item.fileName}</strong>
              <span>
                {item.configName}{#if folderHint(item.relativePath)} · {folderHint(item.relativePath)}{/if}
              </span>
            </div>
            <span class="activity-status {stateInfo(item.state).tone}">
              <span class="status-dot"></span>{stateInfo(item.state).label}
            </span>
          </div>

          <div class="activity-progress-line">
            <div
              class="activity-progress"
              role="progressbar"
              aria-label={`Upload progress for ${item.fileName}`}
              aria-valuemin="0"
              aria-valuemax="100"
              aria-valuenow={percent(item)}
            >
              <span
                class="activity-progress-fill {stateInfo(item.state).tone} {isIndeterminate(item) ? 'indeterminate' : ''}"
                style={`width: ${isIndeterminate(item) ? 35 : percent(item)}%`}
              ></span>
            </div>
            <span class="activity-progress-text">{progressText(item)}</span>
          </div>

          {#if item.error}
            <div class="activity-error" title={item.error}>
              <Icon name="alert" size={13} />
              <span>{item.error}</span>
            </div>
          {/if}
        </div>
      </div>
    {/each}
  </div>
</section>
