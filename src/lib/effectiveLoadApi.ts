import { invoke } from "@tauri-apps/api/core";

// ── Shared Target & Surface Enums (exact Rust serde contracts) ──

export type TargetKind =
  | "global_agent"
  | "shared_dir"
  | "agent_instance"
  | "project_dir"
  | "linked_workspace";

export type OwnershipClass =
  | "agent_authored"
  | "vendor_bundled"
  | "vendor_bundled_edited"
  | "third_party"
  | "broken_link"
  | "archived"
  | "stray"
  | "library_match"
  | "library_diverged";

export type CollisionPolicy =
  | "first_wins_by_name"
  | "loads_all_duplicates"
  | "namespaced_vendor";

export type PromptListingFormat = "name_desc_path" | "compact_name_path";

export type EffectiveEntryStatus =
  | "active"
  | "hidden_dmi"
  | "shadowed"
  | "duplicate_loaded"
  | "broken_link"
  | "foreign_replaced";

// ── Declarative Agent Surface DTOs (src-tauri/src/core/agent_surfaces.rs) ──

export type SurfaceRootKind =
  | { kind: "project_relative"; relative_dir: string; recursive: boolean }
  | { kind: "shared_user_dir" }
  | { kind: "global_agent_dir"; agent_key: string; recursive: boolean }
  | { kind: "instance_target_dir"; target_id: string; recursive: boolean }
  | { kind: "vendor_system_dir"; relative_to_home: string }
  | { kind: "vendor_synced_dir"; relative_to_home: string }
  | { kind: "vendor_antigravity_plugins" }
  | { kind: "vendor_codex_plugins" }
  | { kind: "vendor_claude_plugins" }
  | { kind: "custom_path"; path: string; recursive: boolean };

export interface SurfaceReadRoot {
  label: string;
  root: SurfaceRootKind;
  is_vendor_tier: boolean;
  resolved_path?: string | null;
  target_id?: string | null;
}

export interface TokenBudgetSpec {
  ceiling_tokens: number;
  shared_budget_note: string;
}

export interface AgentSurfaceSpec {
  surface_id: string;
  display_name: string;
  primary_agent_key: string;
  instance_target_id?: string | null;
  read_roots: SurfaceReadRoot[];
  collision_policy: CollisionPolicy;
  prompt_format: PromptListingFormat;
  honors_disable_model_invocation: boolean;
  token_budget?: TokenBudgetSpec | null;
  default_hidden?: boolean;
  hidden: boolean;
  is_builtin: boolean;
}

export interface ExtraReadRootOverride {
  label: string;
  path: string;
  recursive: boolean;
}

export interface SurfaceOverrideConfig {
  hidden?: boolean | null;
  ceiling_tokens_override?: number | null;
  extra_read_roots?: ExtraReadRootOverride[];
}

export type SurfaceOverridesMap = Record<string, SurfaceOverrideConfig>;

// ── Effective Load Evaluation DTOs (src-tauri/src/core/effective_load.rs) ──

export interface RootSkipReasonDto {
  root_label: string;
  path?: string | null;
  kind: string;
  message: string;
}

export type EffectiveLoadActionHint =
  | {
      action: "undeploy_from_target";
      skill_id: string;
      target_id: string;
      target_label: string;
    }
  | {
      action: "forget_deployment_db_only";
      deployment_id: string;
      target_id: string;
    }
  | {
      action: "relink_deployment";
      deployment_id: string;
      skill_id: string;
      target_id: string;
      expected_link_target?: string | null;
      expect_broken_link?: boolean;
    }
  | {
      action: "remove_broken_link";
      target_id: string;
      entry_id: string;
      path: string;
    }
  | {
      action: "scan_target";
      target_id: string;
      target_label: string;
    }
  | {
      action: "inspect_shadow_diff";
      winner_path: string;
      shadowed_path: string;
    }
  | {
      action: "open_skill_detail";
      skill_id: string;
    };

export interface EffectiveLoadBudgetDto {
  ceiling_tokens?: number | null;
  user_roots_tokens: number;
  vendor_tiers_tokens: number;
  total_tokens: number;
  utilization_pct?: number | null;
  format: PromptListingFormat;
  is_estimate: boolean;
  note: string;
}

