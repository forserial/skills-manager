import { invoke } from "@tauri-apps/api/core";
import type {
  EffectiveLoadDeltaDto,
  IdentityCollisionWarningDto,
  TargetKind,
} from "./effectiveLoadApi";
import type { Preset } from "./tauri";

export type {
  EffectiveLoadDeltaDto,
  IdentityCollisionWarningDto,
  TargetKind,
};

// ── Shared Status & Diagnostic Enums (exact Rust serde contracts) ──

export type PresetReachability = "online" | "offline" | (string & {});

export type PresetCompositionDiagnosticKind =
  | "cycle_skipped"
  | "dangling_preset"
  | "unreadable_file"
  | (string & {});

export type PresetSkillDriftStatus =
  | "in_sync"
  | "missing"
  | "blocked_disabled"
  | "blocked_foreign"
  | "excluded_present"
  | "excluded_absent"
  | "ad_hoc_extra";

export type TargetReconcileActionKind =
  | "deploy"
  | "undeploy_excluded"
  | "prune_extra"
  | "blocked_disabled"
  | "blocked_foreign"
  | "blocked_conflict"
  | "blocked_source_offline"
  | "failed"
  | (string & {});

export type TargetReconcileStatus =
  | "reconciled"
  | "in_sync"
  | "partial"
  | "target_disabled"
  | "target_offline"
  | (string & {});

export type TargetReconcilePreviewStatus =
  | "ready"
  | "target_disabled"
  | "target_offline"
  | (string & {});

export type UnbindPresetStatus =
  | "ok"
  | "not_bound"
  | "partial"
  | "target_disabled"
  | "target_offline"
  | "error"
  | (string & {});

// ── Composable Preset DAG DTOs (src-tauri/src/core/preset_composition.rs & commands/presets.rs) ──

export interface PresetCompositionDiagnostic {
  preset_id: string;
  included_preset_id?: string | null;
  kind: PresetCompositionDiagnosticKind;
  message: string;
}

export interface PresetSummaryRef {
  id: string;
  name: string;
  icon?: string | null;
}

export interface BoundTargetSummaryRef {
  target_id: string;
  display_name: string;
  kind: TargetKind | (string & {});
}

export interface PresetProvenanceSkill {
  skill_id: string;
  direct: boolean;
  via_chains?: PresetSummaryRef[][];
}

export interface PresetBoundTargetDriftSummary {
  target_id: string;
  target_display_name: string;
  target_kind: TargetKind | (string & {});
  reachability: PresetReachability;
  in_sync_count: number;
  missing_count: number;
  excluded_present_count: number;
  blocked_count: number;
  ad_hoc_extra_count: number;
}

export interface PresetCompositionDetailDto {
  preset_id: string;
  preset_name: string;
  direct_skill_ids: string[];
  effective_skill_ids: string[];
  inherited_skills: PresetProvenanceSkill[];
  supplying_preset_ids_by_skill: Record<string, string[]>;
  included_presets: PresetSummaryRef[];
  included_by_presets: PresetSummaryRef[];
  bound_targets: PresetBoundTargetDriftSummary[];
}

export interface PresetDeleteImpact {
  preset_id: string;
  preset_name: string;
  parent_presets: PresetSummaryRef[];
  bound_targets: BoundTargetSummaryRef[];
}

export interface ExtractCorePresetResult {
  dry_run: boolean;
  applicable: boolean;
  inapplicable_reason?: string | null;
  created_preset_id?: string | null;
  name: string;
  min_overlap: number;
  extracted_skill_ids: string[];
  updated_source_preset_ids: string[];
  skipped_source_preset_ids: string[];
  removed_direct_membership_count: number;
}

// ── Target Preset Binding, Drift & Reconcile DTOs (src-tauri/src/core/preset_bindings.rs & commands/preset_bindings.rs) ──

export interface TargetPresetBindingRecord {
  target_id: string;
  preset_id: string;
  created_at: number;
  updated_at: number;
}

export interface TargetPresetExclusionRecord {
  target_id: string;
  skill_id: string;
  reason?: string | null;
  created_at: number;
}

export interface TargetPresetDriftSkill {
  skill_id: string;
  skill_name: string;
  status: PresetSkillDriftStatus;
  supplied_by?: PresetSummaryRef[][];
  supplying_preset_ids?: string[];
  exclusion_reason?: string | null;
  deployment_id?: string | null;
  target_path?: string | null;
  active_deployment_ids?: string[];
  active_relative_paths?: string[];
  active_target_paths?: string[];
}

