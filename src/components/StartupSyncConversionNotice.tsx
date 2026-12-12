import { useEffect } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { takeStartupSyncConversion } from "../lib/tauri";

const TOAST_ID = "startup-sync-conversion";

/**
 * Says once per launch how many deployments the app converted to their sync
 * mode as it started, and for which agents (#653, #654). A link that became a
 * copy no longer follows library edits, so this is never silent. Renders
 * nothing; the backend hands the notice out only once.
 */
export function StartupSyncConversionNotice() {
  const { t } = useTranslation();

  useEffect(() => {
    takeStartupSyncConversion()
      .then((conversion) => {
        if (!conversion || conversion.converted === 0) return;
        const agents = conversion.agents
          .map(({ display_name, count }) => `${display_name} (${count})`)
          .join(", ");
        toast.info(t("settings.syncModeConverted", { count: conversion.converted, agents }), {
          id: TOAST_ID,
          duration: 10_000,
        });
      })
      .catch(() => {});
  }, [t]);

  return null;
}