export interface EffectiveLoadCountsDto {
  active_visible: number;
  hidden_dmi: number;
  shadowed: number;
  duplicate_loaded: number;
  name_collisions: number;
  broken_links: number;
  foreign_replaced: number;
  vendor_tier_entries: number;
}

export interface EvaluatedSurfaceRootDto {
  rank: number;
  label: string;
  kind: SurfaceRootKind;
  path?: string | null;
  target_id?: string | null;
  is_vendor_tier: boolean;
  available: boolean;
  skip_reason?: RootSkipReasonDto | null;
  total_entries: number;
  active_count: number;
  shadowed_count: number;
  duplicate_count: number;
  hidden_dmi_count: number;
  broken_count: number;
  estimated_tokens: number;
}

export interface EffectiveSkillEntryDto {
  frontmatter_name: string;
  normalized_key: string;
  slug: string;
  relative_path: string;
  source_root_rank: number;
  source_root_label: string;
  source_root_kind: SurfaceRootKind;
  target_id?: string | null;
  deployment_id?: string | null;
  skill_id?: string | null;
  target_entry_id?: string | null;
  path: string;
  link_target?: string | null;
  status: EffectiveEntryStatus;
  shadowed_by_path?: string | null;
  ownership_class?: OwnershipClass | null;
  owner_hint?: string | null;
  description_len: number;
  disable_model_invocation: boolean;
  estimated_tokens: number;
  is_vendor_tier: boolean;
  is_foreign_replaced: boolean;
  has_name_collision: boolean;
  resolved_target_identity?: string | null;
  preset_provenance?: string[];
  bound_preset_ids?: string[];
  is_ad_hoc_on_bound_target?: boolean;
  remediations?: EffectiveLoadActionHint[];
}

export type CompareEffectiveSkillStatus =
  | "identical"
  | "different"
  | "incomplete";

export interface CompareEffectiveSkillPathsDto {
  left_path: string;
  right_path: string;
  left_exists: boolean;
  right_exists: boolean;
  identical_content: boolean;
  comparison_status?: CompareEffectiveSkillStatus;
  left_bytes?: number | null;
  right_bytes?: number | null;
  left_name?: string | null;
  right_name?: string | null;
  left_excerpt?: string | null;
  right_excerpt?: string | null;
  warning?: string | null;
}

export interface EffectiveLoadReportDto {
  surface_id: string;
  display_name: string;
  primary_agent_key: string;
  collision_policy: CollisionPolicy;
  prompt_format: PromptListingFormat;
  honors_disable_model_invocation: boolean;
  include_vendor_tiers: boolean;
  project_id?: string | null;
  project_name?: string | null;
  project_root_path?: string | null;
  evaluated_at: number;
  roots: EvaluatedSurfaceRootDto[];
  incomplete_roots: RootSkipReasonDto[];
  budget: EffectiveLoadBudgetDto;
  counts: EffectiveLoadCountsDto;
  entries: EffectiveSkillEntryDto[];
  remediations?: EffectiveLoadActionHint[];
}

// ── Track 2 Delta Simulation DTOs ──

export interface SimulatedSkillAddition {
  target_id?: string | null;
  root_path?: string | null;
  skill_id?: string | null;
  slug: string;
  frontmatter_name?: string | null;
  description_len?: number;
  disable_model_invocation?: boolean;
}

export interface SimulatedSkillRemoval {
  target_id?: string | null;
  slug_or_skill_id: string;
}

export interface EffectiveLoadSimulationInput {
  additions: SimulatedSkillAddition[];
  removals: SimulatedSkillRemoval[];
}

export interface SimulatedEntryChangeDto {
  frontmatter_name: string;
  normalized_key: string;
  slug: string;
  path: string;
  target_id?: string | null;
  skill_id?: string | null;
  estimated_tokens: number;
}

export interface EffectiveLoadDeltaDto {
  surface_id: string;
  before_tokens: number;
  after_tokens: number;
  token_delta: number;
  newly_active: SimulatedEntryChangeDto[];
  newly_shadowed: SimulatedEntryChangeDto[];
  newly_unshadowed: SimulatedEntryChangeDto[];
  new_duplicates: SimulatedEntryChangeDto[];
  new_name_collisions: SimulatedEntryChangeDto[];
}

// ── Remediation Command Outcome DTOs ──