export interface TargetPresetDriftReport {
  target_id: string;
  target_display_name: string;
  target_kind: TargetKind;
  target_enabled: boolean;
  reachability: PresetReachability;
  reachability_reason?: string | null;
  bound_presets: PresetSummaryRef[];
  desired_count: number;
  in_sync_count: number;
  missing_count: number;
  blocked_disabled_count: number;
  blocked_foreign_count: number;
  excluded_present_count: number;
  excluded_absent_count: number;
  ad_hoc_extra_count: number;
  is_drifted: boolean;
  items: TargetPresetDriftSkill[];
}

export interface TargetReconcileActionItem {
  skill_id: string;
  skill_name: string;
  action: TargetReconcileActionKind;
  deployment_id?: string | null;
  relative_path?: string | null;
  target_path?: string | null;
  message?: string | null;
  /** True only when `blocked_conflict` is unpushed copy edits discardable via `allowDiscardCopyEdits`. */
  discardable_copy_edits?: boolean;
}

export interface TargetReconcileResult {
  ok: boolean;
  dry_run: boolean;
  target_id: string;
  target_display_name: string;
  status: TargetReconcileStatus;
  status_reason?: string | null;
  deployed: TargetReconcileActionItem[];
  undeployed: TargetReconcileActionItem[];
  pruned: TargetReconcileActionItem[];
  blocked: TargetReconcileActionItem[];
  failed: TargetReconcileActionItem[];
  identity_warnings?: IdentityCollisionWarningDto[];
}

export interface SurfaceImpactPreviewItem {
  surface_id: string;
  display_name: string;
  delta: EffectiveLoadDeltaDto;
}

export interface SurfaceImpactErrorItem {
  surface_id: string;
  display_name: string;
  reason: string;
}

export interface TargetReconcileImpactPreview {
  target_id: string;
  target_status: TargetReconcilePreviewStatus;
  target_status_reason?: string | null;
  drift: TargetPresetDriftReport;
  planned_additions: string[];
  planned_removals: string[];
  planned_removal_paths?: string[];
  blocked_additions?: TargetReconcileActionItem[];
  blocked_removals?: TargetReconcileActionItem[];
  surface_impacts: SurfaceImpactPreviewItem[];
  surface_errors?: SurfaceImpactErrorItem[];
  identity_warnings?: IdentityCollisionWarningDto[];
}

export interface UnbindPresetResult {
  ok: boolean;
  dry_run: boolean;
  target_id: string;
  preset_id: string;
  keep_deployed: boolean;
  was_bound: boolean;
  status: UnbindPresetStatus;
  status_reason?: string | null;
  binding_retained: boolean;
  undeployed_skill_ids: string[];
  undeployed_paths?: string[];
  preserved_shared_skill_ids: string[];
  blocked: TargetReconcileActionItem[];
  failed: TargetReconcileActionItem[];
}

export interface SuggestedTargetPresetBinding {
  target_id: string;
  target_display_name: string;
  preset_id: string;
  preset_name: string;
  matched_count: number;
  effective_count: number;
  missing_skill_ids: string[];
  suggested_exclusions: string[];
  coverage_ratio: number;
}

export interface BindPresetToTargetResponse {
  binding: TargetPresetBindingRecord;
  reconcile?: TargetReconcileResult | null;
}

export interface SetTargetSkillExclusionResponse {
  target_id: string;
  skill_id: string;
  excluded: boolean;
  reconcile?: TargetReconcileResult | null;
}

export interface SuggestTargetBindingsResponse {
  suggestions: SuggestedTargetPresetBinding[];
  applied_bindings: number;
  applied_exclusions: number;
}

export interface SelectedTargetBindingSuggestionInput {
  target_id: string;
  preset_id: string;
  excluded_skill_ids: string[];
}

export interface AppliedTargetBindingSuggestionReceipt {
  target_id: string;
  ok: boolean;
  applied_preset_ids: string[];
  applied_excluded_skill_ids: string[];
  error?: string | null;
}

export interface ApplyTargetBindingSuggestionsResponse {
  ok: boolean;
  applied_targets: number;
  failed_targets: number;
  applied_bindings: number;
  applied_exclusions: number;
  results: AppliedTargetBindingSuggestionReceipt[];
}

// ── IPC Parameter Types ──

export interface ExtractCorePresetParams {
  newName: string;
  description?: string | null;
  icon?: string | null;
  sourcePresetIds: string[];
  minOverlap?: number | null;
}

export interface ListTargetPresetBindingsFilter {
  targetId?: string | null;
  presetId?: string | null;
}

export interface ListTargetSkillExclusionsFilter {
  targetId?: string | null;
  skillId?: string | null;
}

