import { invoke } from "@tauri-apps/api/core";
import type { GitCredentialSource } from "./tauri";
import type { LibraryIdentityReportDto } from "./targetSyncApi";
import type { PresetCompositionDiagnostic, PresetReachability, TargetKind } from "./presetBindingsApi";

export type { PresetCompositionDiagnostic };

// Mirrors src-tauri/src/core/health_report.rs (sm-2eo.7): the report the
// Health page and `skills-manager-cli health` both render. Field names are
// snake_case, as serde writes them; `Option` fields are `| null`. Times are
// RFC 3339. Addresses come without credentials, queries or fragments.

/** One state per skill. The states that need the owner carry the names of
 *  the update outcome that leaves a skill in them. */
export type SkillState =
  | "up_to_date"
  | "update_available"
  | "unknown"
  | "skipped"
  | "pinned"
  | "held_removals"
  | "held_overwrites"
  | "held_merge_conflict"
  | "held_back"
  | "source_gone"
  | "source_unreachable"
  | "failed";

export type OwnerAction = "retry" | "point_at_another_source" | "keep_local" | "pin" | "open_backup";

/** A watched upstream a skill could switch to. Choose it by `watch_id`: the
 *  address kept with the watch may carry what `git_url` leaves out. */
export interface SuggestedSource {
  watch_id: string;
  git_url: string;
  subpath: string | null;
  branch: string | null;
  /** An older version kept more with the folder or branch than is shown:
   *  the owner confirms them before the skill is pointed at the watch. */
  location_unverified: boolean;
  /** Which of the two: each needs confirming unless the owner replaces it. */
  subpath_unverified: boolean;
  branch_unverified: boolean;
}

export interface HoldDetail {
  /** An automatic round decided it, and skips the skill until its remote moves. */
  automatic: boolean;
  remote_revision: string | null;
  held_at: string | null;
}

export interface OwnerSkill {
  id: string;
  name: string;
  source_type: string;
  hold: HoldDetail | null;
  /** Watched upstreams a skill whose source is gone could switch to. */
  suggested_sources?: SuggestedSource[];
}

/** Skills from one repository (or local skills) that need the owner for one
 *  cause and, for failures, one error, stated once. */
export interface OwnerGroup {
  id: string;
  cause: SkillState;
  /** Null for skills that are not installed from a Git repository. */
  repository: { key: string; url: string } | null;
  error: string | null;
  /** When the hold began. Null for failures, which have no start on record. */
  since: string | null;
  /** When a skill of the group was last checked. */
  last_checked_at: string | null;
  /** While automatic reads leave the repository alone: until when. */
  next_retry_at: string | null;
  actions: OwnerAction[];
  skills: OwnerSkill[];
}

export interface PinnedSkill {
  id: string;
  name: string;
  source_state: SkillState;
  suggested_sources?: SuggestedSource[];
}

/** A check that ran but whose outcome could not be saved: the record still
 *  says what an older check found. */
export interface UnrecordedCheck {
  id: string;
  name: string;
  error: string;
}

export interface UpdatesHealth {
  total: number;
  needs_owner: number;
  counts: Record<SkillState, number>;
  groups: OwnerGroup[];
  pinned_in_source_state: PinnedSkill[];
  unrecorded_checks: UnrecordedCheck[];
}

export interface BackupHealth {
  configured: boolean;
  /** A configured backup whose last push failed, that has nowhere to push
   *  to, whose status cannot be read, or that a check could not fetch. */
  needs_owner: boolean;
  status: string;
  remote_url: string | null;
  branch: string | null;
  last_successful_push: string | null;
  last_failed_push: string | null;
  consecutive_push_failures: number;
  /** Null when unknown. */
  commits_waiting: number | null;
  last_error: string | null;
  credential_source: GitCredentialSource | null;
  last_contact_at: string | null;
  last_contact_succeeded: boolean | null;
  /** Pushes offer the stored token first, then the credential helpers. */
  prefer_stored_token: boolean;
  /** Why the check could not fetch from the backup remote. */
  fetch_error: string | null;
  actions: OwnerAction[];
}

export interface RemoteHealth {
  scope: "backup" | "source";
  /** Origin with a push address of its own is two rows. */
  role: "fetch" | "push" | "fetch_and_push";
  key: string;
  url: string;
  /** 0 for the backup remote. */
  skill_count: number;
  last_successful_contact: string | null;
  credential_source: GitCredentialSource | null;
  consecutive_failures: number;
  last_failure_at: string | null;
  retry_after: string | null;
}

export interface RoundCounts {
  checked: number;
  available: number;
  updated: number;
  unchanged: number;
  held_back: number;
  pinned: number;
  skipped_held: number;
  skipped_backoff: number;
  probed: number;
  source_gone: number;
  source_unreachable: number;
  failed: number;
}

export interface AutomaticRounds {
  enabled: boolean;
  interval_secs: number | null;
  applies_updates: boolean;
  last_run_at: string | null;
  last_round: { finished_at: string; counts: RoundCounts } | null;
  next_due_at: string | null;
  repositories_backing_off: number;
}

/** The old `~/.agent-skills` library is still being taken in: some of it is
 *  still there, or what names it is still to be rewritten. Until it is all
 *  in, the startup reindex is not run. */
export interface LegacyAdoptionHealth {
  legacy_root: string;
  /** The skills whose folder is still in it, by name. */
  skills_left: string[];
}

/** One skill appearing in `LocalEditsHealthSummary` (sm-w5y.2). */
export interface LocalEditHealthItem {
  id: string;
  name: string;
  source_type: string;
  changed_file_count: number;
  unannotated_file_count: number;
  changed_files: string[];
  baseline_revision?: string | null;
  checkpoint_note?: string | null;
}

