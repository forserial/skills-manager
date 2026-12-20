import { invoke } from "@tauri-apps/api/core";
import { getErrorKind, getErrorMessage } from "./error";
import type { Project, ProjectAgentTarget, ProjectSkill } from "./tauri";

// ── Shared Target & Sync Enums ──

export const SHARED_USER_AGENTS_TARGET_ID = "shared:user_agents";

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

export type UserDisposition = "inbox" | "ignored" | "external_owned";

export type TargetSyncState =
  | "linked_in_sync"
  | "in_sync"
  | "target_edited"
  | "library_ahead"
  | "diverged"
  | "diverged_no_base"
  | "missing"
  | "foreign_replaced";

export type ConflictKind =
  | "text"
  | "binary"
  | "deleted_upstream"
  | "deleted_locally"
  | "added_both"
  | "base_gone"
  | "base_unavailable";

// ── Target Registry & Inbox DTOs ──

export interface DeploymentTargetRecord {
  id: string;
  kind: TargetKind;
  agent_key: string;
  instance_key: string | null;
  project_id: string | null;
  display_name: string;
  skills_dir: string;
  disabled_dir: string | null;
  recursive_scan: boolean;
  sync_mode_override: string | null;
  auto_link_identical: boolean;
  discovery_source: string;
  enabled: boolean;
  hidden: boolean;
  created_at: number;
  updated_at: number;
}

export interface TargetEntryRecord {
  id: string;
  target_id: string;
  relative_path: string;
  found_path: string;
  frontmatter_name: string | null;
  fingerprint: string | null;
  ownership_class: OwnershipClass;
  matched_skill_id: string | null;
  user_disposition: UserDisposition;
  owner_hint?: string | null;
  link_target?: string | null;
  first_seen_at: number;
  last_seen_at: number;
}

export interface ProvenanceHintDto {
  source: string;
  last_action: string;
  recorded_at?: string | null;
  absorbed_into?: string | null;
}

