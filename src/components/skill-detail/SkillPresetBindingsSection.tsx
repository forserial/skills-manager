import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  Ban,
  CheckCircle2,
  Layers,
  Loader2,
  RefreshCw,
  RotateCcw,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import { useOptionalApp } from "../../context/AppContext";
import type { ManagedSkill } from "../../lib/tauri";
import {
  collectEffectivePresetIds,
  notifyPresetBindingsChanged,
  onPresetBindingsChanged,
} from "../../lib/presetStatus";
import {
  getAllTargetPresetDrifts,
  listTargetSkillExclusions,
  setTargetSkillExclusion,
  type PresetSkillDriftStatus,
  type TargetPresetDriftReport,
  type TargetPresetExclusionRecord,
} from "../../lib/presetBindingsApi";

interface SkillTargetBindingRow {
  targetId: string;
  targetDisplayName: string;
  status: PresetSkillDriftStatus;
  isExcluded: boolean;
  supplyingPresetNames: string[];
  exclusionReason?: string | null;
}

export interface SkillPresetBindingsSectionProps {
  skill: ManagedSkill;
  className?: string;
}

function getTargetRowStatusMeta(
  t: ReturnType<typeof useTranslation>["t"],
  status: PresetSkillDriftStatus
): { label: string; className: string; isExcluded: boolean } {
  switch (status) {
    case "in_sync":
      return {
        label: t("skillDetail.presetBindings.statusInSync", {
          defaultValue: "Supplied · In Sync",
        }),
        className:
          "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300",
        isExcluded: false,
      };
    case "missing":
      return {
        label: t("skillDetail.presetBindings.statusMissing", {
          defaultValue: "Supplied · Missing",
        }),
        className:
          "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300",
        isExcluded: false,
      };
    case "blocked_disabled":
      return {
        label: t("skillDetail.presetBindings.statusBlockedDisabled", {
          defaultValue: "Blocked · Disabled",
        }),
        className:
          "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300",
        isExcluded: false,
      };
    case "blocked_foreign":
      return {
        label: t("skillDetail.presetBindings.statusBlockedForeign", {
          defaultValue: "Blocked · Foreign File",
        }),
        className:
          "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300",
        isExcluded: false,
      };
    case "excluded_present":
      return {
        label: t("skillDetail.presetBindings.statusExcludedPresent", {
          defaultValue: "Excluded · Still Deployed",
        }),
        className:
          "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300",
        isExcluded: true,
      };
    case "excluded_absent":
      return {
        label: t("skillDetail.presetBindings.statusExcludedAbsent", {
          defaultValue: "Excluded on Target",
        }),
        className: "border-border-subtle bg-bg-secondary text-muted",
        isExcluded: true,
      };
    case "ad_hoc_extra":
      return {
        label: t("skillDetail.presetBindings.statusAdHoc", {
          defaultValue: "Deployed Ad-Hoc",
        }),
        className: "border-border-subtle bg-bg-secondary text-secondary",
        isExcluded: false,
      };
  }
}

