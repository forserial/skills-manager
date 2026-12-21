import { BACKUP_PUSH_FINISHED, publishBackupStatus } from "./backupStatusEvents";
import { invoke } from "@tauri-apps/api/core";
import type { PinState } from "./pinningApi";
import type { MergeReport } from "./mergeApi";

// ── Types ──

export type ToolCategory = "coding" | "lobster";

export interface ToolInfo {
  key: string;
  display_name: string;
  installed: boolean;
  skills_dir: string;
  enabled: boolean;
  is_custom: boolean;
  has_path_override: boolean;
  project_relative_skills_dir: string | null;
  has_project_path_override: boolean;
  category: ToolCategory;
  icon: string | null;
}

export interface ManagedSkill {
  id: string;
  name: string;
  description: string | null;
  source_type: string;
  source_ref: string | null;
  source_ref_resolved: string | null;
  source_subpath: string | null;
  source_branch: string | null;
  source_revision: string | null;
  remote_revision: string | null;
  update_status: string;
  last_checked_at: number | null;
  last_check_error: string | null;
  central_path: string;
  enabled: boolean;
  created_at: number;
  updated_at: number;
  status: string;
  targets: SkillTarget[];
  preset_ids: string[];
  tags: string[];
  /** Set while the skill is pinned (sm-69q.5). */
  pin?: PinState | null;
  /** Watched upstreams a skill whose source is gone could switch to
   *  (sm-2eo.4). Absent when there are none. */
  suggested_sources?: SourceSuggestion[];
  /** Canonical derived source-pack key (Stage 2 Track 4, B-9). */
  pack_key: string;
  /** Human-readable canonical source-pack label (Stage 2 Track 4, B-9). */
  pack_label: string;
  /** Canonical source-pack kind (`repo` | `site` | `local_import` | `local_folder` | `unknown`). */
  pack_kind: string;
  /** Portable skill curation note from `.skills-manager/fork-curation-note.<id>.json` (B-14). */
  curation_note: string | null;
  /** True when the skill belongs to at least one valid preset (directly or via `preset_includes`, F19). */
  in_any_preset: boolean;
}

/** Partial helper type for unit-test fixtures or fallback callers constructing synthetic skills. */
export type PartialManagedSkillFixture = Omit<
  ManagedSkill,
  "pack_key" | "pack_label" | "pack_kind" | "curation_note" | "in_any_preset"
> &
  Partial<
    Pick<
      ManagedSkill,
      "pack_key" | "pack_label" | "pack_kind" | "curation_note" | "in_any_preset"
    >
  >;

/** A location `skills set-source` accepts, from a watched upstream. */
export interface SourceSuggestion {
  git_url: string;
  subpath: string | null;
  branch: string | null;
}

export interface SkillTarget {
  id: string;
  skill_id: string;
  tool: string;
  target_path: string;
  mode: string;
  status: string;
  synced_at: number | null;
}

export interface SkillToolToggle {
  tool: string;
  display_name: string;
  installed: boolean;
  globally_enabled: boolean;
  enabled: boolean;
  deployed: boolean;
}

export interface SkillDocument {
  skill_id: string;
  filename: string;
  content: string;
  central_path: string;
}

export interface SourceSkillDocument {
  skill_id: string;
  filename: string;
  content: string;
  source_label: string;
  revision: string;
}

export type SkillSourceDiffStatus = "added" | "removed" | "modified";
export type SkillSourceDiffContentKind =
  | "text"
  | "binary"
  | "too_large"
  | "permission_only";

export interface SkillSourceDiffEntry {
  relative_path: string;
  status: SkillSourceDiffStatus;
  content_kind: SkillSourceDiffContentKind;
  original_text: string | null;
  updated_text: string | null;
  executable_before: boolean;
  executable_after: boolean;
}

export interface SkillSourceDiff {
  skill_id: string;
  source_label: string;
  revision: string;
  entries: SkillSourceDiffEntry[];
}