export interface BindPresetToTargetParams {
  targetId: string;
  presetId: string;
  reconcileNow?: boolean;
}

export interface UnbindPresetFromTargetParams {
  targetId: string;
  presetId: string;
  /** When omitted, backend defaults to `false` (smart-unbind exclusive skills, keep shared). */
  keepDeployed?: boolean | null;
  allowDiscardCopyEdits?: boolean;
  dryRun?: boolean;
}

export interface SetTargetSkillExclusionParams {
  targetId: string;
  skillId: string;
  excluded: boolean;
  reason?: string | null;
  reconcileNow?: boolean;
}

export interface PreviewTargetPresetReconcileParams {
  targetId: string;
  pruneExtras?: boolean;
  includeSurfaceImpact?: boolean;
}

export interface ReconcileTargetPresetsParams {
  targetId: string;
  pruneExtras?: boolean;
  allowDiscardCopyEdits?: boolean;
  dryRun?: boolean;
}

export interface ReconcileAllTargetPresetsParams {
  presetId?: string | null;
  pruneExtras?: boolean;
  allowDiscardCopyEdits?: boolean;
  dryRun?: boolean;
}

export interface SuggestTargetPresetBindingsParams {
  targetId?: string | null;
  apply?: boolean;
}

// ── Composable Preset DAG IPC Wrappers (7 commands) ──

export const getPresetComposition = (presetId: string) =>
  invoke<PresetCompositionDetailDto>("get_preset_composition", { presetId });

export const setPresetIncludes = (presetId: string, includedPresetIds: string[]) =>
  invoke<void>("set_preset_includes", { presetId, includedPresetIds });

export const addPresetInclude = (presetId: string, includedPresetId: string) =>
  invoke<void>("add_preset_include", { presetId, includedPresetId });

export const removePresetInclude = (presetId: string, includedPresetId: string) =>
  invoke<void>("remove_preset_include", { presetId, includedPresetId });

export const previewExtractCorePreset = (params: ExtractCorePresetParams) =>
  invoke<ExtractCorePresetResult>("preview_extract_core_preset", {
    newName: params.newName,
    description: params.description ?? null,
    icon: params.icon ?? null,
    sourcePresetIds: params.sourcePresetIds,
    minOverlap: params.minOverlap ?? null,
  });

export const extractCorePreset = (params: ExtractCorePresetParams) =>
  invoke<ExtractCorePresetResult>("extract_core_preset", {
    newName: params.newName,
    description: params.description ?? null,
    icon: params.icon ?? null,
    sourcePresetIds: params.sourcePresetIds,
    minOverlap: params.minOverlap ?? null,
  });

export const previewDeletePreset = (id: string) =>
  invoke<PresetDeleteImpact>("preview_delete_preset", { id });

// ── Target Preset Binding, Drift & Reconcile IPC Wrappers (11 commands) ──

export const listTargetPresetBindings = (filter?: ListTargetPresetBindingsFilter) =>
  invoke<TargetPresetBindingRecord[]>("list_target_preset_bindings", {
    targetId: filter?.targetId ?? null,
    presetId: filter?.presetId ?? null,
  });

export const listTargetSkillExclusions = (filter?: ListTargetSkillExclusionsFilter) =>
  invoke<TargetPresetExclusionRecord[]>("list_target_skill_exclusions", {
    targetId: filter?.targetId ?? null,
    skillId: filter?.skillId ?? null,
  });

export const bindPresetToTarget = (params: BindPresetToTargetParams) =>
  invoke<BindPresetToTargetResponse>("bind_preset_to_target", {
    targetId: params.targetId,
    presetId: params.presetId,
    reconcileNow: params.reconcileNow ?? false,
  });

export const unbindPresetFromTarget = (params: UnbindPresetFromTargetParams) =>
  invoke<UnbindPresetResult>("unbind_preset_from_target", {
    targetId: params.targetId,
    presetId: params.presetId,
    keepDeployed: params.keepDeployed ?? null,
    allowDiscardCopyEdits: params.allowDiscardCopyEdits ?? false,
    dryRun: params.dryRun ?? false,
  });

export const setTargetSkillExclusion = (params: SetTargetSkillExclusionParams) =>
  invoke<SetTargetSkillExclusionResponse>("set_target_skill_exclusion", {
    targetId: params.targetId,
    skillId: params.skillId,
    excluded: params.excluded,
    reason: params.reason ?? null,
    reconcileNow: params.reconcileNow ?? false,
  });

export const getTargetPresetDrift = (targetId: string) =>
  invoke<TargetPresetDriftReport>("get_target_preset_drift", { targetId });

