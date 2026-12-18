import { invoke } from "@tauri-apps/api/core";
import type { Project, ProjectAgentTarget, ProjectSkill } from "./tauri";

// ── Shared Target & Sync Enums ──

export type TargetKind =
  | "global_agent"
  | "agent_instance"
  | "project_dir"
  | "linked_workspace";

export type OwnershipClass =
  | "agent_authored"
  | "vendor_bundled"
  | "vendor_bundled_edited"
  | "third_party"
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
  first_seen_at: number;
  last_seen_at: number;
  provenance?: ProvenanceHintDto | null;
  can_link?: boolean;
  cannot_link_reason?: string | null;
  default_binding_mode?: "copy" | "symlink" | (string & {});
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
  ignored_count: number;
  external_owned_count: number;
}

export interface InboxListDto {
  items: InboxItemDto[];
  total_items: number;
  library_match_count: number;
  vendor_bundled_count: number;
  third_party_count: number;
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
  agents: ProjectAgentTarget[];
  skills: ProjectSkillWithSync[];
  overlaps: DeploymentOverlapDto[];
  name_collisions: NameCollisionDto[];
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
    item.ownership_class === "third_party"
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