export interface Preset {
  id: string;
  name: string;
  description: string | null;
  icon: string | null;
  sort_order: number;
  /** Preserved for backwards compatibility (equals `direct_skill_count`). */
  skill_count: number;
  /** Always populated by Rust `PresetDto`; optional here for minimal test fixtures. */
  direct_skill_count?: number;
  /** Always populated by Rust `PresetDto`; optional here for minimal test fixtures. */
  effective_skill_count?: number;
  /** Always populated by Rust `PresetDto`; optional here for minimal test fixtures. */
  included_preset_ids?: string[];
  /** Always populated by Rust `PresetDto`; optional here for minimal test fixtures. */
  included_by_preset_ids?: string[];
  /** Always populated by Rust `PresetDto`; optional here for minimal test fixtures. */
  bound_target_count?: number;
  created_at: number;
  updated_at: number;
}

export interface DiscoveredGroup {
  name: string;
  fingerprint: string | null;
  locations: { id: string; tool: string; found_path: string }[];
  imported: boolean;
  found_at: number;
}

export interface ScanResult {
  tools_scanned: number;
  skills_found: number;
  groups: DiscoveredGroup[];
}

export interface SkillsShSkill {
  skills_sh_url: string;
  id: string;
  skill_id: string;
  name: string;
  source: string;
  installs: number;
}

export interface SyncHealth {
  in_sync: number;
  project_newer: number;
  center_newer: number;
  diverged: number;
  project_only: number;
}

export interface Project {
  id: string;
  name: string;
  path: string;
  workspace_type: "project" | "linked";
  linked_agent_name: string | null;
  linked_agent_key?: string | null;
  supports_skill_toggle: boolean;
  sort_order: number;
  skill_count: number;
  sync_health: SyncHealth;
  created_at: number;
  updated_at: number;
}

export interface CommittedProjectDeploymentDto {
  deployment_id: string;
  skill_id: string;
  agent_key: string;
  relative_path: string;
  target_path: string;
  mode: string;
}

export interface ProjectAgentTarget {
  key: string;
  display_name: string;
  enabled: boolean;
  installed: boolean;
  is_custom: boolean;
}

export interface ProjectSkill {
  name: string;
  dir_name: string;
  relative_path: string;
  description: string | null;
  path: string;
  files: string[];
  enabled: boolean;
  agent: string;
  agent_display_name: string;
  tags: string[];
  in_center: boolean;
  sync_status: "project_only" | "in_sync" | "project_newer" | "center_newer" | "diverged";
  center_skill_id: string | null;
}

export interface ProjectSkillDocument {
  skill_name: string;
  filename: string;
  content: string;
}

// ── Tools ──

export const getToolStatus = () => invoke<ToolInfo[]>("get_tool_status");

export const setToolEnabled = (key: string, enabled: boolean) =>
  invoke<void>("set_tool_enabled", { key, enabled });

export const setAllToolsEnabled = (enabled: boolean) =>
  invoke<void>("set_all_tools_enabled", { enabled });

export const getToolOrder = () => invoke<string[]>("get_tool_order_cmd");

export const setToolOrder = (order: string[]) =>
  invoke<void>("set_tool_order_cmd", { order });

export const setCustomToolPath = (key: string, path: string) =>
  invoke<void>("set_custom_tool_path", { key, path });

export const resetCustomToolPath = (key: string) =>
  invoke<void>("reset_custom_tool_path", { key });

export const setCustomToolProjectPath = (
  key: string,
  projectRelativeSkillsDir: string | null,
) =>
  invoke<void>("set_custom_tool_project_path", {
    key,
    projectRelativeSkillsDir,
  });

export const resetCustomToolProjectPath = (key: string) =>
  invoke<void>("reset_custom_tool_project_path", { key });

export const addCustomTool = (
  key: string,
  displayName: string,
  skillsDir: string,
  projectRelativeSkillsDir?: string,
  icon?: string | null,
) =>
  invoke<void>("add_custom_tool", {
    key,
    displayName,
    skillsDir,
    projectRelativeSkillsDir: projectRelativeSkillsDir ?? null,
    icon: icon ?? null,
  });

export const setCustomToolIcon = (key: string, icon: string | null) =>
  invoke<void>("set_custom_tool_icon", { key, icon });

export const removeCustomTool = (key: string) =>
  invoke<void>("remove_custom_tool", { key });

// ── Skills ──

export const getManagedSkills = () =>
  invoke<ManagedSkill[]>("get_managed_skills");

