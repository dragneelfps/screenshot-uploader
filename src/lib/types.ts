export type AppView = "gallery" | "activity" | "sources" | "settings";

export interface Config {
  id: string;
  name: string;
  localRoot: string;
  provider: string;
  remoteRoot: string;
  enabled: boolean;
  includeExtensions: string[];
  excludePatterns: string[];
  accountId: string | null;
  includeExisting: boolean;
  createdAt: string;
  updatedAt: string;
}

export interface ConfigInput {
  name: string;
  localRoot: string;
  remoteRoot: string;
  enabled: boolean;
  includeExtensions: string[];
  excludePatterns: string[];
  accountId: string | null;
  includeExisting: boolean;
}

export interface FolderPreview {
  fileCount: number;
  totalBytes: number;
}

export interface AccountView {
  permissionId: string;
  email: string;
  displayName: string;
  authStatus: string;
  storageLimit: number | null;
  storageUsage: number | null;
}

export interface QueueStats {
  queued: number;
  uploading: number;
  uploaded: number;
  retryWait: number;
  failed: number;
  canceled: number;
  lastError: string | null;
  lastSuccess: string | null;
}

export interface ActivityCounts {
  total: number;
  queued: number;
  uploading: number;
  uploaded: number;
  retryWait: number;
  failed: number;
  canceled: number;
}

export interface ConfigView {
  config: Config;
  connected: boolean;
  authReady: boolean;
  watcherActive: boolean;
  runtimeError: string | null;
  queue: QueueStats;
  account: AccountView | null;
}

export interface SteamAccount {
  id: string;
  accountName: string;
  personaName: string;
  mostRecent: boolean;
}

export interface SteamView {
  enabled: boolean;
  available: boolean;
  needsAccount: boolean;
  installationPath: string | null;
  screenshotsPath: string | null;
  accounts: SteamAccount[];
  selectedUserId: string | null;
  selectedAccountName: string | null;
  remoteRoot: string;
  configId: string | null;
  connected: boolean;
  authReady: boolean;
  watcherActive: boolean;
  runtimeError: string | null;
  discoveryError: string | null;
  queue: QueueStats;
  account: AccountView | null;
}

export interface NvidiaView {
  enabled: boolean;
  available: boolean;
  galleryRoot: string | null;
  gallerySource: string | null;
  manualRoot: string | null;
  remoteRoot: string;
  configId: string | null;
  connected: boolean;
  authReady: boolean;
  watcherActive: boolean;
  runtimeError: string | null;
  discoveryError: string | null;
  queue: QueueStats;
  account: AccountView | null;
}

export interface UploadActivity {
  jobId: number;
  configId: string;
  configName: string;
  fileName: string;
  relativePath: string;
  isSteam: boolean;
  isNvidia: boolean;
  state: "queued" | "uploading" | "uploaded" | "retry_wait" | "failed" | "canceled" | string;
  bytesUploaded: number;
  bytesTotal: number;
  attempts: number;
  error: string | null;
  updatedAt: string;
  sourceMissing: boolean;
  canRetry: boolean;
}

export interface GalleryItem {
  jobId: number;
  configId: string;
  configName: string;
  title: string;
  fileName: string;
  relativePath: string;
  isSteam: boolean;
  isNvidia: boolean;
  state: string;
  bytesTotal: number;
  width: number | null;
  height: number | null;
  imageCreatedAt: string;
  imageModifiedAt: string | null;
  uploadedAt: string;
  destination: string;
  remoteFileId: string | null;
  error: string | null;
}

export interface GalleryPage {
  items: GalleryItem[];
  total: number;
  offset: number;
  limit: number;
}

export interface AppStatus {
  running: boolean;
  oauthConfigured: boolean;
  credentialFallback: boolean;
  autoUpdateCheck: boolean;
  steamLookupOnline: boolean;
  updateStatus: UpdateStatus | null;
  configs: ConfigView[];
  steam: SteamView;
  nvidia: NvidiaView;
  activity: UploadActivity[];
  activityCounts: ActivityCounts;
  accounts: AccountView[];
}

export interface ConnectOutcome {
  usedFallback: boolean;
}

export interface RevokeOutcome {
  remoteRevoked: boolean;
  warning: string | null;
}

export interface ClearThumbnailsOutcome {
  removedFiles: number;
  freedBytes: number;
}

export interface ClearHistoryOutcome {
  removedJobs: number;
  removedThumbnails: number;
}

export interface UpdateStatus {
  currentVersion: string;
  latestVersion: string;
  updateAvailable: boolean;
  releaseUrl: string;
  installerName: string | null;
  downloadSize: number | null;
}

export interface UpdateDownloadProgress {
  downloadedBytes: number;
  totalBytes: number | null;
}

export interface DownloadedUpdate {
  version: string;
  fileName: string;
  path: string;
  bytes: number;
}

export interface Toast {
  id: number;
  kind: "success" | "error" | "warning" | "info";
  message: string;
}
