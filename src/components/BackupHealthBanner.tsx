import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router-dom";
import { BACKUP_PUSH_FINISHED, onBackupStatusChanged } from "../lib/backupStatusEvents";
import {
  gitBackupFetch, gitBackupStatus,
  type GitBackupStatus,
} from "../lib/tauri";
import { StatusBanner } from "./StatusBanner";

export function BackupHealthBanner() {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const [status, setStatus] = useState<GitBackupStatus | null>(null);
  const checkRemote = useRef(false);

  useEffect(() => {
    const stopStatus = onBackupStatusChanged((next) => {
      checkRemote.current = next?.upstream_health === "push_failed";
      setStatus(next);
    });
    const refresh = () => { void gitBackupStatus().catch(() => {}); };
    // Returning from a terminal can be the first indication of an external push.
    const check = () => {
      if (document.hidden) return;
      if (checkRemote.current) void gitBackupFetch().catch(() => {}).then(refresh);
      else refresh();
    };
    window.addEventListener(BACKUP_PUSH_FINISHED, refresh);
    window.addEventListener("focus", check);
    const unlisten = listen("backup-auto-completed", refresh);
    const timer = window.setInterval(() => { if (!document.hidden) refresh(); }, 60_000);
    refresh();
    return () => {
      window.clearInterval(timer);
      stopStatus();
      window.removeEventListener(BACKUP_PUSH_FINISHED, refresh);
      window.removeEventListener("focus", check);
      void unlisten.then((stop) => stop()).catch(() => {});
    };
  }, []);

  if (!status || (!status.last_push_error && status.upstream_health !== "push_failed")) return null;
  return (
    <StatusBanner
      compact
      tone="danger"
      title={t("backup.pushFailure.title")}
      description={status.commits_waiting == null
        ? t("backup.pushFailure.waitingUnknown")
        : t("backup.pushFailure.waiting", { count: status.commits_waiting })}
      actionLabel={t("backup.pushFailure.open")}
      onAction={() => navigate("/backup")}
    />
  );
}