export const getSkillsForPreset = (presetId: string) =>
  invoke<ManagedSkill[]>("get_skills_for_preset", {
    presetId,
  });

export const getSkillDocument = (skillId: string) =>
  invoke<SkillDocument>("get_skill_document", { skillId });

export const getSourceSkillDocument = (skillId: string) =>
  invoke<SourceSkillDocument>("get_source_skill_document", { skillId });

export const getSkillSourceDiff = (skillId: string) =>
  invoke<SkillSourceDiff>("get_skill_source_diff", { skillId });

export const deleteManagedSkill = (skillId: string) =>
  invoke<void>("delete_managed_skill", { skillId });

export interface BatchDeleteSkillsResult {
  deleted: number;
  failed: string[];
  /** Why a skill was kept instead of deleted (sm-69q.21). */
  failure_reasons?: { skill_id: string; reason: string }[];
}

export interface InstallLocalResult {
  skill_id: string;
  name: string;
}

export const deleteManagedSkills = (skillIds: string[]) =>
  invoke<BatchDeleteSkillsResult>("delete_managed_skills", { skillIds });

export const installLocal = (sourcePath: string, name?: string) =>
  invoke<InstallLocalResult>("install_local", { sourcePath, name: name || null });

export const installGit = (repoUrl: string, name?: string) =>
  invoke<void>("install_git", { repoUrl, name: name || null });

export interface GitSkillPreview {
  /** Path relative to the resolved scan root, using `/` separators. Stable key. */
  rel_path: string;
  name: string;
  description: string | null;
}

export interface GitPreviewResult {
  temp_dir: string;
  skills: GitSkillPreview[];
}

export interface SkillInstallItem {
  rel_path: string;
  name: string;
}

export const previewGitInstall = (repoUrl: string) =>
  invoke<GitPreviewResult>("preview_git_install", { repoUrl });

export const confirmGitInstall = (repoUrl: string, tempDir: string, items: SkillInstallItem[]) =>
  invoke<void>("confirm_git_install", { repoUrl, tempDir, items });

export const cancelGitPreview = (tempDir: string) =>
  invoke<void>("cancel_git_preview", { tempDir });

export const installFromSkillssh = (source: string, skillId: string) =>
  invoke<void>("install_from_skillssh", { source, skillId });

export const cancelInstall = (key: string) =>
  invoke<boolean>("cancel_install", { key });

export const checkSkillUpdate = (skillId: string, force?: boolean) =>
  invoke<ManagedSkill>("check_skill_update", {
    skillId,
    force: force ?? false,
  });

export const checkAllSkillUpdates = (force?: boolean) =>
  invoke<void>("check_all_skill_updates", {
    force: force ?? false,
  });

export interface UpdateSkillResult {
  skill: ManagedSkill;
  /** False when a monorepo commit didn't touch this skill's subdirectory. */
  content_changed: boolean;
  /**
   * What the update would remove. Non-empty means **nothing was changed** —
   * show these and call again with `removal_approval` if the user accepts.
   */
  pending_removals: PendingRemoval[];
  /**
   * Identifies exactly what `pending_removals` describes. Passing it back
   * approves that list at that revision and nothing else.
   */
  removal_approval: string | null;
  /**
   * Library files the update would replace although they were changed
   * locally (sm-69q.4). Non-empty means nothing was changed, as for
   * `pending_removals`; the same `removal_approval` approves both.
   */
  pending_overwrites?: PendingOverwrite[];
  /** Why `pending_overwrites` holds; null when it is empty. */
  overwrite_reason?: OverwriteReason | null;
  /**
   * What merging local changes did (sm-69q.6), when it merged. Conflicts in
   * it mean nothing was changed: they wait for keep mine / take theirs, then
   * an update applies the merge. A token does not approve them.
   */
  merge?: MergeReport | null;
}

export interface PendingRemoval {
  /** `"library"`, or the agent key whose deployed copy holds it. */
  location: string;
  path: string;
}

/** Why an update holds files it would overwrite (sm-69q.4). */
export type OverwriteReason =
  | "local_changes"
  | "baseline_not_backfilled"
  | "baseline_unrecoverable"
  | "baseline_suspect";

