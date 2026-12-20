import { useState } from "react";
import { useNavigate } from "react-router-dom";
import {
  AlertTriangle,
  Gauge,
  Layers,
  Loader2,
  RefreshCw,
  WifiOff,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import { useOptionalApp } from "../../context/AppContext";
import type {
  PresetDriftHealthSummary,
  TargetPresetDriftSummaryItem,
} from "../../lib/healthApi";
import { reconcileTargetPresets } from "../../lib/presetBindingsApi";
import {
  notifyPresetBindingsChanged,
  resolveBoundTargetRoute,
} from "../../lib/presetStatus";

export interface PresetDriftCardProps {
  presetDrift: PresetDriftHealthSummary;
  locked: boolean;
  onActing: (acting: boolean) => void;
  onRefresh: () => Promise<void>;
}

export function PresetDriftCard({
  presetDrift,
  locked,
  onActing,
  onRefresh,
}: PresetDriftCardProps) {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const app = useOptionalApp();
  const [syncingTargetId, setSyncingTargetId] = useState<string | null>(null);

  const diagnostics = presetDrift.composition_diagnostics ?? [];
  const driftedTargets = presetDrift.drifted_targets ?? [];
  const hasInspectionError = Boolean(presetDrift.inspection_error);
  const hasOwnerIssues = hasInspectionError || diagnostics.length > 0;

  if (!hasOwnerIssues && driftedTargets.length === 0) {
    return null;
  }

  const handleSyncTarget = async (item: TargetPresetDriftSummaryItem) => {
    if (locked || syncingTargetId !== null || item.reachability !== "online") {
      return;
    }
    setSyncingTargetId(item.target_id);
    onActing(true);
    try {
      const result = await reconcileTargetPresets({
        targetId: item.target_id,
        pruneExtras: false,
      });
      await app?.refreshPresets?.();
      notifyPresetBindingsChanged();
      await onRefresh();

      const blockedCount = result.blocked.length + result.failed.length;
      const isCleanSuccess =
        result.ok && (result.status === "reconciled" || result.status === "in_sync");
      if (!isCleanSuccess) {
        if (blockedCount > 0) {
          toast.warning(
            t("presetBindings.toasts.reconcilePartial", {
              defaultValue:
                "Reconciled {{target}}: {{deployed}} deployed, {{removed}} removed, {{blocked}} blocked/failed.",
              target: item.target_display_name,
              deployed: result.deployed.length,
              removed: result.undeployed.length + result.pruned.length,
              blocked: blockedCount,
            })
          );
        } else {
          toast.warning(
            t("presetBindings.toasts.reconcileNotApplied", {
              defaultValue: "Sync did not run for {{target}}: {{reason}}",
              target: item.target_display_name,
              reason: result.status_reason || result.status,
            })
          );
        }
      } else {
        toast.success(
          t("presetBindings.toasts.reconciled", {
            defaultValue:
              "Synced {{target}}: {{deployed}} deployed, {{removed}} removed.",
            target: item.target_display_name,
            deployed: result.deployed.length,
            removed: result.undeployed.length + result.pruned.length,
          })
        );
      }
    } catch (err) {
      toast.error(
        getErrorMessage(err, t("presetBindings.toasts.reconcileFailed"))
      );
    } finally {
      setSyncingTargetId(null);
      onActing(false);
    }
  };

  return (
    <section
      data-testid="health-preset-drift-card"
      className={cn(
        "app-panel space-y-3 border bg-surface p-4",
        hasOwnerIssues ? "border-red-500/40" : "border-border"
      )}
    >
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="flex items-start gap-2.5">
          {hasOwnerIssues ? (
            <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-red-500" />
          ) : (
            <Layers className="mt-0.5 h-4 w-4 shrink-0 text-accent" />
          )}
          <div>
            <div className="flex flex-wrap items-center gap-2">
              <h2 className="text-[14px] font-semibold text-primary">
                {t("health.presetDrift.title", {
                  defaultValue: "Preset Bindings & Composition",
                })}
              </h2>
              {hasOwnerIssues ? (
                <span
                  data-testid="preset-drift-owner-badge"
                  className="rounded-full border border-red-500/30 bg-red-500/10 px-2 py-0.5 text-[11px] font-medium text-red-700 dark:text-red-300"
                >
                  {t("health.presetDrift.actionNeeded", {
                    defaultValue: "Action needed",
                  })}
                </span>
              ) : (
                <span
                  data-testid="preset-drift-info-badge"
                  className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] font-medium text-muted"
                >
                  {t("health.presetDrift.informational", {
                    defaultValue: "Informational",
                  })}
                </span>
              )}
            </div>
            <p className="mt-0.5 text-[12px] text-muted">
              {hasOwnerIssues
                ? t("health.presetDrift.ownerSubtitle", {
                    defaultValue:
                      "Preset composition diagnostics or inspection errors require review.",
                  })
                : t("health.presetDrift.driftSubtitle", {
                    defaultValue:
                      "{{drifted}} of {{bound}} bound target(s) have pending preset drift. Additive Sync preserves ad-hoc extras.",
                    drifted: presetDrift.drifted_targets_count,
                    bound: presetDrift.bound_targets_count,
                  })}
            </p>
          </div>
        </div>
      </div>

      {hasInspectionError && (
        <div
          data-testid="preset-drift-inspection-error"
          className="rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2.5 text-[12px]"
        >
          <p className="font-semibold text-red-700 dark:text-red-300">
            {t("health.presetDrift.inspectionErrorTitle", {
              defaultValue: "Preset inspection error",
            })}
          </p>
          <p className="mt-0.5 break-words font-mono text-[11px] text-secondary">
            {presetDrift.inspection_error}
          </p>
        </div>
      )}

      {diagnostics.length > 0 && (
        <div
          data-testid="preset-drift-composition-diagnostics"
          className="rounded-lg border border-amber-500/40 bg-amber-500/10 px-3 py-2.5 space-y-1.5 text-[12px]"
        >
          <p className="font-semibold text-amber-800 dark:text-amber-300">
            {t("health.presetDrift.compositionDiagnosticsTitle", {
              defaultValue: "Composition Diagnostics ({{count}})",
              count: diagnostics.length,
            })}
          </p>
          <ul className="space-y-1">
            {diagnostics.map((diag, idx) => (
              <li
                key={`${diag.preset_id}-${diag.kind}-${idx}`}
                className="break-words text-secondary"
              >
                <span className="rounded-full border border-amber-500/30 bg-surface px-1.5 py-0.5 font-mono text-[11px] font-medium text-amber-800 dark:text-amber-300">
                  {diag.kind}
                </span>{" "}
                <span className="font-medium text-primary">
                  {diag.preset_id}
                </span>
                {diag.included_preset_id ? ` → ${diag.included_preset_id}` : ""}
                {": "}
                <span>{diag.message}</span>
              </li>
            ))}
          </ul>
        </div>
      )}

      {driftedTargets.length > 0 && (
        <div className="space-y-1.5">
          <p className="text-[12px] font-medium text-secondary">
            {t("health.presetDrift.driftedTargetsTitle", {
              defaultValue: "Drifted Bound Targets ({{count}})",
              count: driftedTargets.length,
            })}
          </p>
          <ul className="space-y-1.5">
            {driftedTargets.map((item) => {
              const isOnline = item.reachability === "online";
              const isSyncing = syncingTargetId === item.target_id;
              return (
                <li
                  key={item.target_id}
                  data-testid={`health-drifted-target-${item.target_id}`}
                  className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-3 py-2 text-[12px]"
                >
                  <div className="min-w-0 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="font-medium text-primary">
                        {item.target_display_name}
                      </span>
                      {!isOnline && (
                        <span className="inline-flex items-center gap-1 rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[11px] text-muted">
                          <WifiOff className="h-3 w-3" />
                          {t("presetBindings.status.offline", {
                            defaultValue: "Offline",
                          })}
                        </span>
                      )}
                    </div>
                    <div className="flex flex-wrap items-center gap-1.5 text-[11px] tabular-nums">
                      {item.missing_count > 0 && (
                        <span className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 font-medium text-amber-700 dark:text-amber-300">
                          {t("presetBindings.status.missing", {
                            defaultValue: "{{count}} missing",
                            count: item.missing_count,
                          })}
                        </span>
                      )}
                      {item.excluded_present_count > 0 && (
                        <span className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 font-medium text-amber-700 dark:text-amber-300">
                          {t("presetBindings.status.excludedDeployed", {
                            defaultValue: "{{count}} excluded deployed",
                            count: item.excluded_present_count,
                          })}
                        </span>
                      )}
                      {item.blocked_count > 0 && (
                        <span className="rounded-full border border-red-500/30 bg-red-500/10 px-2 py-0.5 font-medium text-red-700 dark:text-red-300">
                          {t("presetBindings.status.blocked", {
                            defaultValue: "{{count}} blocked",
                            count: item.blocked_count,
                          })}
                        </span>
                      )}
                      {item.ad_hoc_extra_count > 0 && (
                        <span className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-secondary">
                          {t("presetBindings.status.adHoc", {
                            defaultValue: "+{{count}} ad-hoc",
                            count: item.ad_hoc_extra_count,
                          })}
                        </span>
                      )}
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5">
                    <button
                      type="button"
                      data-testid={`health-sync-target-${item.target_id}`}
                      disabled={locked || !isOnline || syncingTargetId !== null}
                      onClick={() => void handleSyncTarget(item)}
                      className="inline-flex items-center gap-1 rounded-md border border-accent-border bg-accent-dark px-2.5 py-1 text-[11px] font-medium text-white transition-colors hover:bg-accent disabled:cursor-not-allowed disabled:opacity-50"
                    >
                      {isSyncing ? (
                        <Loader2 className="h-3 w-3 animate-spin" />
                      ) : (
                        <RefreshCw className="h-3 w-3" />
                      )}
                      {t("presetBindings.bar.sync", { defaultValue: "Sync" })}
                    </button>
                    <button
                      type="button"
                      data-testid={`health-effective-load-target-${item.target_id}`}
                      onClick={() =>
                        navigate(
                          resolveBoundTargetRoute(item.target_id, item.target_kind)
                        )
                      }
                      className="inline-flex items-center gap-1 rounded-md border border-border-subtle bg-surface px-2.5 py-1 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover"
                    >
                      <Gauge className="h-3 w-3" />
                      {t("health.presetDrift.inspectEffectiveLoad", {
                        defaultValue: "Inspect Effective Load",
                      })}
                    </button>
                  </div>
                </li>
              );
            })}
          </ul>
        </div>
      )}
    </section>
  );
}