/** Non-alarming review summary of uncheckpointed local edits, unannotated git
 *  edits, and pending Sync Inbox entries (sm-w5y.2). Informational only. */
export interface LocalEditsHealthSummary {
  uncheckpointed_local_skills: LocalEditHealthItem[];
  unannotated_git_skills: LocalEditHealthItem[];
  unseeded_local_count: number;
  inbox_pending_count: number;
}

/** One global/shared deployment whose live pointer status is `foreign_replaced`
 *  or `missing` during read-only inspection (`F5` / `A-5`). */
export interface DeploymentIntegrityItem {
  deployment_id: string;
  skill_id: string;
  skill_name: string;
  target_id: string;
  target_label: string;
  target_path: string;
  actual_link_target?: string | null;
  owner_hint?: string | null;
  can_relink?: boolean;
  relink_blocked_reason?: string | null;
}

/** One dangling symlink/junction on a reachable target root (`A-6`). */
export interface BrokenLinkIntegrityItem {
  entry_id?: string | null;
  deployment_id?: string | null;
  skill_id?: string | null;
  skill_name?: string | null;
  source_kind: "tracked_deployment" | "unmanaged_entry" | (string & {});
  target_id: string;
  target_label: string;
  relative_path: string;
  path: string;
  link_target?: string | null;
  can_remove?: boolean;
  can_relink?: boolean;
  blocked_reason?: string | null;
}

/** Strictly read-only deployment integrity and skill-identity summary attached
 *  to `HealthReport` (`F5`, `B-8`, `B-11`). */
export interface DeploymentIntegrityReport {
  foreign_replaced_count: number;
  foreign_replaced: DeploymentIntegrityItem[];
  missing_deployment_count: number;
  missing_deployments: DeploymentIntegrityItem[];
  broken_link_count: number;
  broken_links: BrokenLinkIntegrityItem[];
  identity_collision_count: number;
  slug_mismatch_count: number;
  identity_report: LibraryIdentityReportDto;
  hindsight_diverged_count: number;
  inspection_incomplete?: boolean;
  inspection_warnings?: string[];
}

/** Summary of one bound target with outstanding preset drift in `PresetDriftHealthSummary`. */
export interface TargetPresetDriftSummaryItem {
  target_id: string;
  target_display_name: string;
  target_kind: TargetKind | (string & {});
  reachability: PresetReachability;
  bound_preset_count: number;
  in_sync_count: number;
  missing_count: number;
  excluded_present_count: number;
  blocked_count: number;
  ad_hoc_extra_count: number;
}

/** Strictly read-only preset-binding drift and composition diagnostics summary
 *  attached to `HealthReport` (`B-4`, `B-5`). */
export interface PresetDriftHealthSummary {
  bound_targets_count: number;
  drifted_targets_count: number;
  missing_count: number;
  excluded_present_count: number;
  blocked_count: number;
  drifted_targets?: TargetPresetDriftSummaryItem[];
  composition_diagnostics?: PresetCompositionDiagnostic[];
  inspection_error?: string | null;
}

export interface HealthReport {
  generated_at: string;
  /** Whether the sources and the backup remote were checked first. */
  checked: boolean;
  needs_owner: boolean;
  updates: UpdatesHealth;
  backup: BackupHealth;
  remotes: RemoteHealth[];
  automatic_rounds: AutomaticRounds;
  /** Null once the old library is all in, or there is none. */
  legacy_adoption: LegacyAdoptionHealth | null;
  /** Non-alarming review queue summary (sm-w5y.2). */
  local_edits?: LocalEditsHealthSummary;
  /** Read-only deployment pointer integrity, broken links, and library identity summary. */
  deployment_integrity?: DeploymentIntegrityReport;
  /** Read-only preset-to-target drift and composition diagnostic summary (`B-4`, `B-5`). */
  preset_drift?: PresetDriftHealthSummary;
}

export interface RepointResult {
  skill_id: string;
  name: string;
  clone_url: string;
  subpath: string | null;
  branch: string | null;
  revision: string;
  content_changed: boolean;
}

/** The report from what is on record. No network. */
export const getHealthReport = () => invoke<HealthReport>("get_health_report");

/** Check the skill sources and the backup remote, then report. */
export const checkHealth = () => invoke<HealthReport>("check_health");

/** Where to point a skill: the watched upstream `watchId` when given, with
 *  `gitUrl` as the watch shows it, else `gitUrl` with `subpath` and `branch`
 *  as given. `subpathGiven` and `branchGiven` say which of the two the owner
 *  edited: with a watch, each replaces the watch's own. `locationConfirmed`
 *  says the owner confirmed a watch's folder and branch as shown, needed for
 *  one shown cut and not edited, whatever the address. */
export interface RepointTarget {
  gitUrl: string;
  watchId: string | null;
  /** The watch whose suggestion filled the folder and branch, kept when
   *  another address replaces its own: the backend asks its consent. */
  originWatchId: string | null;
  subpath: string | null;
  branch: string | null;
  subpathGiven: boolean;
  branchGiven: boolean;
  locationConfirmed: boolean;
}

/** Point a skill at another Git source, in place, at `target`. Without
 *  `replaceLibraryCopy` it refuses when the new source's files differ from
 *  the library copy. */
export const setSkillGitSource = (skillId: string, target: RepointTarget, replaceLibraryCopy: boolean) =>
  invoke<RepointResult>("set_skill_git_source", { skillId, ...target, replaceLibraryCopy });