export interface PendingOverwrite {
  /** Always `"library"`. */
  location: string;
  path: string;
  /** How the library copy differs from its baseline; null when unknown. */
  local: "modified" | "added" | "deleted" | null;
}

/** `approvedRemovals` carries back `removal_approval` from a declined call. */
export const updateSkill = (skillId: string, approvedRemovals?: string | null) =>
  invoke<UpdateSkillResult>("update_skill", {
    skillId,
    approvedRemovals: approvedRemovals ?? null,
  });

export interface BatchUpdateSkillsResult {
  refreshed: number;
  unchanged: number;
  /** Skills left alone because updating would have removed files or
   *  replaced local edits (sm-69q.4). */
  held_back: string[];
  failed: string[];
  /** Pinned skills, skipped without trying (sm-69q.5). */
  pinned?: string[];
  /** Skills whose copy is gone from their source repository; the local
   *  copies are kept (sm-2eo.4). */
  source_gone?: string[];
  /** Skills whose repository could not be contacted (sm-2eo.4). */
  source_unreachable?: string[];
}

export const batchUpdateSkills = (skillIds: string[]) =>
  invoke<BatchUpdateSkillsResult>("batch_update_skills", { skillIds });

export interface ReimportSkillResult {
  skill: ManagedSkill;
  /** Non-empty means nothing was changed — see UpdateSkillResult. */
  pending_removals: PendingRemoval[];
  /** Approves exactly `pending_removals` — see UpdateSkillResult. */
  removal_approval: string | null;
}

export const reimportLocalSkill = (skillId: string, approvedRemovals?: string | null) =>
  invoke<ReimportSkillResult>("reimport_local_skill", {
    skillId,
    approvedRemovals: approvedRemovals ?? null,
  });

export const relinkLocalSkillSource = (
  skillId: string,
  sourcePath: string,
  approvedRemovals?: string | null,
) =>
  invoke<ReimportSkillResult>("relink_local_skill_source", {
    skillId,
    sourcePath,
    approvedRemovals: approvedRemovals ?? null,
  });

export const detachLocalSkillSource = (skillId: string) =>
  invoke<ManagedSkill>("detach_local_skill_source", { skillId });

/** Keep a git skill's library copy as a local skill, in place (sm-2eo.4). */
export const keepSkillAsLocal = (skillId: string) =>
  invoke<ManagedSkill>("keep_skill_as_local", { skillId });

export interface BatchImportResult {
  imported: number;
  skipped: number;
  errors: string[];
}

export const batchImportFolder = (folderPath: string) =>
  invoke<BatchImportResult>("batch_import_folder", { folderPath });

export const getAllTags = () => invoke<string[]>("get_all_tags");

export const setSkillTags = (skillId: string, tags: string[]) =>
  invoke<void>("set_skill_tags", { skillId, tags });

export const renameTag = (oldName: string, newName: string) =>
  invoke<void>("rename_tag", { oldName, newName });

export const deleteTag = (name: string) =>
  invoke<void>("delete_tag", { name });

// ── Sync ──

export const syncSkillToTool = (skillId: string, tool: string) =>
  invoke<void>("sync_skill_to_tool", { skillId, tool });

export const unsyncSkillFromTool = (skillId: string, tool: string) =>
  invoke<void>("unsync_skill_from_tool", { skillId, tool });

export const getSkillToolToggles = (skillId: string, presetId: string) =>
  invoke<SkillToolToggle[]>("get_skill_tool_toggles", { skillId, presetId });

export const setSkillToolToggle = (
  skillId: string,
  presetId: string,
  tool: string,
  enabled: boolean
) =>
  invoke<void>("set_skill_tool_toggle", { skillId, presetId, tool, enabled });

/** Deployments the app converted to their sync mode as it started (#653, #654). */
export interface StartupSyncConversion {
  converted: number;
  agents: { agent: string; display_name: string; count: number }[];
}

/** This launch's conversion, once; null when nothing changed or it was already taken. */
export const takeStartupSyncConversion = () =>
  invoke<StartupSyncConversion | null>("take_startup_sync_conversion");

// ── Scan ──

export const scanLocalSkills = () => invoke<ScanResult>("scan_local_skills");