export interface TargetScanSummaryDto {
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

export interface InboxItemDto {
  id: string;
  target_id: string;
  target_kind: TargetKind;
  target_display_name: string;
  agent_key: string;
  instance_key: string | null;
  relative_path: string;
  found_path: string;
  frontmatter_name: string | null;
  fingerprint: string | null;
  ownership_class: OwnershipClass;
  matched_skill_id: string | null;
  matched_skill_name: string | null;
  user_disposition: UserDisposition;
  owner_hint?: string | null;
  link_target?: string | null;
  hindsight_diverged?: boolean;
  first_seen_at: number;
  last_seen_at: number;
  provenance?: ProvenanceHintDto | null;
  can_link?: boolean;
  cannot_link_reason?: string | null;
  default_binding_mode?: "copy" | "symlink" | (string & {});
  can_remove_broken_link?: boolean;
  broken_link_blocked_reason?: string | null;
}

export interface InboxTargetSummaryDto {
  target_id: string;
  display_name: string;
  kind: TargetKind;
  agent_key: string;
  instance_key: string | null;
  inbox_count: number;
  agent_authored_count: number;
  vendor_bundled_edited_count: number;
  library_diverged_count: number;
  library_match_count: number;
  vendor_bundled_count: number;
  third_party_count: number;
  broken_link_count?: number;
  ignored_count: number;
  external_owned_count: number;
}

export interface InboxListDto {
  items: InboxItemDto[];
  total_items: number;
  library_match_count: number;
  vendor_bundled_count: number;
  third_party_count: number;
  broken_link_count?: number;
  ignored_count: number;
  external_owned_count: number;
  targets: InboxTargetSummaryDto[];
}

export interface AdoptResultDto {
  skill_id: string | null;
  deployment_id?: string | null;
  skill_slug: string;
  skill_name: string;
  central_path: string;
  target_id: string;
  target_path: string;
  relative_path: string;
  binding_mode: string;
  ownership_class: OwnershipClass;
  dry_run: boolean;
}

// ── Two-Way Target Sync & 3-Way Merge DTOs ──

export interface DeploymentSyncStatus {
  deployment_id: string;
  skill_id: string;
  skill_name: string;
  target_id: string;
  target_display_name: string;
  relative_path: string;
  target_path: string;
  mode: string;
  state: TargetSyncState;
  has_base_tree: boolean;
  deployed_tree_oid: string | null;
  clean_auto_mergeable: boolean;
  differing_files: string[];
  library_changed_files: string[];
  target_changed_files: string[];
  conflicting_files: string[];
  can_convert_to_symlink?: boolean;
  cannot_convert_reason?: string | null;
}

export interface TargetSyncOutcome {
  ok: boolean;
  dry_run: boolean;
  action: string;
  deployment_id: string;
  skill_id: string;
  skill_name: string;
  target_id: string;
  target_display_name: string;
  state_before: TargetSyncState;
  state_after: TargetSyncState;
  changed: boolean;
  deployed_tree_oid: string | null;
  affected_files: string[];
  preserved_local_only?: string[];
  refreshed_siblings?: string[];
  skipped_siblings?: string[];
  checkpoint_updated: boolean;
}

export type TargetFileResolution =
  | { path: string; strategy: "keep_library" }
  | { path: string; strategy: "keep_target" }
  | { path: string; strategy: "custom_content"; content: string };

export interface TargetMergeConflictDto {
  path: string;
  kind: ConflictKind;
  description: string;
  base_content: string | null;
  library_content: string | null;
  target_content: string | null;
  base_present?: boolean;
  library_present?: boolean;
  target_present?: boolean;
  is_binary: boolean;
}

export type TargetMergeOutcome =
  | {
      status: "conflicts";
      deployment_id: string;
      skill_id: string;
      skill_name: string;
      target_id: string;
      dry_run: boolean;
      merge_witness?: string;
      witness_stale?: boolean;
      auto_merged_files: string[];
      conflicts: TargetMergeConflictDto[];
    }
  | {
      status: "merged";
      deployment_id: string;
      skill_id: string;
      skill_name: string;
      target_id: string;
      dry_run: boolean;
      merge_witness?: string;
      state_before: TargetSyncState;
      deployed_tree_oid: string | null;
      auto_merged_files: string[];
      resolved_files: string[];
      kept_library_files: string[];
      took_target_files: string[];
      preserved_library_local_only?: string[];
      preserved_target_local_only?: string[];
      refreshed_siblings?: string[];
      skipped_siblings?: string[];
      checkpoint_updated: boolean;
    };

export interface TargetSkillDiffFileDto {
  path: string;
  status: "added" | "removed" | "modified";
  content_kind: "text" | "binary" | "too_large" | "permission_only";
  library_present: boolean;
  target_present: boolean;
  library_text: string | null;
  target_text: string | null;
  unified_diff: string | null;
  executable_library: boolean;
  executable_target: boolean;
}

export interface TargetSkillDiffDto {
  target_id: string;
  target_display_name: string;
  skill_id: string;
  skill_name: string;
  relative_path: string;
  target_path: string;
  deployment_id?: string | null;
  inbox_entry_id?: string | null;
  state?: TargetSyncState | null;
  files: TargetSkillDiffFileDto[];
}

export interface ConvertToSymlinkResult {
  ok: boolean;
  dry_run: boolean;
  changed: boolean;
  deployment_id: string;
  skill_id: string;
  skill_name: string;
  target_id: string;
  relative_path: string;
  target_path: string;
  mode: string;
}

export interface LinkIdenticalItem {
  target_id: string;
  target_display_name: string;
  relative_path: string;
  target_path: string;
  skill_id?: string | null;
  skill_name?: string | null;
  deployment_id?: string | null;
  entry_id?: string | null;
  reason?: string | null;
}

export interface LinkIdenticalReport {
  ok: boolean;
  dry_run: boolean;
  linked: LinkIdenticalItem[];
  skipped_bundled_or_hub: LinkIdenticalItem[];
  skipped_diverged: LinkIdenticalItem[];
  skipped_unsupported_target: LinkIdenticalItem[];
  failed: LinkIdenticalItem[];
}

// ── Project Detail Diagnostics & Extended Project Skill DTOs ──

export interface DeploymentOverlapDto {
  agent_key: string;
  project_agent_group: string;
  project_relative_dir: string;
  project_relative_path: string;
  project_path: string;
  global_target_id: string;
  global_path: string;
  skill_id: string | null;
  frontmatter_name: string;
  match_reason: "same_skill" | "same_frontmatter_name" | string;
}

export interface NameCollisionEntryDto {
  agent_group: string;
  relative_dir: string;
  relative_path: string;
  path: string;
  skill_id: string | null;
}

export interface NameCollisionDto {
  frontmatter_name: string;
  scope: "within_target" | "across_agent_dirs" | string;
  affected_agents: string[];
  entries: NameCollisionEntryDto[];
}

export interface ProjectSkillWithSync extends ProjectSkill {
  deployment_id?: string | null;
  exact_sync_state?: TargetSyncState | null;
  can_convert_to_symlink?: boolean;
  cannot_convert_reason?: string | null;
}

export interface ProjectWithDiagnostics extends Project {
  overlaps?: DeploymentOverlapDto[];
  name_collisions?: NameCollisionDto[];
}

export interface ProjectDetailDto {
  project: ProjectWithDiagnostics;
  linked_agent_key?: string | null;
  agents: ProjectAgentTarget[];
  skills: ProjectSkillWithSync[];
  overlaps: DeploymentOverlapDto[];
  name_collisions: NameCollisionDto[];
}

// ── Multi-Instance Target Deploy, WSL Discovery, Identity & Reconciliation DTOs ──

export interface TargetDeployOptions {
  category_rel_dir?: string | null;
  mode_override?: string | null;
  dry_run?: boolean;
  force_overwrite_diverged?: boolean;
}

export interface IdentityCollisionWarningDto {
  frontmatter_name: string;
  normalized_key: string;
  target_id: string;
  candidate_skill_id: string;
  candidate_relative_path: string;
  colliding_relative_path: string;
  colliding_path: string;
  colliding_skill_id?: string | null;
  colliding_source: "tracked_deployment" | "unmanaged_live_entry" | (string & {});
  message: string;
}

export interface FrontmatterCollisionMemberDto {
  skill_id: string;
  name: string;
  folder_slug: string;
  frontmatter_name: string;
  central_path: string;
  active_deployment_count: number;
}

export interface FrontmatterCollisionGroupDto {
  frontmatter_name: string;
  normalized_key: string;
  members: FrontmatterCollisionMemberDto[];
}

export interface SlugNameMismatchDto {
  skill_id: string;
  name: string;
  folder_slug: string;
  frontmatter_name: string;
  central_path: string;
  collides_with_skill_ids: string[];
}

export interface LibraryIdentityReportDto {
  total_skills_scanned: number;
  duplicate_frontmatter_groups: FrontmatterCollisionGroupDto[];
  slug_name_mismatches: SlugNameMismatchDto[];
}

export interface TargetDeployOutcome {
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

export interface TargetUndeployOutcome {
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

export interface BatchTargetDeployFailure {
  skill_id: string;
  error_kind: string;
  message: string;
}

export interface BatchTargetDeployOutcome {
  ok: boolean;
  dry_run: boolean;
  target_id: string;
  deployed: TargetDeployOutcome[];
  failed: BatchTargetDeployFailure[];
}

export interface BatchTargetUndeploySkipped {
  skill_id: string;
  status: "not_deployed";
  message: string;
}

export interface BatchTargetUndeployFailure {
  skill_id: string;
  error_kind: string;
  message: string;
}

export interface BatchTargetUndeployOutcome {
  ok: boolean;
  dry_run: boolean;
  target_id: string;
  undeployed: TargetUndeployOutcome[];
  skipped: BatchTargetUndeploySkipped[];
  failed: BatchTargetUndeployFailure[];
}

export interface TargetDeployDescriptorDto {
  target_id: string;
  effective_sync_mode: "symlink" | "copy";
  mode_source: "override" | "wsl_copy_only" | "hermes_default_copy" | "global_setting";
  is_wsl: boolean;
  reachability: "online" | "offline" | "unknown";
  reachability_reason?: string | null;
}

export interface WslDiscoveredTargetDto {
  target: DeploymentTargetRecord;
  distro: string;
  linux_user: string;
  profile_name?: string | null;
  status: "created" | "updated" | "would_create" | "would_update" | (string & {});
}

export interface WslSkippedTargetDto {
  distro: string;
  linux_user: string;
  agent_key: string;
  skills_dir: string;
  reason: string;
  existing_target_id?: string | null;
}

export interface WslDiscoveryReportDto {
  dry_run: boolean;
  running_distros: string[];
  skipped_infra_distros: string[];
  discovered: WslDiscoveredTargetDto[];
  skipped_existing: WslSkippedTargetDto[];
}

export interface PointerReconcileItemDto {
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

export interface SkippedReconcileTargetDto {
  target_id: string;
  display_name: string;
  reason: string;
}

export interface PointerReconcileReportDto {
  dry_run: boolean;
  targets_checked: number;
  deployments_checked: number;
  updated_count: number;
  ok_count: number;
  foreign_replaced_count: number;
  missing_count: number;
  broken_link_count: number;
  skipped_targets: SkippedReconcileTargetDto[];
  unverified_warnings?: string[];
  items: PointerReconcileItemDto[];
}

export interface RemoveBrokenLinkOutcomeDto {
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

// ── Path & Policy Helpers ──

export function isWslUncPath(pathValue: string | null | undefined): boolean {
  if (!pathValue) return false;
  const trimmed = pathValue.trim();
  return /^(?:(?:\\\\|\/\/)(?:\?[\\/]UNC[\\/])?)wsl(?:\.localhost|\$)(?:[\\/]|$)/i.test(
    trimmed
  );
}

/** True when an inbox entry can safely be adopted in symlink mode.
 *  Prefers the backend's authoritative `can_link` decision (which checks live
 *  `.bundled_manifest`, `.hub/lock.json`, WSL UNC paths, and shared Antigravity
 *  directories) and falls back to client-side heuristics for legacy fixtures. */
export function canLinkInboxEntry(
  item: InboxItemDto,
  target?: DeploymentTargetRecord | null
): boolean {
  if (typeof item.can_link === "boolean") {
    return item.can_link;
  }
  if (
    item.ownership_class === "vendor_bundled" ||
    item.ownership_class === "vendor_bundled_edited" ||
    item.ownership_class === "third_party" ||
    item.ownership_class === "broken_link"
  ) {
    return false;
  }
  if (isWslUncPath(item.found_path) || isWslUncPath(target?.skills_dir)) {
    return false;
  }
  if (
    item.target_kind === "project_dir" &&
    (item.agent_key === "antigravity" || item.instance_key === ".agents/skills")
  ) {
    return false;
  }
  return true;
}

export interface ScanBatchBreakdown {
  completed: number;
  incomplete: number;
  offline: number;
}

export interface IncompleteScanTargetDetail {
  targetId: string;
  displayName: string;
  reason: string | null;
}

export interface IncompleteScanBreakdown {
  staleCount: number;
  partialCount: number;
  otherCount: number;
  targets: IncompleteScanTargetDetail[];
}

/** Partition scan summaries truthfully so partial or superseded (`stale_scan_epoch`)
 *  runs are never counted as complete scans. */
export function summarizeScanBatch(
  summaries: readonly TargetScanSummaryDto[]
): ScanBatchBreakdown {
  let completed = 0;
  let incomplete = 0;
  let offline = 0;

  for (const summary of summaries) {
    if (summary.skipped_offline) {
      offline += 1;
    } else if (summary.complete) {
      completed += 1;
    } else {
      incomplete += 1;
    }
  }

  return { completed, incomplete, offline };
}

/** Break down incomplete scan summaries by cause (`stale_scan_epoch` vs partial
 *  walk vs other) and affected target names for actionable toast/banner details (`sm-3lz`). */
export function describeIncompleteScans(
  summaries: readonly TargetScanSummaryDto[]
): IncompleteScanBreakdown {
  let staleCount = 0;
  let partialCount = 0;
  let otherCount = 0;
  const targets: IncompleteScanTargetDetail[] = [];

  for (const summary of summaries) {
    if (summary.skipped_offline || summary.complete) continue;
    const reason = summary.skip_reason ?? null;
    if (reason === "stale_scan_epoch") {
      staleCount += 1;
    } else if (!reason || reason === "partial_walk") {
      partialCount += 1;
    } else {
      otherCount += 1;
    }
    targets.push({
      targetId: summary.target_id,
      displayName: summary.display_name,
      reason,
    });
  }

  return { staleCount, partialCount, otherCount, targets };
}

export const OWNER_HINT_METADATA: Record<
  string,
  { i18nKey: string; defaultLabel: string }
> = {
  orca: { i18nKey: "syncInbox.ownerHint.orca", defaultLabel: "Orca" },
  hindsight: { i18nKey: "syncInbox.ownerHint.hindsight", defaultLabel: "Hindsight" },
  "cua-driver": { i18nKey: "syncInbox.ownerHint.cuaDriver", defaultLabel: "CUA Driver" },
  hermes_hub: { i18nKey: "syncInbox.ownerHint.hermesHub", defaultLabel: "Hermes Hub" },
  codex_system: { i18nKey: "syncInbox.ownerHint.codexSystem", defaultLabel: "Codex System" },
  claude_synced: { i18nKey: "syncInbox.ownerHint.claudeSynced", defaultLabel: "Claude Synced" },
  dev_override: { i18nKey: "syncInbox.ownerHint.devOverride", defaultLabel: "Dev Override" },
  hermes_bundled: {
    i18nKey: "syncInbox.ownerHint.hermesBundled",
    defaultLabel: "Hermes Bundled",
  },
  broken_link: { i18nKey: "syncInbox.ownerHint.brokenLink", defaultLabel: "Broken Link" },
};

export function formatOwnerHintLabel(
  ownerHint: string | null | undefined,
  t: (key: string, opts?: Record<string, unknown>) => string
): string | null {
  if (!ownerHint) return null;
  const normalized = ownerHint.trim();
  if (!normalized) return null;
  const known = OWNER_HINT_METADATA[normalized];
  if (known) {
    return t(known.i18nKey, { defaultValue: known.defaultLabel });
  }
  return normalized;
}

// ── 7 Two-Way Target Sync Commands ──

export const classifyDeploymentSync = (deploymentId: string) =>
  invoke<DeploymentSyncStatus>("classify_deployment_sync", { deploymentId });

export const classifyTargetDeployments = (targetId: string) =>
  invoke<DeploymentSyncStatus[]>("classify_target_deployments", { targetId });

export const pullFromTarget = (
  deploymentId: string,
  options?: { force?: boolean; dryRun?: boolean }
) =>
  invoke<TargetSyncOutcome>("pull_from_target", {
    deploymentId,
    force: options?.force ?? false,
    dryRun: options?.dryRun ?? false,
  });

export const pushToTarget = (
  deploymentId: string,
  options?: { force?: boolean; dryRun?: boolean }
) =>
  invoke<TargetSyncOutcome>("push_to_target", {
    deploymentId,
    force: options?.force ?? false,
    dryRun: options?.dryRun ?? false,
  });

export const mergeWithTarget = (
  deploymentId: string,
  options?: {
    resolutions?: TargetFileResolution[] | null;
    expectedWitness?: string | null;
    dryRun?: boolean;
  }
) =>
  invoke<TargetMergeOutcome>("merge_with_target", {
    deploymentId,
    resolutions: options?.resolutions ?? null,
    expectedWitness: options?.expectedWitness ?? null,
    dryRun: options?.dryRun ?? false,
  });

export const getTargetEntryOrDeploymentDiff = (options: {
  deploymentId?: string | null;
  inboxEntryId?: string | null;
}) =>
  invoke<TargetSkillDiffDto>("get_target_entry_or_deployment_diff", {
    deploymentId: options.deploymentId ?? null,
    inboxEntryId: options.inboxEntryId ?? null,
  });

export const bindDivergedInboxEntryAsCopy = (entryId: string) =>
  invoke<DeploymentSyncStatus>("bind_diverged_inbox_entry_as_copy", {
    entryId,
  });

export const convertCopyToSymlink = (
  deploymentId: string,
  options?: { dryRun?: boolean }
) =>
  invoke<ConvertToSymlinkResult>("convert_copy_to_symlink", {
    deploymentId,
    dryRun: options?.dryRun ?? false,
  });

export const linkIdenticalForTarget = (
  targetId?: string | null,
  options?: { dryRun?: boolean }
) =>
  invoke<LinkIdenticalReport>("link_identical_for_target", {
    targetId: targetId ?? null,
    dryRun: options?.dryRun ?? false,
  });

// ── 10 Target Discovery, Scan & Inbox Commands ──

export const discoverHermesProfiles = () =>
  invoke<DeploymentTargetRecord[]>("discover_hermes_profiles");

export interface RegisterAgentInstanceParams {
  agentKey: string;
  instanceKey: string;
  displayName: string;
  skillsDir: string;
  recursiveScan?: boolean | null;
  syncModeOverride?: "copy" | "symlink" | null;
}

export const registerAgentInstanceTarget = (params: RegisterAgentInstanceParams) =>
  invoke<DeploymentTargetRecord>("register_agent_instance_target", {
    agentKey: params.agentKey,
    instanceKey: params.instanceKey,
    displayName: params.displayName,
    skillsDir: params.skillsDir,
    recursiveScan: params.recursiveScan ?? null,
    syncModeOverride: params.syncModeOverride ?? null,
  });

export const listDeploymentTargets = (options?: {
  kind?: TargetKind | null;
  includeHidden?: boolean;
}) =>
  invoke<DeploymentTargetRecord[]>("list_deployment_targets", {
    kind: options?.kind ?? null,
    includeHidden: options?.includeHidden ?? false,
  });

export const scanDeploymentTarget = (targetId: string) =>
  invoke<TargetScanSummaryDto>("scan_deployment_target", { targetId });

export const scanAllDeploymentTargets = (options?: { includeHidden?: boolean }) =>
  invoke<TargetScanSummaryDto[]>("scan_all_deployment_targets", {
    includeHidden: options?.includeHidden ?? false,
  });

export const listInboxItems = (options?: {
  targetId?: string | null;
  includeBundled?: boolean;
  includeIgnored?: boolean;
}) =>
  invoke<InboxListDto>("list_inbox_items", {
    targetId: options?.targetId ?? null,
    includeBundled: options?.includeBundled ?? false,
    includeIgnored: options?.includeIgnored ?? false,
  });

export const setInboxEntryDisposition = (
  entryId: string,
  disposition: UserDisposition
) =>
  invoke<TargetEntryRecord>("set_inbox_entry_disposition", {
    entryId,
    disposition,
  });

export const adoptTargetEntry = (
  entryId: string,
  options?: {
    nameOverride?: string | null;
    preferLink?: boolean | null;
    dryRun?: boolean;
  }
) =>
  invoke<AdoptResultDto>("adopt_target_entry", {
    entryId,
    nameOverride: options?.nameOverride ?? null,
    preferLink: options?.preferLink ?? null,
    dryRun: options?.dryRun ?? false,
  });

export const setTargetAutoLinkIdentical = (targetId: string, enabled: boolean) =>
  invoke<DeploymentTargetRecord>("set_target_auto_link_identical", {
    targetId,
    enabled,
  });

export const setDeploymentTargetEnabled = (targetId: string, enabled: boolean) =>
  invoke<DeploymentTargetRecord>("set_deployment_target_enabled", {
    targetId,
    enabled,
  });

// ── Project Detail With Diagnostics ──

export const getProjectDetail = (projectId: string) =>
  invoke<ProjectDetailDto>("get_project_detail", { projectId });

export const removeRedundantProjectSkill = (
  projectId: string,
  skillRelativePath: string,
  agent: string,
  allowDiscardEdits = false
) =>
  invoke<void>("remove_redundant_project_skill", {
    projectId,
    skillRelativePath,
    agent,
    allowDiscardEdits,
  });

// ── Multi-Instance Target Deploy, Shared Dir, WSL Discovery, Identity & Integrity Commands ──

export const deploySkillToTarget = (
  skillId: string,
  targetId: string,
  options?: {
    modeOverride?: string | null;
    categoryRelDir?: string | null;
    forceOverwriteDiverged?: boolean;
    dryRun?: boolean;
  }
) =>
  invoke<TargetDeployOutcome>("deploy_skill_to_target", {
    skillId,
    targetId,
    modeOverride: options?.modeOverride ?? null,
    categoryRelDir: options?.categoryRelDir ?? null,
    forceOverwriteDiverged: options?.forceOverwriteDiverged ?? false,
    dryRun: options?.dryRun ?? false,
  });

export const undeploySkillFromTarget = (
  skillId: string,
  targetId: string,
  options?: {
    discardUnpushedCopyEdits?: boolean;
    dryRun?: boolean;
  }
) =>
  invoke<TargetUndeployOutcome>("undeploy_skill_from_target", {
    skillId,
    targetId,
    discardUnpushedCopyEdits: options?.discardUnpushedCopyEdits ?? false,
    dryRun: options?.dryRun ?? false,
  });

export const batchDeployToTarget = (
  skillIds: string[],
  targetId: string,
  opts?: TargetDeployOptions | null
) =>
  invoke<BatchTargetDeployOutcome>("batch_deploy_to_target", {
    skillIds,
    targetId,
    opts: opts ?? null,
  });

/** Undeploy multiple selected skills from a single Shared or Agent Instance target,
 *  preserving copy-edit and foreign-replaced `NoClobber` protections per skill. */
export async function batchUndeployFromTarget(
  skillIds: string[],
  targetId: string,
  options?: {
    discardUnpushedCopyEdits?: boolean;
    dryRun?: boolean;
    /** When provided, skills outside this set are skipped as `not_deployed`
     *  without issuing redundant undeploy IPCs. */
    deployedSkillIds?: ReadonlySet<string> | null;
  }
): Promise<BatchTargetUndeployOutcome> {
  const dryRun = options?.dryRun ?? false;
  const discardUnpushedCopyEdits = options?.discardUnpushedCopyEdits ?? false;
  const deployedSkillIds = options?.deployedSkillIds ?? null;

  const undeployed: TargetUndeployOutcome[] = [];
  const skipped: BatchTargetUndeploySkipped[] = [];
  const failed: BatchTargetUndeployFailure[] = [];

  for (const skillId of skillIds) {
    if (deployedSkillIds && !deployedSkillIds.has(skillId)) {
      skipped.push({
        skill_id: skillId,
        status: "not_deployed",
        message: "Not deployed to this target",
      });
      continue;
    }

    try {
      const outcome = await undeploySkillFromTarget(skillId, targetId, {
        discardUnpushedCopyEdits,
        dryRun,
      });
      if (!outcome.changed && !outcome.removed_from_disk && !outcome.removed_db_record) {
        skipped.push({
          skill_id: skillId,
          status: "not_deployed",
          message: "Not deployed to this target",
        });
      } else {
        undeployed.push(outcome);
      }
    } catch (error) {
      failed.push({
        skill_id: skillId,
        error_kind: getErrorKind(error) ?? "undeploy_failed",
        message: getErrorMessage(error, "Failed to undeploy skill from target"),
      });
    }
  }

  return {
    ok: failed.length === 0,
    dry_run: dryRun,
    target_id: targetId,
    undeployed,
    skipped,
    failed,
  };
}

export async function listTargetDeployDescriptors(): Promise<TargetDeployDescriptorDto[]> {
  return invoke<TargetDeployDescriptorDto[]>("list_target_deploy_descriptors");
}

export async function relinkTrackedDeployment(params: {
  deploymentId: string;
  expectedLinkTarget?: string | null;
  expectBrokenLink?: boolean;
}): Promise<TargetDeployOutcome> {
  return invoke<TargetDeployOutcome>("relink_tracked_deployment", {
    deploymentId: params.deploymentId,
    expectedLinkTarget: params.expectedLinkTarget ?? null,
    expectBrokenLink: params.expectBrokenLink ?? null,
  });
}

export const ensureSharedUserAgentsTarget = () =>
  invoke<DeploymentTargetRecord>("ensure_shared_user_agents_target");

export const discoverWslTargets = (options?: { dryRun?: boolean }) =>
  invoke<WslDiscoveryReportDto>("discover_wsl_targets", {
    dryRun: options?.dryRun ?? false,
  });

export const reconcileGlobalDeploymentPointers = (options?: {
  targetId?: string | null;
  dryRun?: boolean;
}) =>
  invoke<PointerReconcileReportDto>("reconcile_global_deployment_pointers", {
    targetId: options?.targetId ?? null,
    dryRun: options?.dryRun ?? false,
  });

export const removeBrokenLinkEntry = (
  entryId: string,
  options?: { dryRun?: boolean }
) =>
  invoke<RemoveBrokenLinkOutcomeDto>("remove_broken_link_entry", {
    entryId,
    dryRun: options?.dryRun ?? false,
  });

/** Remove a stale/foreign-replaced or verified-missing deployment record from
 *  SQLite without touching disk. Contract aligned across Lane 3A and Lane 3B. */
export async function forgetDeploymentDbOnly(
  deploymentId: string,
  markExternalOwned = true,
  options?: { requireMissingOnDisk?: boolean }
): Promise<void> {
  await invoke("forget_deployment_db_only", {
    deploymentId,
    markExternalOwned,
    requireMissingOnDisk: options?.requireMissingOnDisk ?? false,
  });
}

export const auditLibrarySkillIdentity = () =>
  invoke<LibraryIdentityReportDto>("audit_library_skill_identity");

export const checkTargetDeployIdentity = (
  skillId: string,
  targetId: string,
  destRelPath?: string | null
) =>
  invoke<IdentityCollisionWarningDto[]>("check_target_deploy_identity", {
    skillId,
    targetId,
    destRelPath: destRelPath ?? null,
  });
