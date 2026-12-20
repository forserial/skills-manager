import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import {
  AlertTriangle,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  Eye,
  Gauge,
  Layers,
  Loader2,
  Plus,
  RefreshCw,
  ShieldAlert,
  Sparkles,
  Trash2,
  WifiOff,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import { useOptionalApp } from "../../context/AppContext";
import * as api from "../../lib/tauri";
import {
  notifyPresetBindingsChanged,
  onPresetBindingsChanged,
} from "../../lib/presetStatus";
import {
  bindPresetToTarget,
  getPresetEffectiveSkillCount,
  getPresetInheritedSkillCount,
  getTargetPresetDrift,
  reconcileTargetPresets,
  setTargetSkillExclusion,
  summarizeTargetPresetDrift,
  unbindPresetFromTarget,
  type PresetSummaryRef,
  type TargetPresetDriftReport,
  type TargetPresetDriftSkill,
  type TargetReconcileActionItem,
  type UnbindPresetResult,
} from "../../lib/presetBindingsApi";
import { ReconcileImpactModal } from "./ReconcileImpactModal";
import { SuggestBindingsDialog } from "./SuggestBindingsDialog";

export interface TargetPresetBindingsBarProps {
  targetId: string;
  targetDisplayName?: string;
  compact?: boolean;
  onChanged?: () => void | Promise<void>;
  className?: string;
}

function isValidDriftReport(value: unknown): value is TargetPresetDriftReport {
  return (
    Boolean(value) &&
    typeof value === "object" &&
    Array.isArray((value as TargetPresetDriftReport).bound_presets) &&
    Array.isArray((value as TargetPresetDriftReport).items)
  );
}

function formatProvenanceChains(
  item: TargetPresetDriftSkill,
  presetNameById: ReadonlyMap<string, string>
): string[] {
  if (item.supplied_by && item.supplied_by.length > 0) {
    return item.supplied_by
      .map((chain) => chain.map((node) => node.name).join(" → "))
      .filter(Boolean);
  }
  if (item.supplying_preset_ids && item.supplying_preset_ids.length > 0) {
    return item.supplying_preset_ids.map(
      (id) => presetNameById.get(id) ?? id
    );
  }
  return [];
}

interface PendingUnbindState {
  preset: PresetSummaryRef;
  blockedResult?: UnbindPresetResult | null;
}

export function TargetPresetBindingsBar({
  targetId,
  targetDisplayName,
  compact = false,
  onChanged,
  className,
}: TargetPresetBindingsBarProps) {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const app = useOptionalApp();
  const presets = useMemo(() => app?.presets ?? [], [app?.presets]);

  const [report, setReport] = useState<TargetPresetDriftReport | null>(null);
  const [loading, setLoading] = useState(true);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [pendingUnbind, setPendingUnbind] = useState<PendingUnbindState | null>(null);
  const [syncBlockedItems, setSyncBlockedItems] = useState<TargetReconcileActionItem[]>([]);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [impactModal, setImpactModal] = useState<{
    open: boolean;
    pruneExtras: boolean;
  }>({ open: false, pruneExtras: false });
  const [suggestOpen, setSuggestOpen] = useState(false);
  const [adoptPresetChoice, setAdoptPresetChoice] = useState<Record<string, string>>({});

  const aliveRef = useRef(true);
  const reqSeqRef = useRef(0);

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const loadDrift = useCallback(async () => {
    const seq = ++reqSeqRef.current;
    setLoading(true);
    try {
      const res = await getTargetPresetDrift(targetId);
      if (!aliveRef.current || reqSeqRef.current !== seq) return;
      if (isValidDriftReport(res)) {
        setReport(res);
      } else {
        setReport(null);
      }
    } catch {
      if (!aliveRef.current || reqSeqRef.current !== seq) return;
      setReport(null);
    } finally {
      if (aliveRef.current && reqSeqRef.current === seq) {
        setLoading(false);
      }
    }
  }, [targetId]);

  useEffect(() => {
    setPendingUnbind(null);
    setSyncBlockedItems([]);
    setPickerOpen(false);
    void loadDrift();
  }, [loadDrift]);

  useEffect(() => {
    return onPresetBindingsChanged(() => {
      if (aliveRef.current) {
        void loadDrift();
      }
    });
  }, [loadDrift]);

  const notifyAll = useCallback(async () => {
    await Promise.all([
      app?.refreshPresets?.(),
      app?.refreshManagedSkills?.(),
    ]);
    notifyPresetBindingsChanged();
    await onChanged?.();
    await loadDrift();
  }, [app, onChanged, loadDrift]);

  const boundPresetIds = useMemo(
    () => new Set((report?.bound_presets ?? []).map((p) => p.id)),
    [report]
  );

  const unboundPresets = useMemo(
    () => presets.filter((p) => !boundPresetIds.has(p.id)),
    [presets, boundPresetIds]
  );

  const presetNameById = useMemo(() => {
    const map = new Map<string, string>();
    for (const preset of presets) map.set(preset.id, preset.name);
    for (const preset of report?.bound_presets ?? []) map.set(preset.id, preset.name);
    return map;
  }, [presets, report]);

  const groupedItems = useMemo(() => {
    const items = report?.items ?? [];
    return {
      missing: items.filter((item) => item.status === "missing"),
      excluded: items.filter(
        (item) =>
          item.status === "excluded_present" || item.status === "excluded_absent"
      ),
      blocked: items.filter(
        (item) =>
          item.status === "blocked_disabled" || item.status === "blocked_foreign"
      ),
      adHocExtra: items.filter((item) => item.status === "ad_hoc_extra"),
    };
  }, [report]);

  if (loading && !report) {
    return null;
  }
  if (!report) {
    return null;
  }

  const summary = summarizeTargetPresetDrift(report);
  const isOnline = report.reachability === "online";
  const canWriteDisk = report.target_enabled && isOnline;
  const effectiveDisplayName =
    targetDisplayName || report.target_display_name || targetId;
  const drawerItemCount =
    groupedItems.missing.length +
    groupedItems.excluded.length +
    groupedItems.blocked.length +
    groupedItems.adHocExtra.length;
  const busy = busyKey !== null;

  const handleBind = async (presetId: string, reconcileNow: boolean) => {
    setBusyKey(`bind:${presetId}`);
    setSyncBlockedItems([]);
    try {
      await bindPresetToTarget({
        targetId,
        presetId,
        reconcileNow: reconcileNow && canWriteDisk,
      });
      setPickerOpen(false);
      await notifyAll();
      toast.success(
        reconcileNow && canWriteDisk
          ? t("presetBindings.toasts.boundAndSynced", {
              defaultValue: "Bound preset and synced {{target}}.",
              target: effectiveDisplayName,
            })
          : t("presetBindings.toasts.boundOnly", {
              defaultValue: "Bound preset to {{target}}.",
              target: effectiveDisplayName,
            })
      );
    } catch (err) {
      toast.error(getErrorMessage(err, t("presetBindings.toasts.bindFailed")));
    } finally {
      if (aliveRef.current) setBusyKey(null);
    }
  };

  const handleUnbind = async (
    preset: PresetSummaryRef,
    options: { keepDeployed: boolean; allowDiscardCopyEdits?: boolean }
  ) => {
    setBusyKey(`unbind:${preset.id}`);
    setSyncBlockedItems([]);
    try {
      const result = await unbindPresetFromTarget({
        targetId,
        presetId: preset.id,
        keepDeployed: options.keepDeployed,
        allowDiscardCopyEdits: options.allowDiscardCopyEdits ?? false,
      });
      await notifyAll();
      if (!aliveRef.current) return;

      if (result.blocked.length > 0 || result.binding_retained) {
        setPendingUnbind({ preset, blockedResult: result });
        toast.warning(
          t("presetBindings.toasts.unbindBlocked", {
            defaultValue:
              "Unbinding {{preset}} was blocked by unpushed copy edits or protected files.",
            preset: preset.name,
          })
        );
        return;
      }

      setPendingUnbind(null);
      toast.success(
        options.keepDeployed
          ? t("presetBindings.toasts.unboundKeepFiles", {
              defaultValue: "Unbound {{preset}} (kept deployed files).",
              preset: preset.name,
            })
          : t("presetBindings.toasts.unboundSmart", {
              defaultValue:
                "Unbound {{preset}} ({{removed}} removed, {{preserved}} shared kept).",
              preset: preset.name,
              removed: result.undeployed_skill_ids.length,
              preserved: result.preserved_shared_skill_ids.length,
            })
      );
    } catch (err) {
      toast.error(getErrorMessage(err, t("presetBindings.toasts.unbindFailed")));
    } finally {
      if (aliveRef.current) setBusyKey(null);
    }
  };

  const handleAdditiveSync = async () => {
    if (!canWriteDisk || busy) return;
    setBusyKey("sync");
    setSyncBlockedItems([]);
    try {
      const result = await reconcileTargetPresets({
        targetId,
        pruneExtras: false,
      });
      await notifyAll();
      if (!aliveRef.current) return;

      const blockedAndFailed = [...result.blocked, ...result.failed];
      if (blockedAndFailed.length > 0) {
        setSyncBlockedItems(blockedAndFailed);
        toast.warning(
          t("presetBindings.toasts.reconcilePartial", {
            defaultValue:
              "Reconciled {{target}}: {{deployed}} deployed, {{removed}} removed, {{blocked}} blocked/failed.",
            target: effectiveDisplayName,
            deployed: result.deployed.length,
            removed: result.undeployed.length + result.pruned.length,
            blocked: blockedAndFailed.length,
          })
        );
        return;
      }

      toast.success(
        t("presetBindings.toasts.reconciled", {
          defaultValue:
            "Synced {{target}}: {{deployed}} deployed, {{removed}} removed.",
          target: effectiveDisplayName,
          deployed: result.deployed.length,
          removed: result.undeployed.length + result.pruned.length,
        })
      );
    } catch (err) {
      toast.error(getErrorMessage(err, t("presetBindings.toasts.reconcileFailed")));
    } finally {
      if (aliveRef.current) setBusyKey(null);
    }
  };

  const handleSetExclusion = async (
    item: TargetPresetDriftSkill,
    excluded: boolean
  ) => {
    setBusyKey(`excl:${item.skill_id}`);
    setSyncBlockedItems([]);
    try {
      await setTargetSkillExclusion({
        targetId,
        skillId: item.skill_id,
        excluded,
        reconcileNow: !excluded && canWriteDisk,
      });
      await notifyAll();
      toast.success(
        excluded
          ? t("presetBindings.toasts.excluded", {
              defaultValue: "Excluded {{skill}} on {{target}}.",
              skill: item.skill_name,
              target: effectiveDisplayName,
            })
          : t("presetBindings.toasts.unexcluded", {
              defaultValue: "Removed exclusion for {{skill}} on {{target}}.",
              skill: item.skill_name,
              target: effectiveDisplayName,
            })
      );
    } catch (err) {
      toast.error(getErrorMessage(err, t("presetBindings.toasts.exclusionFailed")));
    } finally {
      if (aliveRef.current) setBusyKey(null);
    }
  };

  const handleAdoptExtra = async (item: TargetPresetDriftSkill) => {
    const selectedPresetId =
      adoptPresetChoice[item.skill_id] ?? report.bound_presets[0]?.id;
    if (!selectedPresetId) return;
    setBusyKey(`adopt:${item.skill_id}`);
    try {
      await api.addSkillToPreset(item.skill_id, selectedPresetId);
      await notifyAll();
      toast.success(
        t("presetBindings.toasts.adoptedExtra", {
          defaultValue: "Added {{skill}} to preset {{preset}}.",
          skill: item.skill_name,
          preset: presetNameById.get(selectedPresetId) ?? selectedPresetId,
        })
      );
    } catch (err) {
      toast.error(getErrorMessage(err, t("presetBindings.toasts.adoptFailed")));
    } finally {
      if (aliveRef.current) setBusyKey(null);
    }
  };

  return (
    <section
      data-testid={`target-preset-bindings-bar-${targetId}`}
      className={cn(
        "rounded-xl border border-border-subtle bg-surface",
        compact ? "p-2.5 space-y-2" : "p-3.5 space-y-2.5",
        className
      )}
    >
      {/* Top row: bound preset pills + drift badges + actions */}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-1.5">
          <span className="inline-flex items-center gap-1 text-[12px] font-semibold text-secondary">
            <Layers className="h-3.5 w-3.5 text-accent" />
            {t("presetBindings.bar.label", { defaultValue: "Bound Presets" })}
          </span>

          {report.bound_presets.length === 0 ? (
            <span className="text-[12px] text-muted">
              {t("presetBindings.bar.noneBound", { defaultValue: "None bound" })}
            </span>
          ) : (
            report.bound_presets.map((preset) => (
              <span
                key={preset.id}
                data-testid={`bound-preset-pill-${preset.id}`}
                className="inline-flex items-center gap-1 rounded-full border border-accent/30 bg-accent/10 pl-2.5 pr-1 py-0.5 text-[12px] font-medium text-accent"
              >
                <span className="max-w-[140px] truncate">{preset.name}</span>
                <button
                  type="button"
                  disabled={busy}
                  data-testid={`unbind-preset-trigger-${preset.id}`}
                  onClick={() =>
                    setPendingUnbind((prev) =>
                      prev?.preset.id === preset.id ? null : { preset }
                    )
                  }
                  title={t("presetBindings.bar.unbindTooltip", {
                    defaultValue: "Unbind {{name}}",
                    name: preset.name,
                  })}
                  aria-label={t("presetBindings.bar.unbindTooltip", {
                    defaultValue: "Unbind {{name}}",
                    name: preset.name,
                  })}
                  className="rounded-full p-0.5 text-accent transition-colors hover:bg-accent/20 disabled:opacity-50"
                >
                  <X className="h-3 w-3" />
                </button>
              </span>
            ))
          )}

          {/* + Bind Preset picker */}
          <div className="relative">
            <button
              type="button"
              disabled={busy}
              data-testid={`bind-preset-picker-btn-${targetId}`}
              onClick={() => setPickerOpen((prev) => !prev)}
              className="inline-flex items-center gap-1 rounded-full border border-dashed border-border px-2.5 py-0.5 text-[12px] font-medium text-secondary transition-colors hover:border-accent hover:text-accent disabled:opacity-50"
            >
              <Plus className="h-3 w-3" />
              {t("presetBindings.bar.bindPreset", { defaultValue: "Bind Preset" })}
            </button>

            {pickerOpen && (
              <div
                data-testid={`bind-preset-popover-${targetId}`}
                className="absolute left-0 top-full z-30 mt-1.5 w-72 rounded-xl border border-border bg-surface p-2 shadow-xl"
              >
                <div className="mb-1.5 flex items-center justify-between px-1.5">
                  <span className="text-[11px] font-semibold uppercase tracking-[0.04em] text-muted">
                    {t("presetBindings.bar.selectPreset", {
                      defaultValue: "Select preset to bind",
                    })}
                  </span>
                  <button
                    type="button"
                    onClick={() => setPickerOpen(false)}
                    aria-label={t("common.close")}
                    className="rounded-md p-0.5 text-muted hover:text-secondary"
                  >
                    <X className="h-3 w-3" />
                  </button>
                </div>

                {unboundPresets.length === 0 ? (
                  <p className="px-1.5 py-2 text-[12px] text-muted">
                    {t("presetBindings.bar.allPresetsBound", {
                      defaultValue: "All available presets are already bound.",
                    })}
                  </p>
                ) : (
                  <ul className="max-h-56 space-y-1 overflow-y-auto">
                    {unboundPresets.map((preset) => {
                      const effCount = getPresetEffectiveSkillCount(preset);
                      const inheritedCount = getPresetInheritedSkillCount(preset);
                      const bindingThis = busyKey === `bind:${preset.id}`;
                      return (
                        <li
                          key={preset.id}
                          className="rounded-lg border border-border-faint bg-bg-secondary p-2 space-y-1.5"
                        >
                          <div className="flex items-center justify-between gap-2">
                            <span className="truncate text-[12px] font-semibold text-primary">
                              {preset.name}
                            </span>
                            <span className="shrink-0 text-[11px] text-muted tabular-nums">
                              {inheritedCount > 0
                                ? t("presetBindings.bar.effectiveWithInherited", {
                                    defaultValue: "{{total}} (+{{inherited}} inherited)",
                                    total: effCount,
                                    inherited: inheritedCount,
                                  })
                                : t("presetBindings.bar.skillCount", {
                                    defaultValue: "{{count}} skills",
                                    count: effCount,
                                  })}
                            </span>
                          </div>
                          <div className="flex items-center gap-1.5">
                            <button
                              type="button"
                              disabled={busy || !canWriteDisk}
                              data-testid={`bind-and-sync-${preset.id}`}
                              onClick={() => void handleBind(preset.id, true)}
                              className="flex-1 rounded-md bg-accent-dark px-2 py-1 text-[11px] font-medium text-white transition-colors hover:bg-accent disabled:cursor-not-allowed disabled:opacity-50"
                            >
                              {bindingThis
                                ? t("common.loading")
                                : t("presetBindings.bar.bindAndSync", {
                                    defaultValue: "Bind & Sync Now",
                                  })}
                            </button>
                            <button
                              type="button"
                              disabled={busy}
                              data-testid={`bind-only-${preset.id}`}
                              onClick={() => void handleBind(preset.id, false)}
                              className="flex-1 rounded-md border border-border-subtle bg-surface px-2 py-1 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                            >
                              {t("presetBindings.bar.bindOnly", {
                                defaultValue: "Bind Only",
                              })}
                            </button>
                          </div>
                        </li>
                      );
                    })}
                  </ul>
                )}
              </div>
            )}
          </div>

          {/* 7-state drift & reachability summary badges */}
          <div className="flex flex-wrap items-center gap-1.5">
            {!report.target_enabled && (
              <span
                data-testid="drift-badge-disabled"
                className="inline-flex items-center gap-1 rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300"
              >
                {t("presetBindings.status.disabled", { defaultValue: "Disabled" })}
              </span>
            )}
            {!isOnline && (
              <span
                data-testid="drift-badge-offline"
                title={report.reachability_reason ?? undefined}
                className="inline-flex items-center gap-1 rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] font-medium text-muted"
              >
                <WifiOff className="h-3 w-3" />
                {t("presetBindings.status.offline", { defaultValue: "Offline" })}
              </span>
            )}

            {summary.isCleanlyInSync && (
              <span
                data-testid="drift-badge-in-sync"
                className="inline-flex items-center gap-1 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300 tabular-nums"
              >
                <CheckCircle2 className="h-3 w-3" />
                {report.excluded_absent_count > 0
                  ? t("presetBindings.status.inSyncWithExcluded", {
                      defaultValue: "{{synced}}/{{total}} in sync ({{excluded}} excluded)",
                      synced: report.in_sync_count,
                      total: report.desired_count,
                      excluded: report.excluded_absent_count,
                    })
                  : t("presetBindings.status.inSync", {
                      defaultValue: "{{synced}}/{{total}} in sync",
                      synced: report.in_sync_count,
                      total: report.desired_count,
                    })}
              </span>
            )}

            {report.missing_count > 0 && (
              <span
                data-testid="drift-badge-missing"
                className="inline-flex items-center gap-1 rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300 tabular-nums"
              >
                <AlertTriangle className="h-3 w-3" />
                {t("presetBindings.status.missing", {
                  defaultValue: "{{count}} missing",
                  count: report.missing_count,
                })}
              </span>
            )}

            {report.excluded_present_count > 0 && (
              <span
                data-testid="drift-badge-excluded-present"
                className="inline-flex items-center gap-1 rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300 tabular-nums"
              >
                <AlertTriangle className="h-3 w-3" />
                {t("presetBindings.status.excludedDeployed", {
                  defaultValue: "{{count}} excluded deployed",
                  count: report.excluded_present_count,
                })}
              </span>
            )}

            {summary.blockedCount > 0 && (
              <span
                data-testid="drift-badge-blocked"
                className="inline-flex items-center gap-1 rounded-full border border-red-500/30 bg-red-500/10 px-2 py-0.5 text-[11px] font-medium text-red-700 dark:text-red-300 tabular-nums"
              >
                <ShieldAlert className="h-3 w-3" />
                {t("presetBindings.status.blocked", {
                  defaultValue: "{{count}} blocked",
                  count: summary.blockedCount,
                })}
              </span>
            )}

            {report.ad_hoc_extra_count > 0 && (
              <span
                data-testid="drift-badge-ad-hoc"
                className="inline-flex items-center rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] font-medium text-secondary tabular-nums"
              >
                {t("presetBindings.status.adHoc", {
                  defaultValue: "+{{count}} ad-hoc",
                  count: report.ad_hoc_extra_count,
                })}
              </span>
            )}
          </div>
        </div>

        {/* 1-click actions */}
        <div className="flex flex-wrap items-center gap-1.5">
          {report.bound_presets.length > 0 && (
            <>
              <button
                type="button"
                data-testid={`sync-presets-btn-${targetId}`}
                disabled={!canWriteDisk || busy}
                onClick={() => void handleAdditiveSync()}
                title={
                  !canWriteDisk
                    ? t("presetBindings.bar.syncUnavailableHint", {
                        defaultValue: "Sync requires an enabled online target",
                      })
                    : undefined
                }
                className="inline-flex items-center gap-1 rounded-lg border border-accent-border bg-accent-dark px-2.5 py-1 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:cursor-not-allowed disabled:opacity-50"
              >
                {busyKey === "sync" ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <RefreshCw className="h-3.5 w-3.5" />
                )}
                {t("presetBindings.bar.sync", { defaultValue: "Sync" })}
              </button>

              <button
                type="button"
                data-testid={`preview-impact-btn-${targetId}`}
                disabled={busy}
                onClick={() =>
                  setImpactModal({ open: true, pruneExtras: false })
                }
                className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-bg-secondary px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
              >
                <Eye className="h-3.5 w-3.5" />
                {t("presetBindings.bar.previewImpact", {
                  defaultValue: "Preview Impact",
                })}
              </button>
            </>
          )}

          <button
            type="button"
            data-testid={`suggest-bindings-btn-${targetId}`}
            disabled={busy}
            onClick={() => setSuggestOpen(true)}
            className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-bg-secondary px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
          >
            <Sparkles className="h-3.5 w-3.5" />
            {t("presetBindings.bar.suggest", { defaultValue: "Suggest…" })}
          </button>

          {!compact && (
            <button
              type="button"
              data-testid={`bindings-effective-load-btn-${targetId}`}
              onClick={() =>
                navigate(
                  `/effective-load?target=${encodeURIComponent(targetId)}`
                )
              }
              className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-bg-secondary px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover"
            >
              <Gauge className="h-3.5 w-3.5" />
              {t("presetBindings.bar.effectiveLoad", {
                defaultValue: "Effective Load",
              })}
            </button>
          )}

          {drawerItemCount > 0 && (
            <button
              type="button"
              data-testid={`toggle-drift-drawer-${targetId}`}
              aria-expanded={drawerOpen}
              onClick={() => setDrawerOpen((prev) => !prev)}
              className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover"
            >
              <span>
                {t("presetBindings.bar.details", {
                  defaultValue: "Details ({{count}})",
                  count: drawerItemCount,
                })}
              </span>
              {drawerOpen ? (
                <ChevronUp className="h-3.5 w-3.5" />
              ) : (
                <ChevronDown className="h-3.5 w-3.5" />
              )}
            </button>
          )}
        </div>
      </div>

      {/* Inline smart-unbind choice & copy-edit warning banner */}
      {pendingUnbind && (
        <div
          data-testid={`unbind-choice-panel-${pendingUnbind.preset.id}`}
          className="rounded-lg border border-amber-500/40 bg-amber-500/10 p-3 space-y-2 text-[12px]"
        >
          <div className="flex items-start justify-between gap-2">
            <div>
              <p className="font-semibold text-primary">
                {t("presetBindings.unbind.title", {
                  defaultValue: "Unbind {{preset}} from {{target}}?",
                  preset: pendingUnbind.preset.name,
                  target: effectiveDisplayName,
                })}
              </p>
              <p className="mt-0.5 text-secondary">
                {t("presetBindings.unbind.description", {
                  defaultValue:
                    "Smart Unbind removes only skills exclusive to this preset while preserving skills shared with other bound presets.",
                })}
              </p>
            </div>
            <button
              type="button"
              onClick={() => setPendingUnbind(null)}
              aria-label={t("common.close")}
              className="rounded-md p-0.5 text-muted hover:text-secondary"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>

          {pendingUnbind.blockedResult && (
            <div
              data-testid="unbind-blocked-warning"
              className="rounded-lg border border-red-500/30 bg-red-500/10 p-2.5 space-y-1 text-red-700 dark:text-red-300"
            >
              <p className="font-semibold">
                {t("presetBindings.unbind.copyEditsBlockedTitle", {
                  defaultValue:
                    "Removal blocked — binding was retained to protect local edits:",
                })}
              </p>
              <ul className="space-y-0.5 text-[11px] text-secondary">
                {pendingUnbind.blockedResult.blocked.map((item, idx) => (
                  <li key={`${item.skill_id}-${idx}`}>
                    <span className="font-medium text-primary">
                      {item.skill_name}
                    </span>
                    {item.message ? `: ${item.message}` : ` (${item.action})`}
                  </li>
                ))}
              </ul>
            </div>
          )}

          <div className="flex flex-wrap items-center gap-2">
            {pendingUnbind.blockedResult ? (
              <button
                type="button"
                disabled={busy}
                data-testid="unbind-retry-discard-btn"
                onClick={() =>
                  void handleUnbind(pendingUnbind.preset, {
                    keepDeployed: false,
                    allowDiscardCopyEdits: true,
                  })
                }
                className="rounded-lg border border-red-500/50 bg-red-600/90 px-2.5 py-1 text-[12px] font-medium text-white transition-colors hover:bg-red-500 disabled:opacity-50"
              >
                {t("presetBindings.unbind.retryDiscardCopyEdits", {
                  defaultValue: "Retry & Discard Copy Edits",
                })}
              </button>
            ) : (
              <button
                type="button"
                disabled={busy || !canWriteDisk}
                data-testid="unbind-smart-btn"
                onClick={() =>
                  void handleUnbind(pendingUnbind.preset, {
                    keepDeployed: false,
                  })
                }
                className="rounded-lg border border-red-500/50 bg-red-600/90 px-2.5 py-1 text-[12px] font-medium text-white transition-colors hover:bg-red-500 disabled:cursor-not-allowed disabled:opacity-50"
              >
                {t("presetBindings.unbind.smartRemove", {
                  defaultValue: "Smart Unbind (Remove Unshared Skills)",
                })}
              </button>
            )}

            <button
              type="button"
              disabled={busy}
              data-testid="unbind-policy-only-btn"
              onClick={() =>
                void handleUnbind(pendingUnbind.preset, {
                  keepDeployed: true,
                })
              }
              className="rounded-lg border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
            >
              {t("presetBindings.unbind.policyOnly", {
                defaultValue: "Unbind Policy Only (Keep Deployed Files)",
              })}
            </button>
          </div>
        </div>
      )}

      {/* Sync blocked warning */}
      {syncBlockedItems.length > 0 && (
        <div
          data-testid="sync-blocked-warning"
          className="rounded-lg border border-amber-500/40 bg-amber-500/10 p-3 space-y-1.5 text-[12px]"
        >
          <div className="flex items-center justify-between gap-2">
            <span className="font-semibold text-amber-800 dark:text-amber-300">
              {t("presetBindings.bar.syncBlockedTitle", {
                defaultValue:
                  "Some items were blocked during Sync (open Preview Impact to review or discard copy edits):",
              })}
            </span>
            <button
              type="button"
              onClick={() => setSyncBlockedItems([])}
              aria-label={t("common.close")}
              className="rounded-md p-0.5 text-muted hover:text-secondary"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
          <ul className="space-y-0.5 text-[11px] text-secondary">
            {syncBlockedItems.map((item, idx) => (
              <li key={`${item.skill_id}-${idx}`}>
                <span className="font-medium text-primary">
                  {item.skill_name}
                </span>
                {item.message ? ` — ${item.message}` : ` (${item.action})`}
              </li>
            ))}
          </ul>
        </div>
      )}

      {/* Expandable Drift & Extras Drawer */}
      {drawerOpen && drawerItemCount > 0 && (
        <div
          data-testid={`drift-extras-drawer-${targetId}`}
          className="space-y-3 border-t border-border-faint pt-2.5 text-[12px]"
        >
          {/* Missing skills */}
          {groupedItems.missing.length > 0 && (
            <div className="space-y-1.5">
              <p className="font-semibold text-amber-700 dark:text-amber-300">
                {t("presetBindings.drawer.missingTitle", {
                  defaultValue: "Missing Preset Skills ({{count}})",
                  count: groupedItems.missing.length,
                })}
              </p>
              <ul className="space-y-1">
                {groupedItems.missing.map((item) => {
                  const chains = formatProvenanceChains(item, presetNameById);
                  return (
                    <li
                      key={item.skill_id}
                      className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-2.5 py-1.5"
                    >
                      <span className="font-medium text-primary">
                        {item.skill_name}
                      </span>
                      {chains.length > 0 && (
                        <span className="text-[11px] text-muted">
                          {t("presetBindings.drawer.suppliedBy", {
                            defaultValue: "via {{chains}}",
                            chains: chains.join(", "),
                          })}
                        </span>
                      )}
                    </li>
                  );
                })}
              </ul>
            </div>
          )}

          {/* Excluded (present or absent) */}
          {groupedItems.excluded.length > 0 && (
            <div className="space-y-1.5">
              <p className="font-semibold text-secondary">
                {t("presetBindings.drawer.excludedTitle", {
                  defaultValue: "Excluded on This Target ({{count}})",
                  count: groupedItems.excluded.length,
                })}
              </p>
              <ul className="space-y-1">
                {groupedItems.excluded.map((item) => (
                  <li
                    key={item.skill_id}
                    className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-2.5 py-1.5"
                  >
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="font-medium text-primary">
                        {item.skill_name}
                      </span>
                      <span
                        className={cn(
                          "rounded-full border px-2 py-0.5 text-[11px] font-medium",
                          item.status === "excluded_present"
                            ? "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300"
                            : "border-border-subtle bg-surface text-muted"
                        )}
                      >
                        {item.status === "excluded_present"
                          ? t("presetBindings.drawer.excludedPresentTag", {
                              defaultValue: "Still deployed",
                            })
                          : t("presetBindings.drawer.excludedAbsentTag", {
                              defaultValue: "Excluded",
                            })}
                      </span>
                      {item.exclusion_reason && (
                        <span className="text-[11px] text-muted">
                          {item.exclusion_reason}
                        </span>
                      )}
                    </div>
                    <button
                      type="button"
                      disabled={busy}
                      data-testid={`unexclude-skill-${item.skill_id}`}
                      onClick={() => void handleSetExclusion(item, false)}
                      className="rounded-md border border-border-subtle bg-surface px-2 py-0.5 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                    >
                      {t("presetBindings.drawer.unexclude", {
                        defaultValue: "Unexclude",
                      })}
                    </button>
                  </li>
                ))}
              </ul>
            </div>
          )}

          {/* Blocked (disabled / foreign) */}
          {groupedItems.blocked.length > 0 && (
            <div className="space-y-1.5">
              <p className="font-semibold text-red-700 dark:text-red-300">
                {t("presetBindings.drawer.blockedTitle", {
                  defaultValue: "Blocked Skills ({{count}})",
                  count: groupedItems.blocked.length,
                })}
              </p>
              <ul className="space-y-1">
                {groupedItems.blocked.map((item) => (
                  <li
                    key={item.skill_id}
                    className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-red-500/30 bg-red-500/5 px-2.5 py-1.5"
                  >
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="font-medium text-primary">
                        {item.skill_name}
                      </span>
                      <span className="text-[11px] text-red-700 dark:text-red-300">
                        {item.status === "blocked_disabled"
                          ? t("presetBindings.drawer.blockedDisabledReason", {
                              defaultValue: "Disabled in library",
                            })
                          : t("presetBindings.drawer.blockedForeignReason", {
                              defaultValue: "Unmanaged file occupies target path",
                            })}
                      </span>
                    </div>
                    <button
                      type="button"
                      disabled={busy}
                      data-testid={`exclude-blocked-skill-${item.skill_id}`}
                      onClick={() => void handleSetExclusion(item, true)}
                      className="rounded-md border border-border-subtle bg-surface px-2 py-0.5 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                    >
                      {t("presetBindings.drawer.excludeOnTarget", {
                        defaultValue: "Exclude on Target",
                      })}
                    </button>
                  </li>
                ))}
              </ul>
            </div>
          )}

          {/* Ad-hoc extras */}
          {groupedItems.adHocExtra.length > 0 && (
            <div className="space-y-1.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <p className="font-semibold text-secondary">
                  {t("presetBindings.drawer.adHocTitle", {
                    defaultValue: "Ad-Hoc Deployed Extras ({{count}})",
                    count: groupedItems.adHocExtra.length,
                  })}
                </p>
                <button
                  type="button"
                  disabled={busy}
                  data-testid={`prune-extras-btn-${targetId}`}
                  onClick={() =>
                    setImpactModal({ open: true, pruneExtras: true })
                  }
                  className="inline-flex items-center gap-1 rounded-md border border-red-500/30 bg-red-500/10 px-2 py-0.5 text-[11px] font-medium text-red-700 dark:text-red-300 transition-colors hover:bg-red-500/20 disabled:opacity-50"
                >
                  <Trash2 className="h-3 w-3" />
                  {t("presetBindings.drawer.pruneExtras", {
                    defaultValue: "Prune Extras…",
                  })}
                </button>
              </div>

              <ul className="space-y-1">
                {groupedItems.adHocExtra.map((item) => {
                  const chosenPresetId =
                    adoptPresetChoice[item.skill_id] ??
                    report.bound_presets[0]?.id ??
                    "";
                  return (
                    <li
                      key={item.skill_id}
                      className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-2.5 py-1.5"
                    >
                      <span className="font-medium text-primary">
                        {item.skill_name}
                      </span>
                      <div className="flex flex-wrap items-center gap-1.5">
                        {report.bound_presets.length > 1 && (
                          <select
                            aria-label={t("presetBindings.drawer.adoptTargetPreset", {
                              defaultValue: "Select bound preset",
                            })}
                            value={chosenPresetId}
                            disabled={busy}
                            onChange={(e) =>
                              setAdoptPresetChoice((prev) => ({
                                ...prev,
                                [item.skill_id]: e.target.value,
                              }))
                            }
                            className="rounded-md border border-border-subtle bg-surface px-1.5 py-0.5 text-[11px] text-secondary"
                          >
                            {report.bound_presets.map((p) => (
                              <option key={p.id} value={p.id}>
                                {p.name}
                              </option>
                            ))}
                          </select>
                        )}
                        {report.bound_presets.length > 0 && (
                          <button
                            type="button"
                            disabled={busy || !chosenPresetId}
                            data-testid={`adopt-extra-skill-${item.skill_id}`}
                            onClick={() => void handleAdoptExtra(item)}
                            className="rounded-md border border-accent/30 bg-accent/10 px-2 py-0.5 text-[11px] font-medium text-accent transition-colors hover:bg-accent/20 disabled:opacity-50"
                          >
                            {t("presetBindings.drawer.adoptIntoPreset", {
                              defaultValue: "Adopt into Preset",
                            })}
                          </button>
                        )}
                        <button
                          type="button"
                          disabled={busy}
                          data-testid={`exclude-extra-skill-${item.skill_id}`}
                          onClick={() => void handleSetExclusion(item, true)}
                          className="rounded-md border border-border-subtle bg-surface px-2 py-0.5 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                        >
                          {t("presetBindings.drawer.excludeOnTarget", {
                            defaultValue: "Exclude on Target",
                          })}
                        </button>
                      </div>
                    </li>
                  );
                })}
              </ul>
            </div>
          )}
        </div>
      )}

      <ReconcileImpactModal
        open={impactModal.open}
        targetId={targetId}
        targetDisplayName={effectiveDisplayName}
        initialPruneExtras={impactModal.pruneExtras}
        onClose={() => setImpactModal((prev) => ({ ...prev, open: false }))}
        onReconciled={async () => {
          await onChanged?.();
          await loadDrift();
        }}
      />

      <SuggestBindingsDialog
        open={suggestOpen}
        targetId={targetId}
        targetDisplayName={effectiveDisplayName}
        onClose={() => setSuggestOpen(false)}
        onApplied={async () => {
          await onChanged?.();
          await loadDrift();
        }}
      />
    </section>
  );
}