export const importExistingSkill = (sourcePath: string, name?: string) =>
  invoke<void>("import_existing_skill", { sourcePath, name: name || null });

export const importAllDiscovered = () =>
  invoke<void>("import_all_discovered");

// ── Browse ──

export const fetchLeaderboard = (board: string) =>
  invoke<SkillsShSkill[]>("fetch_leaderboard", { board });

export const searchSkillssh = (query: string, limit?: number) =>
  invoke<SkillsShSkill[]>("search_skillssh", {
    query,
    limit: limit ?? null,
  });

// ── Settings ──

export const getSettings = (key: string) =>
  invoke<string | null>("get_settings", { key });

export const setSettings = (key: string, value: string) =>
  invoke<void>("set_settings", { key, value });

export const getCentralRepoPath = () =>
  invoke<string>("get_central_repo_path");

export const getCentralRepoPathOverride = () =>
  invoke<string | null>("get_central_repo_path_override");

export const getCentralRepoPendingPath = () =>
  invoke<string | null>("get_central_repo_pending_path");

export const getCentralRepoWarnings = () =>
  invoke<string[]>("get_central_repo_warnings");

export const setCentralRepoPath = (path?: string | null) =>
  invoke<string>("set_central_repo_path", { path: path ?? null });

export const appExit = () => invoke<void>("app_exit");

export const hideToTray = () => invoke<void>("hide_to_tray");

export const openCentralRepoFolder = () =>
  invoke<void>("open_central_repo_folder");

export interface AppUpdateInfo {
  has_update: boolean;
  current_version: string;
  latest_version: string;
  release_url: string;
}

export const checkAppUpdate = () =>
  invoke<AppUpdateInfo>("check_app_update");

/** Non-null when the app runs from somewhere an in-app update cannot be applied. */
export const updateInstallBlocker = () =>
  invoke<string | null>("update_install_blocker");

export const restartApp = () => invoke<void>("restart_app");

export interface DiagnosticInfo {
  app_version: string;
  os: string;
  os_version: string;
  arch: string;
  central_repo_path: string;
  central_repo_path_overridden: boolean;
}

export const getDiagnosticInfo = () =>
  invoke<DiagnosticInfo>("get_diagnostic_info");

export interface LogExcerpt {
  log_path: string;
  excerpt: string;
  line_count: number;
  has_warnings: boolean;
}

export const getRecentLogExcerpt = () =>
  invoke<LogExcerpt>("get_recent_log_excerpt");

export interface LogExportResult {
  zip_path: string;
  file_count: number;
}

export const exportLogsZip = () =>
  invoke<LogExportResult>("export_logs_zip");

export interface PanicInfo {
  timestamp: string;
  message: string;
}

export const checkLastPanic = () =>
  invoke<PanicInfo | null>("check_last_panic");

export const clearLastPanic = () =>
  invoke<void>("clear_last_panic");

/**
 * Diagnostic-only: write a named startup event with elapsed ms (from
 * performance.timeOrigin) into the backend log file. Used to correlate
 * WebView2 boot and frontend boot timing with Rust-side startup logs
 * when debugging slow launches (see issue #153).
 */
export const logStartupEvent = (label: string, elapsedMs: number) =>
  invoke<void>("log_startup_event", { label, elapsedMs: Math.round(elapsedMs) });

// ── Git Backup ──

export type GitUpstreamHealth =
  | "healthy"
  | "push_failed"
  | "no_remote"
  | "no_upstream"
  | "unrelated_histories"
  | "detached";

export interface GitBackupStatus {
  is_repo: boolean;
  remote_url: string | null;
  branch: string | null;
  has_changes: boolean;
  changed_skill_count: number;
  ahead: number;
  behind: number;
  last_commit: string | null;
  last_commit_time: string | null;
  current_snapshot_tag: string | null;
  restored_from_tag: string | null;
  upstream_health: GitUpstreamHealth;
  commits_waiting: number | null;
  last_push_success_at: string | null;
  last_push_failure_at: string | null;
  consecutive_push_failures: number;
  last_push_error: string | null;
  last_auto_error: string | null;
  /** Which credential answered the last contact with the backup remote. */
  last_remote_contact: GitRemoteContact | null;
}

