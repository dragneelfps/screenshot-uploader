import { convertFileSrc } from "@tauri-apps/api/core";
import type { AccountView, AppStatus, GalleryItem, QueueStats, UploadActivity } from "./types";

export type Tone = "green" | "blue" | "amber" | "red" | "neutral" | "accent";

export function formatBytes(bytes: number): string {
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

export function accountInitials(account: AccountView | null | undefined): string {
  if (!account) return "G";
  const label = account.displayName || account.email || "G";
  const words = label
    .replace(/@.*/, "")
    .split(/[\s._-]+/)
    .filter(Boolean);
  if (words.length === 0) return label.slice(0, 2).toUpperCase();
  if (words.length === 1) return words[0].slice(0, 2).toUpperCase();
  return `${words[0][0]}${words[words.length - 1][0]}`.toUpperCase();
}

export function filePathStem(path: string): string {
  const normalized = path.replace(/[\\/]+$/, "");
  const parts = normalized.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? "";
}

export function summarizeQueues(status: AppStatus): {
  uploading: number;
  waiting: number;
  queued: number;
  retryWait: number;
  failed: number;
  canceled: number;
  uploaded: number;
} {
  const totals = { uploading: 0, waiting: 0, queued: 0, retryWait: 0, failed: 0, canceled: 0, uploaded: 0 };
  const add = (queue: QueueStats) => {
    totals.uploading += queue.uploading;
    totals.queued += queue.queued;
    totals.retryWait += queue.retryWait;
    totals.waiting += queue.queued + queue.retryWait;
    totals.failed += queue.failed;
    totals.canceled += queue.canceled;
    totals.uploaded += queue.uploaded;
  };
  for (const view of status.configs) add(view.queue);
  if (status.steam.enabled) add(status.steam.queue);
  if (status.nvidia.enabled) add(status.nvidia.queue);
  return totals;
}

export function countConnectedTargets(status: AppStatus): number {
  let count = 0;
  for (const view of status.configs) {
    if (view.authReady || view.connected) count += 1;
  }
  if (status.steam.authReady || status.steam.connected) count += 1;
  if (status.nvidia.authReady || status.nvidia.connected) count += 1;
  return count;
}

export function summarizeSources(status: AppStatus): {
  enabled: number;
  configured: number;
  connected: number;
  issues: number;
  detectedIntegrations: number;
} {
  let enabled = 0;
  let connected = 0;
  let issues = 0;

  for (const view of status.configs) {
    if (!view.config.enabled) continue;
    enabled += 1;
    if (view.authReady) connected += 1;
    if (!view.authReady || view.runtimeError || view.queue.failed > 0) issues += 1;
  }

  if (status.steam.enabled) {
    enabled += 1;
    if (status.steam.authReady) connected += 1;
    if (
      !status.steam.authReady ||
      !status.steam.configId ||
      status.steam.needsAccount ||
      status.steam.runtimeError ||
      status.steam.queue.failed > 0
    ) {
      issues += 1;
    }
  }

  if (status.nvidia.enabled) {
    enabled += 1;
    if (status.nvidia.authReady) connected += 1;
    if (
      !status.nvidia.authReady ||
      !status.nvidia.configId ||
      status.nvidia.runtimeError ||
      status.nvidia.queue.failed > 0
    ) {
      issues += 1;
    }
  }

  return {
    enabled,
    configured:
      status.configs.length +
      (status.steam.available || status.steam.enabled ? 1 : 0) +
      (status.nvidia.available || status.nvidia.enabled ? 1 : 0),
    connected,
    issues,
    detectedIntegrations: (status.steam.available ? 1 : 0) + (status.nvidia.available ? 1 : 0),
  };
}

export function sortActivity(activity: UploadActivity[]): UploadActivity[] {
  return [...activity].sort((a, b) => {
    const at = Date.parse(a.updatedAt);
    const bt = Date.parse(b.updatedAt);
    if (Number.isFinite(at) && Number.isFinite(bt) && at !== bt) return bt - at;
    return b.jobId - a.jobId;
  });
}

export function stateInfo(state: string): { label: string; tone: Tone } {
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

export function progressPercent(item: UploadActivity): number {
  if (item.state === "uploaded") return 100;
  if (item.state !== "uploading" && item.state !== "retry_wait" && item.state !== "failed") return 0;
  if (item.bytesTotal <= 0) return 0;
  return Math.max(0, Math.min(100, Math.round((item.bytesUploaded / item.bytesTotal) * 100)));
}

export function isIndeterminate(item: UploadActivity): boolean {
  return item.state === "uploading" && item.bytesTotal <= 0;
}

export function progressText(item: UploadActivity): string {
  const percent = progressPercent(item);
  switch (item.state) {
    case "uploaded":
      return item.bytesTotal > 0 ? formatBytes(item.bytesTotal) : "Complete";
    case "uploading":
      if (item.bytesTotal > 0) {
        return `${formatBytes(item.bytesUploaded)} of ${formatBytes(item.bytesTotal)}`;
      }
      return "Preparing upload…";
    case "retry_wait":
      if (item.bytesTotal > 0 && item.bytesUploaded > 0) {
        return `Paused at ${percent}%`;
      }
      return "Waiting to retry";
    case "failed":
      if (item.bytesTotal > 0) {
        return `${formatBytes(item.bytesUploaded)} of ${formatBytes(item.bytesTotal)}`;
      }
      return "Upload failed";
    case "canceled":
      return "Canceled";
    case "queued":
    default:
      return item.bytesTotal > 0 ? formatBytes(item.bytesTotal) : "Waiting in queue";
  }
}

export function folderHint(relativePath: string): string {
  const normalized = relativePath.replace(/\\/g, "/");
  const index = normalized.lastIndexOf("/");
  return index > 0 ? normalized.slice(0, index) : "";
}

export function relativeTime(iso: string | null): string {
  if (!iso) return "";
  const date = new Date(iso);
  const time = date.getTime();
  if (Number.isNaN(time)) return "";
  const delta = Math.max(0, Date.now() - time);
  const minute = 60_000;
  const hour = 60 * minute;
  const day = 24 * hour;
  if (delta < minute) return "just now";
  if (delta < hour) return `${Math.floor(delta / minute)} min ago`;
  if (delta < day) return `${Math.floor(delta / hour)} hr ago`;
  if (delta < day * 2) return "yesterday";
  return date.toLocaleDateString(undefined, { day: "numeric", month: "short" });
}

export function fullDateTime(iso: string | null): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  return date.toLocaleString(undefined, {
    day: "numeric",
    month: "short",
    year: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

const THUMBNAIL_THEMES = [
  { bg: "linear-gradient(145deg,#4e5f91,#a16688 58%,#dca67d)", land: "#2c3859", sun: "#ffe0a6" },
  { bg: "linear-gradient(145deg,#172f4e,#346380 55%,#59aaa2)", land: "#132a3c", sun: "#a9ffe4" },
  { bg: "linear-gradient(145deg,#806d59,#c3a67e 54%,#617a80)", land: "#3f4d4e", sun: "#fff1cd" },
  { bg: "linear-gradient(145deg,#352d58,#784a76 55%,#b07970)", land: "#241e3b", sun: "#ffd7bd" },
  { bg: "linear-gradient(145deg,#22525a,#4f927f 55%,#d2a26e)", land: "#17373d", sun: "#fff0c4" },
  { bg: "linear-gradient(145deg,#4e486d,#7c73aa 55%,#d19a9c)", land: "#2c2949", sun: "#ffe2e7" },
];

function hashString(value: string): number {
  let hash = 0;
  for (let i = 0; i < value.length; i += 1) {
    hash = (hash * 31 + value.charCodeAt(i)) | 0;
  }
  return Math.abs(hash);
}

export function galleryImageUrl(item: GalleryItem): string {
  const base = convertFileSrc(String(item.jobId), "gallery");
  const version = encodeURIComponent(item.imageModifiedAt ?? item.imageCreatedAt);
  return `${base}?thumb=1&v=${version}`;
}

export function gallerySupportsFullResolution(item: Pick<GalleryItem, "fileName">): boolean {
  const extension = /\.([a-z0-9]+)$/i.exec(item.fileName)?.[1]?.toLowerCase() ?? "";
  return extension !== "tif" && extension !== "tiff";
}

export function galleryFullImageUrl(item: GalleryItem): string {
  const base = convertFileSrc(String(item.jobId), "gallery");
  const version = encodeURIComponent(item.imageModifiedAt ?? item.imageCreatedAt);
  return `${base}?v=${version}`;
}

export function activityImageUrl(item: Pick<UploadActivity, "jobId" | "updatedAt">): string {
  const base = convertFileSrc(String(item.jobId), "gallery");
  const version = encodeURIComponent(item.updatedAt);
  return `${base}?thumb=1&v=${version}`;
}

export function thumbnailStyle(item: UploadActivity): string {
  const theme = THUMBNAIL_THEMES[hashString(`${item.fileName}-${item.jobId}`) % THUMBNAIL_THEMES.length];
  const blend = item.isSteam
    ? "linear-gradient(145deg,#1d334b,#2c5a78 55%,#55a29c)"
    : item.isNvidia
      ? "linear-gradient(145deg,#263622,#4d7b49 55%,#a6b875)"
      : theme.bg;
  const land = item.isSteam ? "#102436" : item.isNvidia ? "#1c2d1c" : theme.land;
  const sun = item.isSteam ? "#c4fff0" : item.isNvidia ? "#e9ffc9" : theme.sun;
  return `--thumb-bg:${blend};--thumb-land:${land};--thumb-sun:${sun};`;
}
