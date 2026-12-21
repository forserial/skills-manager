import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  ExternalLink,
  Layers,
  Link2,
  Loader2,
  Plus,
  Sparkles,
  WifiOff,
  X,
} from "lucide-react";
import { useNavigate } from "react-router-dom";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../../utils";
import type { Preset } from "../../lib/tauri";
import {
  getPresetDirectSkillCount,
  getPresetEffectiveSkillCount,
  getPresetInheritedSkillCount,
  addPresetInclude,
  getPresetComposition,
  removePresetInclude,
  type PresetCompositionDetailDto,
} from "../../lib/presetBindingsApi";
import { getPresetIconOption } from "../../lib/presetIcons";
import { getErrorMessage } from "../../lib/error";
import {
  notifyPresetBindingsChanged,
  onPresetBindingsChanged,
  resolveBoundTargetRoute,
} from "../../lib/presetStatus";
import {
  getCurationNotes,
  onCurationNotesChanged,
} from "../../lib/curationApi";
import { CurationNoteEditor } from "../CurationNoteEditor";

export type PresetMembershipFilter = "all" | "direct" | "inherited";

export interface PresetCompositionHeaderProps {
  preset: Preset;
  presets: Preset[];
  /** Active membership filter when preset-scoped filtering is engaged (`filterMode === "enabled"`). */
  membershipFilter: PresetMembershipFilter;
  /** Whether MySkills is currently narrowed to preset members (`filterMode === "enabled"`). */
  presetScopeActive: boolean;
  /** Optional exact count of rows matching the `Inherited` filter pill (including dual-membership skills). */
  inheritedFilterCount?: number;
  onSelectMembershipFilter: (filter: PresetMembershipFilter) => void;
  onCompositionLoaded: (detail: PresetCompositionDetailDto | null) => void;
  onSelectPreset: (presetId: string) => void;
  onOpenExtractCore: () => void;
  onCompositionMutated: () => Promise<void> | void;
}

function isValidCompositionDetail(raw: unknown): raw is PresetCompositionDetailDto {
  return (
    Boolean(raw) &&
    typeof raw === "object" &&
    !Array.isArray(raw) &&
    typeof (raw as PresetCompositionDetailDto).preset_id === "string" &&
    Array.isArray((raw as PresetCompositionDetailDto).direct_skill_ids) &&
    Array.isArray((raw as PresetCompositionDetailDto).effective_skill_ids) &&
    Array.isArray((raw as PresetCompositionDetailDto).included_presets) &&
    Array.isArray((raw as PresetCompositionDetailDto).included_by_presets) &&
    Array.isArray((raw as PresetCompositionDetailDto).bound_targets)
  );
}

/**
 * Returns true if adding `sourceId -> candidateId` would create a cycle in the
 * preset DAG (`candidateId` is `sourceId` or transitively reaches `sourceId`).
 */
// eslint-disable-next-line react-refresh/only-export-components
export function wouldCreateIncludeCycle(
  sourceId: string,
  candidateId: string,
  presets: readonly Preset[],
): boolean {
  if (sourceId === candidateId) return true;
  const includesById = new Map<string, readonly string[]>();
  for (const preset of presets) {
    includesById.set(preset.id, preset.included_preset_ids ?? []);
  }

  const visited = new Set<string>();
  const stack: string[] = [candidateId];
  while (stack.length > 0) {
    const current = stack.pop()!;
    if (current === sourceId) return true;
    if (visited.has(current)) continue;
    visited.add(current);
    const children = includesById.get(current);
    if (!children) continue;
    for (const childId of children) {
      if (!visited.has(childId)) {
        stack.push(childId);
      }
    }
  }
  return false;
}