export type GitCredentialSource = "stored_token" | "credential_helper" | "ssh_agent" | "none";

export interface GitRemoteContact {
  /** The remote's URL without any user part. */
  remote: string;
  credential_source: GitCredentialSource;
  /** When the contact ended (RFC 3339). */
  at: string;
  succeeded: boolean;
}

export interface GitBackupVersion {
  tag: string;
  commit: string;
  message: string;
  committed_at: string;
  /** Device name of the machine that made this backup (empty for old commits). */
  author: string;
}

export interface GitBackupSizeReport {
  total_bytes: number;
  /** `excluded`: oversized and kept out of the backup (§3.6); false = already tracked, warning only. */
  oversized: { name: string; bytes: number; excluded: boolean }[];
  skill_limit_bytes: number;
  repo_warn_bytes: number;
}

let latestBackupRead = 0;
export async function gitBackupStatus() {
  const read = ++latestBackupRead;
  const status = await invoke<GitBackupStatus>("git_backup_status");
  if (read === latestBackupRead) {
    publishBackupStatus(status);
  }
  return status;
}

function notifyPushFinished() {
  window.dispatchEvent(new Event(BACKUP_PUSH_FINISHED));
}

export const gitBackupFetch = () => invoke<void>("git_backup_fetch");

export const gitBackupInit = () => invoke<void>("git_backup_init");

/** Returns the sanitized URL actually configured (credentials moved to the OS keychain). */
export const gitBackupSetRemote = (url: string) =>
  invoke<string>("git_backup_set_remote", { url });

/** Strip embedded credentials into the OS keychain; returns the URL safe to persist. */
export const gitBackupSanitizeRemoteUrl = (url: string) =>
  invoke<string>("git_backup_sanitize_remote_url", { url });

export interface GithubBackupConnectResult {
  url: string;
  login: string;
  repo_created: boolean;
  /** False when a pre-existing PUBLIC repository was connected. */
  repo_private: boolean;
  remote_has_content: boolean;
}

/** GitHub guided connect (PAT): validates the token, finds or creates the
 * private backup repo, stores the token in the OS keychain, saves the URL. */
export const githubBackupConnect = (token: string, repoName: string) =>
  invoke<GithubBackupConnectResult>("github_backup_connect", { token, repoName });

export interface GithubDeviceFlowStart {
  device_code: string;
  user_code: string;
  verification_uri: string;
  expires_in: number;
  interval: number;
}

export interface GithubDevicePollResult {
  status: "pending" | "slow_down" | "connected";
  result: GithubBackupConnectResult | null;
}

export const githubDeviceFlowStart = () =>
  invoke<GithubDeviceFlowStart>("github_device_flow_start");

/** One poll; on authorization the backend completes the whole connect and the
 * OAuth token never reaches the webview. */
export const githubDeviceFlowPoll = (deviceCode: string, repoName: string) =>
  invoke<GithubDevicePollResult>("github_device_flow_poll", { deviceCode, repoName });

/** Migrate token-in-URL remotes to the OS keychain. Returns the sanitized URL if migrated. */
export const gitBackupMigrateCredentials = () =>
  invoke<string | null>("git_backup_migrate_credentials");

export const gitBackupSizeReport = () =>
  invoke<GitBackupSizeReport>("git_backup_size_report");

/** This machine's device name (§4.3): saved setting or persisted hostname default. */
export const backupDeviceName = () => invoke<string>("backup_device_name");

/** Rename this device; only affects future backups. Returns the sanitized name. */
export const backupSetDeviceName = (name: string) =>
  invoke<string>("backup_set_device_name", { name });

export const gitBackupRemoveRemote = () =>
  invoke<void>("git_backup_remove_remote");

export const gitBackupCommit = (message: string) =>
  invoke<void>("git_backup_commit", { message });

export const gitBackupPush = () => invoke<void>("git_backup_push").finally(notifyPushFinished);

export interface MergeUpdatedSkill {
  skill_id: string;
  path: string;
  /** Device (commit author) that last touched this skill on the remote. */
  from_device: string;
}

/** Outcome of a sync merge (merge-engine design §8). With the default
 * system engine only `engine` is meaningful. */
