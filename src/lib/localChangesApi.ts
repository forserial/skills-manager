import { invoke } from "@tauri-apps/api/core";
import type { SkillSourceDiffEntry } from "./tauri";

// Mirrors src-tauri/src/core/baseline.rs, baseline/local_changes.rs, and
// baseline/checkpoints.rs (sm-69q.3, sm-w5y.2). Field names are snake_case, as
// serde writes them; `Option` fields are `| null`.

/** How a skill's baseline was recorded. */
export type BaselineOrigin =
  | "install"
  | "update"
  | "merge"
  | "backfill"
  | "checkpoint"
  | "other";

/** Where a skill stands against its baseline (upstream or local checkpoint). */
export type LocalState =
  | "clean"
  | "changed"
  /** A git skill with no baseline yet. */
  | "baseline_unknown"
  /** A git skill pending in a library sync conflict; treat like unknown. */
  | "baseline_suspect"
  /** A local/import skill without a checkpoint yet, or an untrackable source. */
  | "untracked";

export type FileChangeState = "modified" | "added" | "deleted";

export interface LocalFileChange {
  path: string;
  state: FileChangeState;
}

export interface LocalChanges {
  skill_id: string;
  state: LocalState;
  baseline_revision: string | null;
  /** Unix seconds from persisted Baseline.recorded_at (multiply by 1000 for JS Date). */
  baseline_recorded_at?: number | null;
  /** Persisted BaselineRecord.checkpoint_note for checkpoint origins. */
  checkpoint_note?: string | null;
  /** Sorted by path; empty unless `state` is "changed". */
  files: LocalFileChange[];
}

/** One skill card's marker. Clean and untracked skills have none. */
export interface LocalChangeMarker {
  skill_id: string;
  state: LocalState;
  change_count: number | null;
}

export interface LocalDiff extends LocalChanges {
  base_source: "base_store" | "fetch" | null;
  /** Baseline as `original_text`, library copy as `updated_text`. Null when
   *  the baseline content could not be had; `files` still lists the paths. */
  entries: SkillSourceDiffEntry[] | null;
  message: string | null;
}

export type SeedCheckpointStatus = "seeded" | "skipped" | "failed";

export interface SeedCheckpointEntry {
  skill_id: string;
  name: string;
  source_type: string;
  status: SeedCheckpointStatus;
  revision: string | null;
  file_count: number | null;
  message?: string | null;
}

export interface SeedCheckpointsReport {
  ok: boolean;
  dry_run: boolean;
  seeded: number;
  skipped: number;
  failed: number;
  skills: SeedCheckpointEntry[];
}

export interface CheckpointResult {
  ok: boolean;
  dry_run: boolean;
  skill_id: string;
  name: string;
  previous_state: LocalState;
  previous_revision: string | null;
  revision: string;
  file_count: number;
  accepted_files: LocalFileChange[];
  checkpoint_note?: string | null;
  content_hash_updated: boolean;
}

export interface RevertResult {
  ok: boolean;
  dry_run: boolean;
  skill_id: string;
  name: string;
  baseline_revision: string;
  baseline_origin: BaselineOrigin;
  restored_files: string[];
  added_files: string[];
  deleted_files: string[];
  preserved_local_only?: string[];
  skipped_diverged_targets?: string[];
  local_changes?: LocalChanges | null;
  content_hash_updated: boolean;
}

/** Local and imported skills use `Origin::Checkpoint` baselines; git and
 *  skills.sh skills keep their upstream commit baseline intact for 3-way merges. */
export const isCheckpointSource = (sourceType: string): boolean =>
  sourceType === "local" || sourceType === "import";

export const isGitSource = (sourceType: string): boolean =>
  sourceType === "git" || sourceType === "skillssh";

export const getSkillLocalChanges = (skillId: string) =>
  invoke<LocalChanges>("get_skill_local_changes", { skillId });

export const getLocalChangeMarkers = () =>
  invoke<LocalChangeMarker[]>("get_local_change_markers");

export const getSkillLocalDiff = (skillId: string) =>
  invoke<LocalDiff>("get_skill_local_diff", { skillId });

/** Snapshot the current library files of a `local`/`import` skill as its new
 *  `Origin::Checkpoint` baseline (sm-w5y.2). Never call on git/skills.sh skills. */
export const acceptSkillCheckpoint = (skillId: string, note?: string | null) =>
  invoke<CheckpointResult>("accept_skill_checkpoint", {
    skillId,
    note: note ?? null,
  });

/** Seed `Origin::Checkpoint` baselines for legacy `local`/`import` skills lacking one. */
export const seedLocalSkillCheckpoints = () =>
  invoke<SeedCheckpointsReport>("seed_local_skill_checkpoints");

/** Revert the full skill or selected relative paths back to its recorded baseline. */
export const revertSkillToBaseline = (skillId: string, paths?: string[] | null) =>
  invoke<RevertResult>("revert_skill_to_baseline", {
    skillId,
    paths: paths ?? null,
  });
