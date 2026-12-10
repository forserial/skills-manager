import type { GitBackupStatus } from "./tauri";

const STATUS_CHANGED = "backup-status-changed";
export const BACKUP_PUSH_FINISHED = "backup-push-finished";

export function publishBackupStatus(status: GitBackupStatus) {
  window.dispatchEvent(new CustomEvent(STATUS_CHANGED, { detail: status }));
}

export function onBackupStatusChanged(receive: (status: GitBackupStatus) => void) {
  const listener = (event: Event) => receive((event as CustomEvent<GitBackupStatus>).detail);
  window.addEventListener(STATUS_CHANGED, listener);
  return () => window.removeEventListener(STATUS_CHANGED, listener);
}