export function SkillPresetBindingsSection({
  skill,
  className,
}: SkillPresetBindingsSectionProps) {
  const { t } = useTranslation();
  const app = useOptionalApp();
  const presets = useMemo(() => app?.presets ?? [], [app?.presets]);

  const [drifts, setDrifts] = useState<TargetPresetDriftReport[]>([]);
  const [exclusions, setExclusions] = useState<TargetPresetExclusionRecord[]>([]);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [loadingTargets, setLoadingTargets] = useState(false);
  const [busyTargetId, setBusyTargetId] = useState<string | null>(null);

  const aliveRef = useRef(true);
  const reqSeqRef = useRef(0);
  const tRef = useRef(t);
  tRef.current = t;

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const loadTargetData = useCallback(async () => {
    const seq = ++reqSeqRef.current;
    setLoadingTargets(true);
    setLoadError(null);
    const [driftsResult, exclusionsResult] = await Promise.allSettled([
      getAllTargetPresetDrifts(),
      listTargetSkillExclusions({ skillId: skill.id }),
    ]);
    if (!aliveRef.current || reqSeqRef.current !== seq) return;

    const errors: string[] = [];
    if (driftsResult.status === "fulfilled") {
      setDrifts(Array.isArray(driftsResult.value) ? driftsResult.value : []);
    } else {
      setDrifts([]);
      errors.push(
        getErrorMessage(
          driftsResult.reason,
          tRef.current("skillDetail.presetBindings.loadFailed", {
            defaultValue: "Could not load target binding status.",
          })
        )
      );
    }

    if (exclusionsResult.status === "fulfilled") {
      setExclusions(Array.isArray(exclusionsResult.value) ? exclusionsResult.value : []);
    } else {
      setExclusions([]);
      errors.push(
        getErrorMessage(
          exclusionsResult.reason,
          tRef.current("skillDetail.presetBindings.loadFailed", {
            defaultValue: "Could not load target binding status.",
          })
        )
      );
    }

    setLoadError(errors.length > 0 ? errors.join(" · ") : null);
    setLoadingTargets(false);
  }, [skill.id]);

  useEffect(() => {
    void loadTargetData();
  }, [loadTargetData, skill.updated_at]);

  useEffect(() => {
    return onPresetBindingsChanged(() => {
      if (aliveRef.current) {
        void loadTargetData();
      }
    });
  }, [loadTargetData]);

  const directPresetIdSet = useMemo(
    () => new Set(skill.preset_ids ?? []),
    [skill.preset_ids]
  );

  const presetNameById = useMemo(() => {
    const map = new Map<string, string>();
    for (const preset of presets) map.set(preset.id, preset.name);
    return map;
  }, [presets]);

  const directPresets = useMemo(
    () =>
      (skill.preset_ids ?? []).map((id) => ({
        id,
        name: presetNameById.get(id) ?? id,
      })),
    [skill.preset_ids, presetNameById]
  );

  const inheritedByPresets = useMemo(() => {
    if (directPresetIdSet.size === 0 || presets.length === 0) return [];
    return presets
      .filter((preset) => {
        if (directPresetIdSet.has(preset.id)) return false;
        const effectiveIds = collectEffectivePresetIds(preset.id, presets);
        for (const directId of directPresetIdSet) {
          if (effectiveIds.has(directId)) return true;
        }
        return false;
      })
      .map((preset) => ({ id: preset.id, name: preset.name }));
  }, [directPresetIdSet, presets]);

  const targetRows = useMemo<SkillTargetBindingRow[]>(() => {
    const rows: SkillTargetBindingRow[] = [];
    const seenTargets = new Set<string>();
    const exclusionByTarget = new Map<string, TargetPresetExclusionRecord>();
    for (const ex of exclusions) {
      exclusionByTarget.set(ex.target_id, ex);
    }

    for (const report of drifts) {
      if (!report || !Array.isArray(report.items)) continue;
      const item = report.items.find((entry) => entry.skill_id === skill.id);
      const ex = exclusionByTarget.get(report.target_id);
      if (!item && !ex) continue;

      seenTargets.add(report.target_id);
      const supplyingNames = item?.supplied_by?.length
        ? item.supplied_by.map((chain) =>
            chain.map((node) => node.name).join(" → ")
          )
        : (item?.supplying_preset_ids ?? []).map(
            (id) => presetNameById.get(id) ?? id
          );

      rows.push({
        targetId: report.target_id,
        targetDisplayName: report.target_display_name || report.target_id,
        status: item?.status ?? "excluded_absent",
        isExcluded: Boolean(ex),
        supplyingPresetNames: supplyingNames,
        exclusionReason: item?.exclusion_reason ?? ex?.reason ?? null,
      });
    }

    for (const ex of exclusions) {
      if (seenTargets.has(ex.target_id)) continue;
      rows.push({
        targetId: ex.target_id,
        targetDisplayName: ex.target_id,
        status: "excluded_absent",
        isExcluded: true,
        supplyingPresetNames: [],
        exclusionReason: ex.reason ?? null,
      });
    }

    return rows;
  }, [drifts, exclusions, skill.id, presetNameById]);

  if (
    directPresets.length === 0 &&
    inheritedByPresets.length === 0 &&
    targetRows.length === 0 &&
    !loadError
  ) {
    return null;
  }

  const handleToggleExclusion = async (
    row: SkillTargetBindingRow,
    excluded: boolean
  ) => {
    setBusyTargetId(row.targetId);
    try {
      await setTargetSkillExclusion({
        targetId: row.targetId,
        skillId: skill.id,
        excluded,
        reconcileNow: false,
      });
      await Promise.all([
        app?.refreshPresets?.(),
        app?.refreshManagedSkills?.(),
      ]);
      notifyPresetBindingsChanged();
      await loadTargetData();
      toast.success(
        excluded
          ? t("presetBindings.toasts.excluded", {
              defaultValue: "Excluded {{skill}} on {{target}}.",
              skill: skill.name,
              target: row.targetDisplayName,
            })
          : t("presetBindings.toasts.unexcluded", {
              defaultValue: "Removed exclusion for {{skill}} on {{target}}.",
              skill: skill.name,
              target: row.targetDisplayName,
            })
      );
    } catch (err) {
      toast.error(
        getErrorMessage(err, t("presetBindings.toasts.exclusionFailed"))
      );
    } finally {
      if (aliveRef.current) setBusyTargetId(null);
    }
  };

  return (
    <section
      data-testid="skill-preset-bindings-section"
      className={cn(
        "rounded-xl border border-border-subtle bg-surface/70 p-4 space-y-3",
        className
      )}
    >
      <div className="flex items-center gap-2">
        <Layers className="h-4 w-4 text-accent" />
        <h3 className="text-[13px] font-semibold text-primary">
          {t("skillDetail.presetBindings.title", {
            defaultValue: "Preset Membership & Target Bindings",
          })}
        </h3>
      </div>

      {/* Direct & Inherited Preset Membership */}
      {(directPresets.length > 0 || inheritedByPresets.length > 0) && (
        <div className="space-y-2 text-[12px]">
          {directPresets.length > 0 && (
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="text-muted">
                {t("skillDetail.presetBindings.directPresets", {
                  defaultValue: "Direct:",
                })}
              </span>
              {directPresets.map((preset) => (
                <span
                  key={preset.id}
                  data-testid={`skill-direct-preset-${preset.id}`}
                  className="rounded-full border border-accent/30 bg-accent/10 px-2 py-0.5 text-[11px] font-medium text-accent"
                >
                  {preset.name}
                </span>
              ))}
            </div>
          )}

          {inheritedByPresets.length > 0 && (
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="text-muted">
                {t("skillDetail.presetBindings.inheritedByPresets", {
                  defaultValue: "Inherited by:",
                })}
              </span>
              {inheritedByPresets.map((preset) => (
                <span
                  key={preset.id}
                  data-testid={`skill-inherited-preset-${preset.id}`}
                  className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] font-medium text-secondary"
                >
                  {preset.name}
                </span>
              ))}
            </div>
          )}
        </div>
      )}

      {/* Partial or complete target-read error notice with Retry (`CODEX-W9-W3-14`) */}
      {loadError && (
        <div
          data-testid="skill-preset-bindings-error"
          className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-[12px] text-amber-800 dark:text-amber-300"
        >
          <span className="flex items-center gap-1.5">
            <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
            {loadError}
          </span>
          <button
            type="button"
            disabled={loadingTargets}
            data-testid="skill-preset-bindings-retry"
            onClick={() => void loadTargetData()}
            className="inline-flex items-center gap-1 rounded-md border border-amber-500/40 bg-surface px-2 py-0.5 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
          >
            {loadingTargets ? (
              <Loader2 className="h-3 w-3 animate-spin" />
            ) : (
              <RefreshCw className="h-3 w-3" />
            )}
            {t("presetBindings.bar.retry", { defaultValue: "Retry" })}
          </button>
        </div>
      )}

      {/* Bound Target Provenance & Exclusions */}
      {targetRows.length > 0 && (
        <div className="space-y-1.5">
          <p className="text-[11px] font-semibold uppercase tracking-[0.04em] text-muted">
            {t("skillDetail.presetBindings.boundTargetsTitle", {
              defaultValue: "Bound Targets ({{count}})",
              count: targetRows.length,
            })}
          </p>
          <ul className="space-y-1.5">
            {targetRows.map((row) => {
              const statusMeta = getTargetRowStatusMeta(t, row.status);
              // Derive exclusion control strictly from the policy row (`CODEX-W9-W3-13`).
              const isExcluded = row.isExcluded || statusMeta.isExcluded;
              const busy = busyTargetId === row.targetId;
              return (
                <li
                  key={row.targetId}
                  data-testid={`skill-target-binding-row-${row.targetId}`}
                  className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-3 py-2 text-[12px]"
                >
                  <div className="min-w-0 space-y-0.5">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="font-medium text-primary">
                        {row.targetDisplayName}
                      </span>
                      <span
                        className={cn(
                          "inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium",
                          statusMeta.className
                        )}
                      >
                        {row.status === "in_sync" && (
                          <CheckCircle2 className="h-3 w-3" />
                        )}
                        {statusMeta.label}
                      </span>
                      {row.isExcluded && !statusMeta.isExcluded && (
                        <span
                          data-testid={`skill-target-dormant-exclusion-${row.targetId}`}
                          className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300"
                        >
                          {t("skillDetail.presetBindings.dormantExclusionBadge", {
                            defaultValue: "Exclusion policy active",
                          })}
                        </span>
                      )}
                    </div>
                    {row.supplyingPresetNames.length > 0 && (
                      <p className="text-[11px] text-muted">
                        {t("presetBindings.drawer.suppliedBy", {
                          defaultValue: "via {{chains}}",
                          chains: row.supplyingPresetNames.join(", "),
                        })}
                      </p>
                    )}
                    {row.exclusionReason && (
                      <p className="text-[11px] text-muted">
                        {row.exclusionReason}
                      </p>
                    )}
                  </div>

                  <button
                    type="button"
                    disabled={busy}
                    data-testid={`skill-target-exclusion-btn-${row.targetId}`}
                    onClick={() =>
                      void handleToggleExclusion(row, !isExcluded)
                    }
                    className="inline-flex shrink-0 items-center gap-1 rounded-md border border-border-subtle bg-surface px-2 py-1 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                  >
                    {busy ? (
                      <Loader2 className="h-3 w-3 animate-spin" />
                    ) : isExcluded ? (
                      <RotateCcw className="h-3 w-3" />
                    ) : (
                      <Ban className="h-3 w-3" />
                    )}
                    {isExcluded
                      ? t("skillDetail.presetBindings.unexcludeOnTarget", {
                          defaultValue: "Unexclude on Target",
                        })
                      : t("skillDetail.presetBindings.excludeOnTarget", {
                          defaultValue: "Exclude on Target",
                        })}
                  </button>
                </li>
              );
            })}
          </ul>
        </div>
      )}
    </section>
  );
}