export interface IdentityCollisionWarningDto {
  frontmatter_name: string;
  normalized_key: string;
  target_id: string;
  candidate_skill_id: string;
  candidate_relative_path: string;
  colliding_relative_path: string;
  colliding_path: string;
  colliding_skill_id?: string | null;
  colliding_source: string;
  message: string;
}

export interface EffectiveLoadDeployOutcomeDto {
  ok: boolean;
  dry_run: boolean;
  changed: boolean;
  skill_id: string;
  skill_name: string;
  target_id: string;
  target_display_name: string;
  target_kind: TargetKind;
  deployment_id?: string | null;
  relative_path: string;
  target_path: string;
  mode: string;
  deployed_tree_oid?: string | null;
  identity_warnings?: IdentityCollisionWarningDto[];
}

export interface EffectiveLoadUndeployOutcomeDto {
  ok: boolean;
  dry_run: boolean;
  changed: boolean;
  removed_from_disk: boolean;
  removed_db_record: boolean;
  skill_id: string;
  skill_name: string;
  target_id: string;
  target_display_name: string;
  target_kind: TargetKind;
  deployment_id?: string | null;
  relative_path?: string | null;
  target_path?: string | null;
}

export interface EffectiveLoadRemoveBrokenLinkOutcomeDto {
  ok: boolean;
  dry_run: boolean;
  entry_id: string;
  target_id: string;
  target_display_name: string;
  relative_path: string;
  path: string;
  link_target?: string | null;
  removed_from_disk: boolean;
  db_entry_removed: boolean;
  pruned_parent_dirs?: string[];
}

export interface EffectiveLoadPointerReconcileItemDto {
  deployment_id: string;
  skill_id: string;
  skill_name: string;
  target_id: string;
  target_display_name: string;
  target_path: string;
  relative_path: string;
  previous_status: string;
  observed_status: string;
  changed: boolean;
  is_broken_link: boolean;
  actual_link_target?: string | null;
  owner_hint?: string | null;
  reason?: string | null;
}

export interface EffectiveLoadSkippedReconcileTargetDto {
  target_id: string;
  display_name: string;
  reason: string;
}

export interface EffectiveLoadPointerReconcileReportDto {
  dry_run: boolean;
  targets_checked: number;
  deployments_checked: number;
  updated_count: number;
  ok_count: number;
  foreign_replaced_count: number;
  missing_count: number;
  broken_link_count: number;
  skipped_targets: EffectiveLoadSkippedReconcileTargetDto[];
  unverified_warnings?: string[];
  items: EffectiveLoadPointerReconcileItemDto[];
}

export interface EffectiveLoadScanSummaryDto {
  target_id: string;
  display_name: string;
  kind: TargetKind;
  agent_key: string;
  complete: boolean;
  skipped_offline: boolean;
  skip_reason?: string | null;
  tracked_deployments: number;
  reconciled_symlinks: number;
  agent_authored_count: number;
  vendor_bundled_count: number;
  vendor_bundled_edited_count: number;
  library_match_count: number;
  library_diverged_count: number;
  third_party_count: number;
  broken_link_count?: number;
  pruned_entries: number;
}

// ── Effective Load Evaluation & Override IPC Wrappers ──

export const SURFACE_READSET_OVERRIDES_SETTING_KEY = "surface_readset_overrides";

export const listEffectiveLoadSurfaces = (includeHidden = false) =>
  invoke<AgentSurfaceSpec[]>("list_effective_load_surfaces", { includeHidden });

export interface EvaluateEffectiveLoadSurfaceParams {
  surfaceId: string;
  projectId?: string | null;
  includeVendorTiers?: boolean;
}

export const evaluateEffectiveLoadSurface = (
  params: EvaluateEffectiveLoadSurfaceParams
) =>
  invoke<EffectiveLoadReportDto>("evaluate_effective_load_surface", {
    surfaceId: params.surfaceId,
    projectId: params.projectId ?? null,
    includeVendorTiers: params.includeVendorTiers ?? true,
  });

export interface EvaluateAllEffectiveLoadSurfacesParams {
  projectId?: string | null;
  includeVendorTiers?: boolean;
}

export const evaluateAllEffectiveLoadSurfaces = (
  params?: EvaluateAllEffectiveLoadSurfacesParams
) =>
  invoke<EffectiveLoadReportDto[]>("evaluate_all_effective_load_surfaces", {
    projectId: params?.projectId ?? null,
    includeVendorTiers: params?.includeVendorTiers ?? true,
  });