export interface MergeSummary {
  engine: "object" | "system";
  up_to_date: boolean;
  fast_forward: boolean;
  updated: MergeUpdatedSkill[];
  kept_local: string[];
  new_conflicts: string[];
  pending_total: number;
  old_client_warning: string | null;
  legacy_fallback: boolean;
}

export const gitBackupPull = () => invoke<MergeSummary>("git_backup_pull");

/** Outcome of the one-transaction sync (commit → merge → snapshot → push,
 * with automatic retry when another device pushes concurrently). */
export interface SyncOutcome {
  committed: boolean;
  merge: MergeSummary | null;
  pushed: boolean;
  snapshot_tag: string | null;
}

export const gitBackupSync = (message: string) =>
  invoke<SyncOutcome>("git_backup_sync", { message }).finally(notifyPushFinished);

/** One "needs attention" sync conflict (merge-engine design §4). */
export interface PendingConflict {
  skill_id: string;
  theirs_commit: string;
  theirs_path: string | null;
  detected_at: number;
}

export const gitBackupPendingConflicts = () =>
  invoke<PendingConflict[]>("git_backup_pending_conflicts");

export type ResolveConflictAction = "keep_local" | "use_remote" | "keep_both";

/** Resolve a pending conflict; returns the safety snapshot tag. */
export const gitBackupResolveConflict = (
  skillId: string,
  action: ResolveConflictAction,
) => invoke<string>("git_backup_resolve_conflict", { skillId, action });

/** Local skills that differ from the remote's same-named copies stop the
 *  clone (`CLONE_LOCAL_DIFFERS`) unless `setAside` is exactly that list, as
 *  the user confirmed it: their local versions are then saved to a folder
 *  beside the library, which this resolves to (otherwise `null`). */
export const gitBackupClone = (url: string, setAside: string[] = []) =>
  invoke<string | null>("git_backup_clone", { url, setAside });

/** What a re-clone left beside the library: the previous `.git` when its
 *  history could not be proven to be on the remote, and the set-aside local
 *  versions (see `gitBackupClone`). */
export interface RecloneResult {
  kept_git: string | null;
  local_copies: string | null;
}

export const gitBackupReclone = (url: string, setAside: string[] = []) =>
  invoke<RecloneResult>("git_backup_reclone", { url, setAside });

export const gitBackupCreateSnapshot = () =>
  invoke<string>("git_backup_create_snapshot");

export const gitBackupListVersions = (limit?: number) =>
  invoke<GitBackupVersion[]>("git_backup_list_versions", {
    limit: typeof limit === "number" ? limit : null,
  });

/** Returns the safety-point tag that captured the pre-restore state. */
export const gitBackupRestoreVersion = (tag: string) =>
  invoke<string>("git_backup_restore_version", { tag });

// ── Presets ──

export const getPresets = () => invoke<Preset[]>("get_presets");

export const getActivePreset = () =>
  invoke<Preset | null>("get_active_preset");

export const createPreset = (name: string, description?: string, icon?: string) =>
  invoke<Preset>("create_preset", {
    name,
    description: description || null,
    icon: icon || null,
  });

export const updatePreset = (
  id: string,
  name: string,
  description?: string,
  icon?: string
) =>
  invoke<void>("update_preset", {
    id,
    name,
    description: description || null,
    icon: icon || null,
  });

export const deletePreset = (id: string) =>
  invoke<void>("delete_preset", { id });

/** @deprecated v1.16+: clicking a scene no longer applies. Use applyPresetToDefault. */
export const switchPreset = (id: string) =>
  invoke<void>("switch_preset", { id });

export const applyPresetToDefault = (id: string) =>
  invoke<void>("apply_preset_to_default", { id });

export const addSkillToPreset = (skillId: string, presetId: string) =>
  invoke<void>("add_skill_to_preset", { skillId, presetId });

export const removeSkillFromPreset = (skillId: string, presetId: string) =>
  invoke<void>("remove_skill_from_preset", { skillId, presetId });

export const reorderPresets = (ids: string[]) =>
  invoke<void>("reorder_presets", { ids });

export const reorderProjects = (ids: string[]) =>
  invoke<void>("reorder_projects", { ids });

export const getPresetSkillOrder = (presetId: string) =>
  invoke<string[]>("get_preset_skill_order", { presetId });