export function PresetCompositionHeader({
  preset,
  presets,
  membershipFilter,
  presetScopeActive,
  inheritedFilterCount,
  onSelectMembershipFilter,
  onCompositionLoaded,
  onSelectPreset,
  onOpenExtractCore,
  onCompositionMutated,
}: PresetCompositionHeaderProps) {
  const { t } = useTranslation();
  const navigate = useNavigate();

  const [detail, setDetail] = useState<PresetCompositionDetailDto | null>(null);
  const [loading, setLoading] = useState(false);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [mutatingId, setMutatingId] = useState<string | null>(null);
  const [mutationError, setMutationError] = useState<string | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);
  const [presetNoteState, setPresetNoteState] = useState<{
    status: "loading" | "error" | "ready";
    note: string | null;
    error: string | null;
  }>({ status: "loading", note: null, error: null });

  const reqSeqRef = useRef(0);
  const noteReqSeqRef = useRef(0);
  const mutatingRef = useRef(false);
  const pickerRef = useRef<HTMLDivElement>(null);
  const onCompositionLoadedRef = useRef(onCompositionLoaded);
  onCompositionLoadedRef.current = onCompositionLoaded;

  const presetId = preset.id;
  const compositionSignature = [
    preset.id,
    preset.direct_skill_count ?? preset.skill_count,
    preset.effective_skill_count ?? preset.skill_count,
    preset.bound_target_count ?? 0,
    (preset.included_preset_ids ?? []).join(","),
    (preset.included_by_preset_ids ?? []).join(","),
    presets.length,
    reloadNonce,
  ].join("|");

  // Immediately drop stale composition and note state when switching presets.
  useEffect(() => {
    setDetail(null);
    onCompositionLoadedRef.current(null);
    setMutationError(null);
    setPickerOpen(false);
    setPresetNoteState({ status: "loading", note: null, error: null });
  }, [presetId]);

  const fetchPresetNote = useCallback(async (targetPresetId: string) => {
    const seq = ++noteReqSeqRef.current;
    setPresetNoteState({ status: "loading", note: null, error: null });
    try {
      const notes = await getCurationNotes("preset");
      if (noteReqSeqRef.current !== seq) return;
      if (!Array.isArray(notes)) {
        setPresetNoteState({
          status: "error",
          note: null,
          error: "Invalid curation note response",
        });
        return;
      }
      const match = notes.find(
        (record) => record.scope === "preset" && record.target_key === targetPresetId,
      );
      setPresetNoteState({
        status: "ready",
        note: match?.note ?? null,
        error: null,
      });
    } catch (err) {
      if (noteReqSeqRef.current !== seq) return;
      setPresetNoteState({
        status: "error",
        note: null,
        error: getErrorMessage(err, "Failed to load note."),
      });
    }
  }, []);

  useEffect(() => {
    void fetchPresetNote(presetId);
  }, [presetId, fetchPresetNote]);

  useEffect(() => {
    return onCurationNotesChanged((eventDetail) => {
      if (eventDetail.scope !== "preset") return;
      if (eventDetail.targetKey && eventDetail.targetKey !== presetId) return;
      if (eventDetail.targetKey === presetId && eventDetail.note !== undefined) {
        noteReqSeqRef.current += 1;
        setPresetNoteState({
          status: "ready",
          note: eventDetail.note,
          error: null,
        });
        return;
      }
      void fetchPresetNote(presetId);
    });
  }, [presetId, fetchPresetNote]);

  const fetchComposition = useCallback(async (targetPresetId: string) => {
    const seq = ++reqSeqRef.current;
    setLoading(true);
    try {
      const raw = await getPresetComposition(targetPresetId);
      if (reqSeqRef.current !== seq) return;
      if (isValidCompositionDetail(raw) && raw.preset_id === targetPresetId) {
        setDetail(raw);
        onCompositionLoadedRef.current(raw);
      } else {
        setDetail(null);
        onCompositionLoadedRef.current(null);
      }
    } catch {
      if (reqSeqRef.current !== seq) return;
      setDetail(null);
      onCompositionLoadedRef.current(null);
    } finally {
      if (reqSeqRef.current === seq) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    void fetchComposition(presetId);
  }, [presetId, compositionSignature, fetchComposition]);

  useEffect(() => {
    return onPresetBindingsChanged(() => {
      setReloadNonce((n) => n + 1);
    });
  }, []);

  useEffect(() => {
    if (!pickerOpen) return;
    const onPointerDown = (event: MouseEvent) => {
      if (pickerRef.current && !pickerRef.current.contains(event.target as Node)) {
        setPickerOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setPickerOpen(false);
    };
    window.addEventListener("mousedown", onPointerDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [pickerOpen]);

  const presetById = useMemo(() => {
    const map = new Map<string, Preset>();
    for (const item of presets) {
      map.set(item.id, item);
    }
    return map;
  }, [presets]);

  const activeDetail = detail?.preset_id === preset.id ? detail : null;

  const directCount = activeDetail
    ? activeDetail.direct_skill_ids.length
    : getPresetDirectSkillCount(preset);
  const effectiveCount = activeDetail
    ? activeDetail.effective_skill_ids.length
    : getPresetEffectiveSkillCount(preset);
  // Keep `countsStrip` strictly additive (`direct + inherited === effective`) so
  // it matches `Sidebar`'s `N +M` badge with zero flicker on dual-membership skills (`AGY-W9-W3-9`).
  const inheritedOnlyCount = activeDetail
    ? activeDetail.inherited_skills.filter((skill) => !skill.direct).length
    : getPresetInheritedSkillCount(preset);
  const inheritedPillCount =
    inheritedFilterCount ??
    (activeDetail ? activeDetail.inherited_skills.length : inheritedOnlyCount);

  const includedPresets = useMemo(() => {
    if (activeDetail) return activeDetail.included_presets;
    return (preset.included_preset_ids ?? []).map((id) => {
      const found = presetById.get(id);
      return { id, name: found?.name ?? id, icon: found?.icon ?? null };
    });
  }, [activeDetail, preset.included_preset_ids, presetById]);

  const includedByPresets = useMemo(() => {
    if (activeDetail) return activeDetail.included_by_presets;
    return (preset.included_by_preset_ids ?? []).map((id) => {
      const found = presetById.get(id);
      return { id, name: found?.name ?? id, icon: found?.icon ?? null };
    });
  }, [activeDetail, preset.included_by_preset_ids, presetById]);

  const boundTargets = activeDetail?.bound_targets ?? [];

  const eligibleToInclude = useMemo(() => {
    const directIncludedIds = new Set(includedPresets.map((item) => item.id));
    const parentIds = new Set(includedByPresets.map((item) => item.id));
    return presets.filter((candidate) => {
      if (candidate.id === preset.id) return false;
      if (directIncludedIds.has(candidate.id)) return false;
      if (parentIds.has(candidate.id)) return false;
      return !wouldCreateIncludeCycle(preset.id, candidate.id, presets);
    });
  }, [includedByPresets, includedPresets, preset.id, presets]);

  const handleAddInclude = async (childId: string) => {
    if (mutatingRef.current) return;
    mutatingRef.current = true;
    setMutatingId(childId);
    setMutationError(null);
    setPickerOpen(false);
    try {
      await addPresetInclude(preset.id, childId);
      await onCompositionMutated();
      notifyPresetBindingsChanged();
      setReloadNonce((n) => n + 1);
    } catch (error) {
      const message = getErrorMessage(
        error,
        t("presetComposition.errors.addIncludeFailed", {
          defaultValue: "Could not include preset.",
        }),
      );
      setMutationError(message);
      toast.error(message);
    } finally {
      mutatingRef.current = false;
      setMutatingId(null);
    }
  };

  const handleRemoveInclude = async (childId: string) => {
    if (mutatingRef.current) return;
    mutatingRef.current = true;
    setMutatingId(childId);
    setMutationError(null);
    try {
      await removePresetInclude(preset.id, childId);
      await onCompositionMutated();
      notifyPresetBindingsChanged();
      setReloadNonce((n) => n + 1);
    } catch (error) {
      const message = getErrorMessage(
        error,
        t("presetComposition.errors.removeIncludeFailed", {
          defaultValue: "Could not remove included preset.",
        }),
      );
      setMutationError(message);
      toast.error(message);
    } finally {
      mutatingRef.current = false;
      setMutatingId(null);
    }
  };

  const presetIcon = getPresetIconOption(preset);
  const PresetIcon = presetIcon.icon;

  return (
    <section
      data-testid="preset-composition-header"
      className="app-panel space-y-2.5 border border-border-subtle px-4 py-3"
    >
      {/* Top strip: preset title, counts, membership filter pills, Extract Core */}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <span
            className={cn(
              "flex h-6 w-6 shrink-0 items-center justify-center rounded-md border",
              presetIcon.activeClass,
              presetIcon.colorClass,
            )}
          >
            <PresetIcon className="h-3.5 w-3.5" />
          </span>
          <h2 className="truncate text-[14px] font-semibold text-primary">
            {preset.name}
          </h2>
          {loading && <Loader2 className="h-3.5 w-3.5 animate-spin text-muted" />}
          <span
            data-testid="preset-composition-counts"
            className="text-[12px] text-muted tabular-nums"
          >
            {t("presetComposition.countsStrip", {
              effective: effectiveCount,
              direct: directCount,
              inherited: inheritedOnlyCount,
              defaultValue:
                "Effective: {{effective}} · Direct: {{direct}} · Inherited: {{inherited}}",
            })}
          </span>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <div
            role="group"
            aria-label={t("presetComposition.membershipFilterGroup", {
              defaultValue: "Filter preset membership",
            })}
            className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-bg-secondary p-0.5"
          >
            {(
              [
                {
                  key: "all" as const,
                  label: t("presetComposition.filterAll", {
                    count: effectiveCount,
                    defaultValue: "All ({{count}})",
                  }),
                },
                {
                  key: "direct" as const,
                  label: t("presetComposition.filterDirect", {
                    count: directCount,
                    defaultValue: "Direct ({{count}})",
                  }),
                },
                {
                  key: "inherited" as const,
                  label: t("presetComposition.filterInherited", {
                    count: inheritedPillCount,
                    defaultValue: "Inherited ({{count}})",
                  }),
                },
              ]
            ).map((pill) => {
              const active = presetScopeActive && membershipFilter === pill.key;
              return (
                <button
                  key={pill.key}
                  type="button"
                  data-testid={`composition-filter-${pill.key}`}
                  aria-pressed={active}
                  onClick={() => onSelectMembershipFilter(pill.key)}
                  className={cn(
                    "rounded-md px-2 py-1 text-[11px] font-medium transition-colors tabular-nums",
                    active
                      ? "bg-surface-active text-primary"
                      : "text-muted hover:bg-surface-hover hover:text-secondary",
                  )}
                >
                  {pill.label}
                </button>
              );
            })}
          </div>

          <button
            type="button"
            data-testid="composition-extract-core-btn"
            onClick={onOpenExtractCore}
            className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:border-border hover:bg-surface-hover hover:text-primary"
          >
            <Sparkles className="h-3.5 w-3.5 text-accent" />
            {t("extractCore.button", { defaultValue: "Extract Core…" })}
          </button>
        </div>
      </div>

      {/* Includes row */}
      <div className="flex flex-wrap items-center gap-1.5">
        <span className="inline-flex items-center gap-1 text-[12px] font-medium text-muted">
          <Layers className="h-3 w-3" />
          {t("presetComposition.includesLabel", { defaultValue: "Includes:" })}
        </span>
        {includedPresets.length === 0 && (
          <span className="text-[12px] text-faint">
            {t("presetComposition.noIncludes", { defaultValue: "None" })}
          </span>
        )}
        {includedPresets.map((child) => {
          const childPreset = presetById.get(child.id);
          const childEffective = childPreset
            ? getPresetEffectiveSkillCount(childPreset)
            : null;
          const busy = mutatingId === child.id;
          return (
            <span
              key={child.id}
              data-testid={`included-preset-pill-${child.id}`}
              className="inline-flex items-center gap-1 rounded-full border border-border-subtle bg-bg-secondary pl-2.5 pr-1 py-0.5 text-[12px] text-secondary"
            >
              <button
                type="button"
                onClick={() => onSelectPreset(child.id)}
                className="inline-flex items-center gap-1 font-medium text-secondary transition-colors hover:text-primary"
              >
                <span className="max-w-[160px] truncate">{child.name}</span>
                {childEffective !== null && (
                  <span className="rounded-full bg-surface px-1.5 text-[11px] text-muted tabular-nums">
                    {childEffective}
                  </span>
                )}
              </button>
              <button
                type="button"
                data-testid={`remove-include-${child.id}`}
                disabled={mutatingId !== null}
                onClick={() => void handleRemoveInclude(child.id)}
                aria-label={t("presetComposition.removeIncludeAria", {
                  name: child.name,
                  defaultValue: "Remove included preset {{name}}",
                })}
                title={t("presetComposition.removeIncludeAria", {
                  name: child.name,
                  defaultValue: "Remove included preset {{name}}",
                })}
                className="rounded-full p-0.5 text-faint transition-colors hover:bg-surface-hover hover:text-red-600 disabled:opacity-50 dark:hover:text-red-400"
              >
                {busy ? (
                  <Loader2 className="h-3 w-3 animate-spin" />
                ) : (
                  <X className="h-3 w-3" />
                )}
              </button>
            </span>
          );
        })}

        <div ref={pickerRef} className="relative">
          <button
            type="button"
            data-testid="add-include-btn"
            aria-expanded={pickerOpen}
            disabled={mutatingId !== null}
            onClick={() => setPickerOpen((open) => !open)}
            className="inline-flex items-center gap-1 rounded-full border border-dashed border-border px-2.5 py-0.5 text-[12px] font-medium text-muted transition-colors hover:border-accent hover:text-secondary disabled:opacity-50"
          >
            <Plus className="h-3 w-3" />
            {t("presetComposition.includePresetButton", {
              defaultValue: "Include preset",
            })}
          </button>

          {pickerOpen && (
            <div
              role="menu"
              data-testid="add-include-popover"
              className="absolute left-0 top-7 z-40 max-h-[220px] min-w-[210px] overflow-y-auto rounded-xl border border-border bg-surface p-1.5 shadow-xl"
            >
              {eligibleToInclude.length === 0 ? (
                <p
                  data-testid="add-include-empty"
                  className="px-2 py-1.5 text-[12px] text-muted"
                >
                  {t("presetComposition.noEligibleIncludes", {
                    defaultValue: "No eligible presets to include.",
                  })}
                </p>
              ) : (
                eligibleToInclude.map((candidate) => (
                  <button
                    key={candidate.id}
                    type="button"
                    role="menuitem"
                    data-testid={`add-include-option-${candidate.id}`}
                    onClick={() => void handleAddInclude(candidate.id)}
                    className="flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-[12px] text-secondary transition-colors hover:bg-surface-hover hover:text-primary"
                  >
                    <span className="truncate font-medium">{candidate.name}</span>
                    <span className="shrink-0 rounded-full bg-bg-secondary px-1.5 py-0.5 text-[11px] text-muted tabular-nums">
                      {getPresetEffectiveSkillCount(candidate)}
                    </span>
                  </button>
                ))
              )}
            </div>
          )}
        </div>
      </div>

      {/* Included by row */}
      {includedByPresets.length > 0 && (
        <div
          data-testid="preset-included-by-row"
          className="flex flex-wrap items-center gap-1.5"
        >
          <span className="text-[12px] font-medium text-muted">
            {t("presetComposition.includedByLabel", { defaultValue: "Included by:" })}
          </span>
          {includedByPresets.map((parent) => (
            <button
              key={parent.id}
              type="button"
              data-testid={`included-by-pill-${parent.id}`}
              onClick={() => onSelectPreset(parent.id)}
              className="inline-flex items-center gap-1 rounded-full border border-border-subtle bg-surface px-2.5 py-0.5 text-[12px] font-medium text-secondary transition-colors hover:border-border hover:bg-surface-hover hover:text-primary"
            >
              <span className="max-w-[160px] truncate">{parent.name}</span>
            </button>
          ))}
        </div>
      )}

      {/* Bound targets row */}
      {boundTargets.length > 0 && (
        <div
          data-testid="preset-bound-targets-row"
          className="flex flex-wrap items-center gap-1.5 border-t border-border-faint pt-2"
        >
          <span className="inline-flex items-center gap-1 text-[12px] font-medium text-muted">
            <Link2 className="h-3 w-3" />
            {t("presetComposition.boundTargetsLabel", {
              defaultValue: "Bound targets:",
            })}
          </span>
          {boundTargets.map((target) => {
            const isOffline = target.reachability === "offline";
            const isClean =
              !isOffline &&
              target.missing_count === 0 &&
              target.excluded_present_count === 0 &&
              target.blocked_count === 0;
            const route = resolveBoundTargetRoute(target.target_id, target.target_kind);

            return (
              <button
                key={target.target_id}
                type="button"
                data-testid={`bound-target-pill-${target.target_id}`}
                onClick={() => navigate(route)}
                className="inline-flex flex-wrap items-center gap-1.5 rounded-full border border-border-subtle bg-bg-secondary px-2.5 py-0.5 text-[12px] text-secondary transition-colors hover:border-border hover:bg-surface-hover hover:text-primary"
              >
                <span className="font-medium text-primary">
                  {target.target_display_name}
                </span>
                {isOffline ? (
                  <span className="inline-flex items-center gap-0.5 text-[11px] font-medium text-muted">
                    <WifiOff className="h-3 w-3" />
                    {t("presetComposition.targetStatus.offline", {
                      defaultValue: "Offline",
                    })}
                  </span>
                ) : isClean ? (
                  <span className="inline-flex items-center gap-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
                    <CheckCircle2 className="h-3 w-3" />
                    {t("presetComposition.targetStatus.inSync", {
                      defaultValue: "in sync",
                    })}
                  </span>
                ) : null}
                {!isOffline && target.missing_count > 0 && (
                  <span className="inline-flex items-center gap-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                    <AlertTriangle className="h-3 w-3" />
                    {t("presetComposition.targetStatus.missing", {
                      count: target.missing_count,
                      defaultValue: "{{count}} missing",
                    })}
                  </span>
                )}
                {!isOffline && target.excluded_present_count > 0 && (
                  <span className="inline-flex items-center gap-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                    <AlertTriangle className="h-3 w-3" />
                    {t("presetComposition.targetStatus.excludedPresent", {
                      count: target.excluded_present_count,
                      defaultValue: "{{count}} excluded deployed",
                    })}
                  </span>
                )}
                {!isOffline && target.blocked_count > 0 && (
                  <span className="text-[11px] font-medium text-red-700 dark:text-red-300">
                    {t("presetComposition.targetStatus.blocked", {
                      count: target.blocked_count,
                      defaultValue: "{{count}} blocked",
                    })}
                  </span>
                )}
                {!isOffline && target.ad_hoc_extra_count > 0 && (
                  <span className="text-[11px] text-muted">
                    {t("presetComposition.targetStatus.adHocExtra", {
                      count: target.ad_hoc_extra_count,
                      defaultValue: "+{{count}} ad-hoc",
                    })}
                  </span>
                )}
              </button>
            );
          })}

          <button
            type="button"
            data-testid="bound-targets-workspace-link"
            onClick={() => navigate("/global-workspace")}
            className="ml-auto inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[11px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary"
          >
            <ExternalLink className="h-3 w-3" />
            {t("presetComposition.openWorkspace", {
              defaultValue: "Manage in Workspace",
            })}
          </button>
        </div>
      )}

      {/* Preset curation note — gated on 4-state read lifecycle (CODEX-W10-W3-2) */}
      <div
        data-testid="preset-curation-note-row"
        className="border-t border-border-faint pt-2"
      >
        {presetNoteState.status === "loading" ? (
          <div
            data-testid="preset-curation-note-loading"
            className="flex items-center gap-1.5 px-2 py-1 text-[12px] text-muted"
          >
            <Loader2 className="h-3.5 w-3.5 animate-spin" aria-hidden="true" />
            <span>{t("curationNote.loading", { defaultValue: "Loading note…" })}</span>
          </div>
        ) : presetNoteState.status === "error" ? (
          <div
            role="alert"
            data-testid="preset-curation-note-error"
            className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-red-500/25 bg-red-500/10 px-2.5 py-1.5 text-[12px] text-red-600 dark:text-red-400"
          >
            <span className="min-w-0 break-words">
              {presetNoteState.error ||
                t("curationNote.loadFailed", { defaultValue: "Failed to load note." })}
            </span>
            <button
              type="button"
              data-testid="preset-curation-note-retry"
              onClick={() => void fetchPresetNote(presetId)}
              className="shrink-0 rounded-md border border-border-subtle bg-surface px-2 py-0.5 text-[12px] font-medium text-primary hover:bg-surface-hover"
            >
              {t("curationNote.retryLoad", { defaultValue: "Retry" })}
            </button>
          </div>
        ) : (
          <CurationNoteEditor
            scope="preset"
            targetKey={preset.id}
            note={presetNoteState.note}
            variant="inline"
            onSaved={(saved) =>
              setPresetNoteState({ status: "ready", note: saved, error: null })
            }
          />
        )}
      </div>

      {mutationError && (
        <div
          data-testid="composition-mutation-error"
          className="flex items-center justify-between gap-2 rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-1.5 text-[12px] text-red-700 dark:text-red-300"
        >
          <span>{mutationError}</span>
          <button
            type="button"
            onClick={() => setMutationError(null)}
            aria-label={t("common.cancel")}
            className="rounded-md p-0.5 hover:bg-red-500/15"
          >
            <X className="h-3 w-3" />
          </button>
        </div>
      )}
    </section>
  );
}