export interface PreviewEffectiveLoadDeltaParams {
  surfaceId: string;
  projectId?: string | null;
  includeVendorTiers?: boolean;
  delta: EffectiveLoadSimulationInput;
}

export const previewEffectiveLoadDelta = (
  params: PreviewEffectiveLoadDeltaParams
) =>
  invoke<EffectiveLoadDeltaDto>("preview_effective_load_delta", {
    surfaceId: params.surfaceId,
    projectId: params.projectId ?? null,
    includeVendorTiers: params.includeVendorTiers ?? true,
    delta: params.delta,
  });

export function parseSurfaceReadsetOverrides(
  raw: string | null | undefined
): SurfaceOverridesMap {
  if (raw === undefined || raw === null || raw.trim() === "") {
    return {};
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (err) {
    throw new Error(
      `Stored ${SURFACE_READSET_OVERRIDES_SETTING_KEY} setting contains malformed JSON: ${
        err instanceof Error ? err.message : String(err)
      }`
    );
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error(
      `Stored ${SURFACE_READSET_OVERRIDES_SETTING_KEY} setting must be a JSON object.`
    );
  }
  return parsed as SurfaceOverridesMap;
}

export interface SurfaceReadsetOverridesSnapshot {
  rawJson: string | null;
  overrides: SurfaceOverridesMap;
}

export const loadSurfaceReadsetOverridesSnapshot =
  async (): Promise<SurfaceReadsetOverridesSnapshot> => {
    const raw = await invoke<string | null>("get_settings", {
      key: SURFACE_READSET_OVERRIDES_SETTING_KEY,
    });
    const overrides = parseSurfaceReadsetOverrides(raw);
    const rawJson = typeof raw === "string" && raw.length > 0 ? raw : null;
    return { rawJson, overrides };
  };

export const loadSurfaceReadsetOverrides =
  async (): Promise<SurfaceOverridesMap> =>
    (await loadSurfaceReadsetOverridesSnapshot()).overrides;

export const compareEffectiveSkillPaths = (
  leftPath: string,
  rightPath: string
) =>
  invoke<CompareEffectiveSkillPathsDto>("compare_effective_skill_paths", {
    leftPath,
    rightPath,
  });

export interface SaveSurfaceReadsetOverridesOptions {
  checkExpectedRaw?: boolean;
  expectedRawJson?: string | null;
}

export const saveSurfaceReadsetOverrides = (
  overrides: SurfaceOverridesMap,
  options?: SaveSurfaceReadsetOverridesOptions
) =>
  invoke<AgentSurfaceSpec[]>(
    "save_surface_readset_overrides",
    options?.checkExpectedRaw
      ? {
          overrides,
          checkExpectedRaw: true,
          expectedRawJson: options.expectedRawJson ?? null,
        }
      : { overrides }
  );

export const resetSurfaceReadsetOverride = (surfaceId?: string | null) =>
  invoke<AgentSurfaceSpec[]>("reset_surface_readset_override", {
    surfaceId: surfaceId ?? null,
  });

// ── Self-Contained 1-Click Remediation IPC Wrappers ──

export const undeploySkillFromTargetForEffectiveLoad = (
  skillId: string,
  targetId: string,
  options?: { dryRun?: boolean; discardUnpushedCopyEdits?: boolean }
) =>
  invoke<EffectiveLoadUndeployOutcomeDto>("undeploy_skill_from_target", {
    skillId,
    targetId,
    discardUnpushedCopyEdits: options?.discardUnpushedCopyEdits ?? false,
    dryRun: options?.dryRun ?? false,
  });

export const relinkTrackedDeploymentForEffectiveLoad = (
  deploymentId: string,
  options?: {
    expectedLinkTarget?: string | null;
    expectBrokenLink?: boolean | null;
  }
) =>
  invoke<EffectiveLoadDeployOutcomeDto>("relink_tracked_deployment", {
    deploymentId,
    expectedLinkTarget: options?.expectedLinkTarget ?? null,
    expectBrokenLink: options?.expectBrokenLink ?? null,
  });

export const relinkSkillToTargetForEffectiveLoad = (
  skillId: string,
  targetId: string,
  options?: {
    modeOverride?: string | null;
    categoryRelDir?: string | null;
    forceOverwriteDiverged?: boolean;
    dryRun?: boolean;
  }
) =>
  invoke<EffectiveLoadDeployOutcomeDto>("deploy_skill_to_target", {
    skillId,
    targetId,
    modeOverride: options?.modeOverride ?? null,
    categoryRelDir: options?.categoryRelDir ?? null,
    forceOverwriteDiverged: options?.forceOverwriteDiverged ?? false,
    dryRun: options?.dryRun ?? false,
  });

/**
 * Drops a `foreign_replaced`, broken, or missing deployment row from SQLite
 * without touching disk (`CODEX-W8-W3-1`).
 */
export const forgetDeploymentDbOnlyForEffectiveLoad = (
  deploymentId: string,
  options?: { markExternalOwned?: boolean; requireMissingOnDisk?: boolean }
) =>
  invoke<unknown>("forget_deployment_db_only", {
    deploymentId,
    markExternalOwned: options?.markExternalOwned ?? true,
    requireMissingOnDisk: options?.requireMissingOnDisk ?? false,
  });

export const removeBrokenLinkForEffectiveLoad = (
  entryId: string,
  options?: { dryRun?: boolean }
) =>
  invoke<EffectiveLoadRemoveBrokenLinkOutcomeDto>("remove_broken_link_entry", {
    entryId,
    dryRun: options?.dryRun ?? false,
  });

export const scanTargetForEffectiveLoad = (targetId: string) =>
  invoke<EffectiveLoadScanSummaryDto>("scan_deployment_target", { targetId });

export const reconcileGlobalPointersForEffectiveLoad = (options?: {
  targetId?: string | null;
  dryRun?: boolean;
}) =>
  invoke<EffectiveLoadPointerReconcileReportDto>(
    "reconcile_global_deployment_pointers",
    {
      targetId: options?.targetId ?? null,
      dryRun: options?.dryRun ?? false,
    }
  );

// ── Cross-Lane Deep-Link Resolution (?surface > ?target > ?agent) ──

export interface SurfaceDeepLinkQuery {
  surface?: string | null;
  target?: string | null;
  agent?: string | null;
}

/**
 * Resolves the initial surface selection from URL query parameters according to
 * the locked W3-A/W3-B deep-link contract:
 * 1. `?surface=<surface_id>`
 * 2. `?target=<target_id>` (matching `instance_target_id` first, then read roots)
 * 3. `?agent=<agent_key>` (preferring built-in primary surface over instance surfaces)
 * 4. First available surface as fallback.
 */
export function resolveInitialSurfaceId(
  surfaces: readonly AgentSurfaceSpec[],
  query: SurfaceDeepLinkQuery
): string | null {
  if (surfaces.length === 0) return null;

  const surfaceParam = query.surface?.trim();
  if (surfaceParam) {
    const exact = surfaces.find((s) => s.surface_id === surfaceParam);
    if (exact) return exact.surface_id;
    const ci = surfaces.find(
      (s) => s.surface_id.toLowerCase() === surfaceParam.toLowerCase()
    );
    if (ci) return ci.surface_id;
  }

  const targetParam = query.target?.trim();
  if (targetParam) {
    const byInstance = surfaces.find((s) => s.instance_target_id === targetParam);
    if (byInstance) return byInstance.surface_id;

    const byPrimaryRoot = surfaces.find((s) =>
      s.read_roots.some((r) => !r.is_vendor_tier && r.target_id === targetParam)
    );
    if (byPrimaryRoot) return byPrimaryRoot.surface_id;

    const byAnyRoot = surfaces.find((s) =>
      s.read_roots.some((r) => r.target_id === targetParam)
    );
    if (byAnyRoot) return byAnyRoot.surface_id;
  }

  const agentParam = query.agent?.trim();
  if (agentParam) {
    const normalized = agentParam.toLowerCase();
    const primaryMatches = surfaces.filter(
      (s) => s.primary_agent_key.toLowerCase() === normalized
    );
    if (primaryMatches.length > 0) {
      const builtinNonInstance = primaryMatches.find(
        (s) => s.is_builtin && !s.instance_target_id
      );
      return (builtinNonInstance ?? primaryMatches[0]).surface_id;
    }

    const bySurfaceId = surfaces.find(
      (s) => s.surface_id.toLowerCase() === normalized
    );
    if (bySurfaceId) return bySurfaceId.surface_id;
  }

  return surfaces[0].surface_id;
}