export const getAllTargetPresetDrifts = (targetIds?: string[] | null) =>
  invoke<TargetPresetDriftReport[]>("get_all_target_preset_drifts", {
    targetIds: targetIds ?? null,
  });

export const previewTargetPresetReconcile = (params: PreviewTargetPresetReconcileParams) =>
  invoke<TargetReconcileImpactPreview>("preview_target_preset_reconcile", {
    targetId: params.targetId,
    pruneExtras: params.pruneExtras ?? false,
    includeSurfaceImpact: params.includeSurfaceImpact ?? true,
  });

export const reconcileTargetPresets = (params: ReconcileTargetPresetsParams) =>
  invoke<TargetReconcileResult>("reconcile_target_presets", {
    targetId: params.targetId,
    pruneExtras: params.pruneExtras ?? false,
    allowDiscardCopyEdits: params.allowDiscardCopyEdits ?? false,
    dryRun: params.dryRun ?? false,
  });

export const reconcileAllTargetPresets = (params?: ReconcileAllTargetPresetsParams) =>
  invoke<TargetReconcileResult[]>("reconcile_all_target_presets", {
    presetId: params?.presetId ?? null,
    pruneExtras: params?.pruneExtras ?? false,
    allowDiscardCopyEdits: params?.allowDiscardCopyEdits ?? false,
    dryRun: params?.dryRun ?? false,
  });

export const suggestTargetPresetBindings = (params?: SuggestTargetPresetBindingsParams) =>
  invoke<SuggestTargetBindingsResponse>("suggest_target_preset_bindings", {
    targetId: params?.targetId ?? null,
    apply: params?.apply ?? false,
  });

export const applySelectedTargetBindingSuggestions = (
  selections: SelectedTargetBindingSuggestionInput[],
) =>
  invoke<ApplyTargetBindingSuggestionsResponse>(
    "apply_selected_target_binding_suggestions",
    { selections },
  );

// ── Shared Pure Helpers for W3-A / W3-B UI Lanes ──

type PresetCountFields = Pick<
  Preset,
  "skill_count" | "direct_skill_count" | "effective_skill_count"
>;

export function getPresetDirectSkillCount(preset: PresetCountFields): number {
  return Math.max(0, preset.direct_skill_count ?? preset.skill_count);
}

export function getPresetEffectiveSkillCount(preset: PresetCountFields): number {
  const direct = getPresetDirectSkillCount(preset);
  return Math.max(direct, preset.effective_skill_count ?? direct);
}

export function getPresetInheritedSkillCount(preset: PresetCountFields): number {
  return Math.max(
    0,
    getPresetEffectiveSkillCount(preset) - getPresetDirectSkillCount(preset),
  );
}

export interface TargetPresetDriftSummaryCounts {
  boundPresetCount: number;
  desiredCount: number;
  inSyncCount: number;
  missingCount: number;
  excludedPresentCount: number;
  blockedCount: number;
  actionableDriftCount: number;
  totalDriftCount: number;
  adHocExtraCount: number;
  isDrifted: boolean;
  isCleanlyInSync: boolean;
}

type TargetPresetDriftSummaryInput = Pick<
  TargetPresetDriftReport,
  | "target_enabled"
  | "reachability"
  | "bound_presets"
  | "desired_count"
  | "in_sync_count"
  | "missing_count"
  | "blocked_disabled_count"
  | "blocked_foreign_count"
  | "excluded_present_count"
  | "ad_hoc_extra_count"
  | "is_drifted"
>;

export function isTargetPresetDriftClean(
  report: Pick<
    TargetPresetDriftReport,
    "target_enabled" | "reachability" | "bound_presets" | "is_drifted"
  >,
): boolean {
  return (
    report.bound_presets.length > 0 &&
    report.target_enabled &&
    report.reachability === "online" &&
    !report.is_drifted
  );
}

export function summarizeTargetPresetDrift(
  report: TargetPresetDriftSummaryInput,
): TargetPresetDriftSummaryCounts {
  const blockedCount = report.blocked_disabled_count + report.blocked_foreign_count;
  const actionableDriftCount = report.missing_count + report.excluded_present_count;

  return {
    boundPresetCount: report.bound_presets.length,
    desiredCount: report.desired_count,
    inSyncCount: report.in_sync_count,
    missingCount: report.missing_count,
    excludedPresentCount: report.excluded_present_count,
    blockedCount,
    actionableDriftCount,
    totalDriftCount: actionableDriftCount + blockedCount,
    adHocExtraCount: report.ad_hoc_extra_count,
    isDrifted: report.is_drifted,
    isCleanlyInSync: isTargetPresetDriftClean(report),
  };
}
