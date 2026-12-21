import { invoke } from "@tauri-apps/api/core";

// ── Shared Curation & Files Constants (exact Rust contract mirrors) ──

/** Maximum character length enforced by Rust `core::curation_notes::MAX_CURATION_NOTE_CHARS`. */
export const MAX_CURATION_NOTE_CHARS = 4000;

/** Cross-view DOM event broadcast whenever a curation note is saved, cleared, or pruned. */
export const CURATION_NOTES_CHANGED_EVENT = "curation-notes-changed";

// ── Packs & Hermes Usage DTOs (core/packs.rs, core/usage_signals.rs) ──

export type PackKind =
  | "repo"
  | "site"
  | "local_import"
  | "local_folder"
  | "unknown";

export interface PackSummaryDto {
  pack_key: string;
  pack_label: string;
  pack_kind: PackKind | (string & {});
  total_count: number;
  deployed_count: number;
  undeployed_count: number;
  in_preset_count: number;
  dormant_count: number;
  error_count: number;
  evaluated_count: number;
  watched_moved_count: number;
  hermes_used_count: number;
  curation_note: string | null;
  skill_ids: string[];
}

export interface HermesUsageSummary {
  use_count: number;
  view_count: number;
  last_used_at: string | null;
  last_used_at_ms: number | null;
  profile_count: number;
  sources: string[];
}

// ── Curation Notes DTOs (core/curation_notes.rs, commands/curation.rs) ──

export type CurationNoteScope = "skill" | "pack" | "preset";

export interface CurationNoteRecord {
  schema_version: number;
  scope: CurationNoteScope;
  target_key: string;
  note: string;
  updated_at: number;
}

export interface PrunePackNotesResultDto {
  dry_run: boolean;
  pruned_pack_keys: string[];
  pruned_count: number;
}

export interface CurationNotesChangedDetail {
  scope: CurationNoteScope;
  targetKey?: string;
  note?: string | null;
  prunedPackKeys?: string[];
}

// ── Tag Facets Migration DTOs (core/tag_facets.rs, commands/curation.rs) ──

export type TagFacetKind = "domain" | "workflow" | "origin" | "custom";

export type TagFacetMigrationActionKind =
  | "drop_redundant_source"
  | "rename"
  | "drop_legacy_profile"
  | "keep_already_faceted";

export interface TagFacetMigrationAction {
  from_tag: string;
  to_tag?: string | null;
  action: TagFacetMigrationActionKind;
  reason: string;
  affected_skill_count: number;
  affected_skill_ids: string[];
  expected_skill_ids: string[];
}

export interface TagFacetMigrationPlan {
  actions: TagFacetMigrationAction[];
  total_tags_inspected: number;
  total_skills_affected: number;
  drop_profile_tags: boolean;
}

export interface TagFacetMigrationReport {
  dry_run: boolean;
  applied_actions: number;
  renamed_tags: number;
  deleted_tags: number;
  skipped_tags: number;
  affected_skill_ids: string[];
  actions: TagFacetMigrationAction[];
}

export interface ApplyTagFacetMigrationOptions {
  plan?: TagFacetMigrationPlan | null;
  dropProfileTags?: boolean;
  dryRun?: boolean;
}

// ── Read-Only Skill Files DTOs (commands/skills.rs, upstream 4186e7f port) ──

export type SkillFileContentKind = "text" | "binary" | "too_large";

export interface SkillFileDto {
  relative_path: string;
  size: number;
  executable: boolean;
}

export interface SkillFileContentDto {
  relative_path: string;
  content_kind: SkillFileContentKind | (string & {});
  text: string | null;
  byte_len: number;
}

// ── Cross-View Curation Note Events ──

export function dispatchCurationNotesChanged(
  detail: CurationNotesChangedDetail,
): void {
  if (typeof window === "undefined") return;
  window.dispatchEvent(
    new CustomEvent<CurationNotesChangedDetail>(CURATION_NOTES_CHANGED_EVENT, {
      detail,
    }),
  );
}

export function onCurationNotesChanged(
  listener: (detail: CurationNotesChangedDetail) => void,
): () => void {
  if (typeof window === "undefined") return () => {};
  const handler = (event: Event) => {
    listener((event as CustomEvent<CurationNotesChangedDetail>).detail);
  };
  window.addEventListener(CURATION_NOTES_CHANGED_EVENT, handler);
  return () => window.removeEventListener(CURATION_NOTES_CHANGED_EVENT, handler);
}

// ── Tauri IPC Wrappers (11 commands registered in src-tauri/src/lib.rs) ──

export const listSkillPacks = () =>
  invoke<PackSummaryDto[]>("list_skill_packs");

export const getHermesUsageSignals = () =>
  invoke<Record<string, HermesUsageSummary>>("get_hermes_usage_signals");

export const getCurationNotes = (scope?: CurationNoteScope | null) =>
  invoke<CurationNoteRecord[]>("get_curation_notes", {
    scope: scope ?? null,
  });

export const setCurationNote = (
  scope: CurationNoteScope,
  targetKey: string,
  note: string,
) =>
  invoke<CurationNoteRecord>("set_curation_note", {
    scope,
    targetKey,
    note,
  });

export const clearCurationNote = (
  scope: CurationNoteScope,
  targetKey: string,
) =>
  invoke<boolean>("clear_curation_note", {
    scope,
    targetKey,
  });

export const pruneUnusedPackCurationNotes = (dryRun = false) =>
  invoke<PrunePackNotesResultDto>("prune_unused_pack_curation_notes", {
    dryRun,
  });

export const previewTagFacetMigration = (dropProfileTags = false) =>
  invoke<TagFacetMigrationPlan>("preview_tag_facet_migration", {
    dropProfileTags,
  });

export const applyTagFacetMigration = (
  options?: ApplyTagFacetMigrationOptions,
) =>
  invoke<TagFacetMigrationReport>("apply_tag_facet_migration", {
    plan: options?.plan ?? null,
    dropProfileTags: options?.dropProfileTags ?? false,
    dryRun: options?.dryRun ?? false,
  });

export const listSkillFiles = (skillId: string) =>
  invoke<SkillFileDto[]>("list_skill_files", { skillId });

export const readSkillFile = (skillId: string, relativePath: string) =>
  invoke<SkillFileContentDto>("read_skill_file", { skillId, relativePath });

export const revealSkillFolder = (skillId: string) =>
  invoke<void>("reveal_skill_folder", { skillId });
