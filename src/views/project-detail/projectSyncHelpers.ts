import {
  isWslUncPath,
  type DeploymentOverlapDto,
  type NameCollisionDto,
  type ProjectSkillWithSync,
  type TargetSyncState,
} from "../../lib/targetSyncApi";

export type TFunc = (key: string, opts?: Record<string, unknown>) => string;

export function getExactSyncBadgeMeta(
  t: TFunc,
  state: TargetSyncState
): { label: string; className: string } {
  switch (state) {
    case "linked_in_sync":
      return {
        label: t("project.exactSync.linkedInSync", { defaultValue: "Linked · In Sync" }),
        className: "bg-emerald-500/10 text-emerald-700 dark:text-emerald-300",
      };
    case "in_sync":
      return {
        label: t("project.exactSync.inSync", { defaultValue: "In Sync" }),
        className: "bg-emerald-500/10 text-emerald-600 dark:text-emerald-400",
      };
    case "target_edited":
      return {
        label: t("project.exactSync.targetEdited", { defaultValue: "Project Edited" }),
        className: "bg-amber-500/10 text-amber-700 dark:text-amber-300",
      };
    case "library_ahead":
      return {
        label: t("project.exactSync.libraryAhead", { defaultValue: "Library Ahead" }),
        className: "bg-sky-500/10 text-sky-700 dark:text-sky-300",
      };
    case "diverged":
      return {
        label: t("project.exactSync.diverged", { defaultValue: "Diverged" }),
        className: "bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "diverged_no_base":
      return {
        label: t("project.exactSync.divergedNoBase", { defaultValue: "Diverged (No Base)" }),
        className: "bg-amber-500/15 text-amber-700 dark:text-amber-300",
      };
    case "missing":
      return {
        label: t("project.exactSync.missing", { defaultValue: "Missing" }),
        className: "bg-red-500/10 text-red-600 dark:text-red-400",
      };
    case "foreign_replaced":
      return {
        label: t("project.exactSync.foreignReplaced", { defaultValue: "Replaced Externally" }),
        className: "bg-red-500/10 text-red-600 dark:text-red-400",
      };
  }
}

const EXACT_STATE_PRIORITY: TargetSyncState[] = [
  "diverged",
  "diverged_no_base",
  "target_edited",
  "library_ahead",
  "foreign_replaced",
  "missing",
  "in_sync",
  "linked_in_sync",
];

/** Pick the highest-priority exact sync state across variants that carry one. */
export function resolveGroupExactSyncState(
  variants: ProjectSkillWithSync[]
): TargetSyncState | null {
  for (const state of EXACT_STATE_PRIORITY) {
    if (variants.some((variant) => variant.exact_sync_state === state)) {
      return state;
    }
  }
  return null;
}

/** Find the first tracked deployment variant matching the group's priority exact state. */
export function pickPrimarySyncVariant(
  variants: ProjectSkillWithSync[]
): ProjectSkillWithSync | null {
  const groupState = resolveGroupExactSyncState(variants);
  if (groupState) {
    const match = variants.find(
      (variant) => variant.deployment_id && variant.exact_sync_state === groupState
    );
    if (match) return match;
  }
  return variants.find((variant) => !!variant.deployment_id) ?? null;
}

/** True when an in-sync project copy is eligible for opt-in symlink conversion. */
export function canConvertProjectVariantToSymlink(
  variant: ProjectSkillWithSync | null,
  projectPath: string
): boolean {
  if (!variant?.deployment_id) return false;
  if (variant.exact_sync_state !== "in_sync") return false;
  if (variant.agent === "antigravity") return false;
  if (isWslUncPath(variant.path) || isWslUncPath(projectPath)) return false;
  return true;
}

/** Compute whether any variant in a project skill group participates in a global
 *  overlap or frontmatter name collision (`F8`). */
export function getSkillDiagnosticsFlags(
  variants: ProjectSkillWithSync[],
  overlaps: DeploymentOverlapDto[],
  nameCollisions: NameCollisionDto[]
): { hasOverlap: boolean; hasCollision: boolean } {
  const relPaths = new Set(variants.map((v) => v.relative_path.toLowerCase()));
  const fullPaths = new Set(variants.map((v) => v.path.toLowerCase()));

  const hasOverlap = overlaps.some(
    (item) =>
      relPaths.has(item.project_relative_path.toLowerCase()) ||
      fullPaths.has(item.project_path.toLowerCase())
  );

  const hasCollision = nameCollisions.some((collision) =>
    collision.entries.some(
      (entry) =>
        relPaths.has(entry.relative_path.toLowerCase()) ||
        fullPaths.has(entry.path.toLowerCase())
    )
  );

  return { hasOverlap, hasCollision };
}
