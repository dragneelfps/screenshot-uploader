import type { AccountView } from "./types";

export function accountName(account: AccountView | null | undefined): string {
  if (!account) return "";
  return account.email || account.displayName || account.permissionId;
}

function formatBytes(value: number): string {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let size = value;
  let unit = 0;
  while (size >= 1024 && unit < units.length - 1) {
    size /= 1024;
    unit += 1;
  }
  return `${size >= 10 || unit === 0 ? size.toFixed(0) : size.toFixed(1)} ${units[unit]}`;
}

export function accountStorage(account: AccountView | null | undefined): string {
  if (!account || account.storageUsage == null) return "";
  if (account.storageLimit == null || account.storageLimit <= 0) {
    return `${formatBytes(account.storageUsage)} used`;
  }
  return `${formatBytes(account.storageUsage)} of ${formatBytes(account.storageLimit)} used`;
}

export function accountSummary(account: AccountView | null | undefined): string {
  if (!account) return "";
  const storage = accountStorage(account);
  return storage ? `${accountName(account)} · ${storage}` : accountName(account);
}
