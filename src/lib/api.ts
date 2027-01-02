import { invoke } from "@tauri-apps/api/core";
import type {
  AppStatus,
  ClearHistoryOutcome,
  ClearThumbnailsOutcome,
  Config,
  ConfigInput,
  ConnectOutcome,
  DownloadedUpdate,
  FolderPreview,
  GalleryPage,
  RevokeOutcome,
  UpdateStatus,
} from "./types";

export const api = {
  getStatus: () => invoke<AppStatus>("get_status"),
  getGallery: (offset = 0, limit = 500) =>
    invoke<GalleryPage>("get_gallery", { offset, limit }),
  openGalleryFile: (jobId: number) => invoke<void>("open_gallery_file", { jobId }),
  revealGalleryFile: (jobId: number) => invoke<void>("reveal_gallery_file", { jobId }),
  openGalleryInDrive: (jobId: number) => invoke<void>("open_gallery_in_drive", { jobId }),
  copyGalleryLink: (jobId: number) => invoke<void>("copy_gallery_link", { jobId }),
  addConfig: (input: ConfigInput) => invoke<Config>("add_config", { input }),
  updateConfig: (id: string, input: ConfigInput) => invoke<Config>("update_config", { id, input }),
  previewFolder: (
    localRoot: string,
    includeExtensions: string[],
    excludePatterns: string[],
  ) => invoke<FolderPreview>("preview_folder", { localRoot, includeExtensions, excludePatterns }),
  setEnabled: (id: string, enabled: boolean) => invoke<void>("set_enabled", { id, enabled }),
  deleteConfig: (id: string) => invoke<void>("delete_config", { id }),
  clearThumbnailCache: () => invoke<ClearThumbnailsOutcome>("clear_thumbnail_cache"),
  clearUploadHistory: () => invoke<ClearHistoryOutcome>("clear_upload_history"),
  retryConfig: (id: string) => invoke<void>("retry_config", { id }),
  retryJob: (jobId: number) => invoke<void>("retry_job", { jobId }),
  connectConfig: (id: string) => invoke<ConnectOutcome>("connect_config", { id }),
  disconnectConfig: (id: string) => invoke<void>("disconnect_config", { id }),
  revokeAccount: (accountId: string) => invoke<RevokeOutcome>("revoke_account", { accountId }),
  openDriveFolder: (id: string) => invoke<void>("open_drive_folder", { id }),
  setSteamAccount: (accountId: string | null) => invoke<void>("set_steam_account", { accountId }),
  setSteamEnabled: (enabled: boolean) => invoke<void>("set_steam_enabled", { enabled }),
  setSteamLookupOnline: (enabled: boolean) =>
    invoke<void>("set_steam_lookup_online", { enabled }),
  setSteamUser: (userId: string) => invoke<void>("set_steam_user", { userId }),
  setNvidiaAccount: (accountId: string | null) => invoke<void>("set_nvidia_account", { accountId }),
  setNvidiaEnabled: (enabled: boolean) => invoke<void>("set_nvidia_enabled", { enabled }),
  setNvidiaGalleryRoot: (galleryRoot: string | null) =>
    invoke<void>("set_nvidia_gallery_root", { galleryRoot }),
  pickFolder: () => invoke<string | null>("pick_folder"),
  checkForUpdates: () => invoke<UpdateStatus>("check_for_updates"),
  setAutoUpdateCheck: (enabled: boolean) =>
    invoke<void>("set_auto_update_check", { enabled }),
  downloadUpdate: () => invoke<DownloadedUpdate>("download_update"),
  openUpdateFolder: () => invoke<void>("open_update_folder"),
  openReleasePage: (url: string) => invoke<void>("open_release_page", { url }),
  openPrivacyPolicy: () => invoke<void>("open_privacy_policy"),
  openLog: () => invoke<void>("open_log"),
  getAutostart: () => invoke<boolean>("get_autostart"),
  setAutostart: (enabled: boolean) => invoke<boolean>("set_autostart", { enabled }),
  quitApp: () => invoke<void>("quit_app"),
};

export function errorMessage(error: unknown): string {
  if (typeof error === "string") return error;
  if (error instanceof Error) return error.message;
  try {
    return JSON.stringify(error);
  } catch {
    return "Unexpected error";
  }
}