export const reorderPresetSkills = (presetId: string, skillIds: string[]) =>
  invoke<void>("reorder_preset_skills", { presetId, skillIds });

// ── Projects ──

export const getProjects = () => invoke<Project[]>("get_projects");

export const addProject = (path: string) =>
  invoke<Project>("add_project", { path });

export const addLinkedWorkspace = (name: string, path: string, disabledPath?: string) =>
  invoke<Project>("add_linked_workspace", {
    name,
    path,
    disabledPath: disabledPath ?? null,
  });

export const removeProject = (id: string) =>
  invoke<void>("remove_project", { id });

/** Shows a workspace's folder in the OS file manager, selecting the folder. */
export const revealProjectFolder = (projectId: string) =>
  invoke<void>("reveal_project_folder", { projectId });

export const scanProjects = (root: string) =>
  invoke<string[]>("scan_projects", { root });

export const getProjectAgentTargets = (projectId: string) =>
  invoke<ProjectAgentTarget[]>("get_project_agent_targets", { projectId });

export const getProjectSkills = (projectId: string) =>
  invoke<ProjectSkill[]>("get_project_skills", { projectId });

export const getProjectSkillDocument = (projectId: string, skillRelativePath: string, agent: string) =>
  invoke<ProjectSkillDocument>("get_project_skill_document", { projectId, skillRelativePath, agent });

export const importProjectSkillToCenter = (projectId: string, skillRelativePath: string, agent: string) =>
  invoke<void>("import_project_skill_to_center", { projectId, skillRelativePath, agent });

export const exportSkillToProject = (skillId: string, projectId: string, agents?: string[]) =>
  invoke<CommittedProjectDeploymentDto[]>("export_skill_to_project", {
    skillId,
    projectId,
    agents: agents ?? null,
  });

export const updateProjectSkillToCenter = (projectId: string, skillRelativePath: string, agent: string) =>
  invoke<void>("update_project_skill_to_center", { projectId, skillRelativePath, agent });

export const updateProjectSkillFromCenter = (projectId: string, skillRelativePath: string, agent: string) =>
  invoke<void>("update_project_skill_from_center", { projectId, skillRelativePath, agent });

export const toggleProjectSkill = (projectId: string, skillRelativePath: string, agent: string, enabled: boolean) =>
  invoke<void>("toggle_project_skill", { projectId, skillRelativePath, agent, enabled });

export const deleteProjectSkill = (projectId: string, skillRelativePath: string, agent: string) =>
  invoke<void>("delete_project_skill", { projectId, skillRelativePath, agent });

export const slugifySkillNames = (names: string[]) =>
  invoke<string[]>("slugify_skill_names", { names });

// ── Agent Local Workspace ──

export const getGlobalLocalSkills = (agent: string) =>
  invoke<ProjectSkill[]>("get_global_local_skills", { agent });

export const getGlobalLocalSkillDocument = (agent: string, skillRelativePath: string) =>
  invoke<ProjectSkillDocument>("get_global_local_skill_document", { agent, skillRelativePath });

export const importGlobalLocalSkillToCenter = (agent: string, skillRelativePath: string) =>
  invoke<void>("import_global_local_skill_to_center", { agent, skillRelativePath });

export const updateGlobalLocalSkillFromCenter = (agent: string, skillRelativePath: string) =>
  invoke<void>("update_global_local_skill_from_center", { agent, skillRelativePath });

export const deleteGlobalLocalSkill = (agent: string, skillRelativePath: string) =>
  invoke<void>("delete_global_local_skill", { agent, skillRelativePath });

// ── Evaluation ──

export * from "./evaluationApi";

// ── Local changes against the baseline (sm-69q.3) ──

export * from "./localChangesApi";

// ── Change notes and patch export (sm-69q.8) ──

export * from "./changeNotesApi";

// ── Merge on update (sm-69q.6) ──

export * from "./mergeApi";

// ── Skill files browser (upstream 4186e7f port, Stage 2 Track 4) ──

export {
  listSkillFiles,
  readSkillFile,
  revealSkillFolder,
  type SkillFileContentDto,
  type SkillFileContentKind,
  type SkillFileDto,
} from "./curationApi";
