import { invoke } from "@tauri-apps/api/core";
import type { GitCredentialSource } from "./tauri";

// Mirrors src-tauri/src/core/health_report.rs (sm-2eo.7): the report the
// Health page and `skills-manager-cli health` both render. Field names are
// snake_case, as serde writes them; `Option` fields are `| null`. Times are
// RFC 3339.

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

export interface SourceSuggestion {
  git_url: string;
  subpath: string | null;
  branch: string | null;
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
  /** The skill's own error, only where it is not the group's. */
  error: string | null;
  hold: HoldDetail | null;
  /** Watched upstreams a skill whose source is gone could switch to. */
  suggested_sources?: SourceSuggestion[];
}

/** Skills from one repository (or local skills) that need the owner for one
 *  cause, stated once. */
export interface OwnerGroup {
  id: string;
  cause: SkillState;
  /** Null for skills that are not installed from a Git repository. */
  repository: { key: string; url: string } | null;
  error: string | null;
  since: string | null;
  /** While automatic reads leave the repository alone: until when. */
  next_retry_at: string | null;
  actions: OwnerAction[];
  skills: OwnerSkill[];
}

export interface PinnedSkill {
  id: string;
  name: string;
  source_state: SkillState;
}

export interface UpdatesHealth {
  total: number;
  needs_owner: number;
  counts: Record<SkillState, number>;
  groups: OwnerGroup[];
  pinned_in_source_state: PinnedSkill[];
}

export interface BackupHealth {
  configured: boolean;
  /** Exactly when the backup banner shows: the last push failed. */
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
  actions: OwnerAction[];
}

export interface RemoteHealth {
  scope: "backup" | "source";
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

export interface HealthReport {
  generated_at: string;
  /** Whether the sources and the backup remote were checked first. */
  checked: boolean;
  needs_owner: boolean;
  updates: UpdatesHealth;
  backup: BackupHealth;
  remotes: RemoteHealth[];
  automatic_rounds: AutomaticRounds;
}

export interface SetSourceResult {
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

/** Point a skill at another Git source, in place. Without
 *  `replaceLibraryCopy` it refuses when the new source's files differ from
 *  the library copy. */
export const setSkillGitSource = (
  skillId: string,
  gitUrl: string,
  subpath: string | null,
  branch: string | null,
  replaceLibraryCopy: boolean
) =>
  invoke<SetSourceResult>("set_skill_git_source", {
    skillId,
    gitUrl,
    subpath,
    branch,
    replaceLibraryCopy,
  });
