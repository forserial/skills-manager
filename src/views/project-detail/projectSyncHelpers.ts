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

/** True whenever a variant is bound to a tracked deployment record (`M1`).
 *  Tracking is determined strictly by `deployment_id`, never by whether exact
 *  classification succeeded (`exact_sync_state` may be null when disabled or
 *  when classification failed). */
export function isTrackedDeploymentVariant(
  variant: ProjectSkillWithSync
): variant is ProjectSkillWithSync & { deployment_id: string } {
  return Boolean(variant.deployment_id);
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

/** True when an in-sync project copy is eligible for opt-in symlink conversion.
 *  Prefers Stage 1A's authoritative backend `can_convert_to_symlink` field. */
export function canConvertProjectVariantToSymlink(
  variant: ProjectSkillWithSync | null,
  projectPath: string
): boolean {
  if (!variant?.deployment_id) return false;
  if (typeof variant.can_convert_to_symlink === "boolean") {
    return variant.can_convert_to_symlink;
  }
  if (variant.exact_sync_state !== "in_sync") return false;
  if (variant.agent === "antigravity") return false;
  if (isWslUncPath(variant.path) || isWslUncPath(projectPath)) return false;
  return true;
}

export function normalizeComparablePath(pathValue: string): string {
  return pathValue.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
}

/** Extract the parent agent skills directory (e.g. `.claude/skills`) from a
 *  variant's path so multi-agent grouped rows identify which copy is targeted. */
export function extractVariantRelativeDir(variant: ProjectSkillWithSync): string {
  const normPath = variant.path.replace(/\\/g, "/").replace(/\/+$/, "");
  const normRel = variant.relative_path.replace(/\\/g, "/").replace(/^\/+|\/+$/g, "");
  const suffix = normRel ? `/${normRel}` : "";
  const dirWithoutSkill =
    suffix && normPath.toLowerCase().endsWith(suffix.toLowerCase())
      ? normPath.slice(0, normPath.length - suffix.length)
      : normPath;
  const parts = dirWithoutSkill.split("/").filter(Boolean);
  if (parts.length >= 2) {
    return `${parts[parts.length - 2]}/${parts[parts.length - 1]}`;
  }
  return variant.agent_display_name || variant.agent;
}

export function formatVariantTargetLabel(variant: ProjectSkillWithSync): string {
  const relDir = extractVariantRelativeDir(variant);
  const agentName = variant.agent_display_name || variant.agent;
  return relDir === agentName ? agentName : `${agentName} (${relDir})`;
}

/** Find the project skill variant matching a specific overlap diagnostic row. */
export function findVariantForOverlap(
  overlap: DeploymentOverlapDto,
  skills: readonly ProjectSkillWithSync[]
): ProjectSkillWithSync | null {
  const overlapFull = normalizeComparablePath(overlap.project_path);
  const overlapRel = normalizeComparablePath(overlap.project_relative_path);
  const overlapAgent = overlap.project_agent_group.toLowerCase();

  return (
    skills.find(
      (variant) =>
        normalizeComparablePath(variant.path) === overlapFull ||
        (variant.agent.toLowerCase() === overlapAgent &&
          normalizeComparablePath(variant.relative_path) === overlapRel)
    ) ?? null
  );
}

/** True when a tracked project copy carries unpushed local edits or divergence. */
export function isVariantEditedOrDiverged(variant: ProjectSkillWithSync | null): boolean {
  if (!variant) return false;
  if (variant.exact_sync_state) {
    return (
      variant.exact_sync_state === "target_edited" ||
      variant.exact_sync_state === "diverged" ||
      variant.exact_sync_state === "diverged_no_base"
    );
  }
  return variant.sync_status === "project_newer" || variant.sync_status === "diverged";
}

/** Compute whether any variant in a project skill group participates in a global
 *  overlap or frontmatter name collision (`F8`). Matches by `(agent_group, relative_path)`
 *  pair or normalized full path — never bare `relative_path` across unrelated agents. */
export function getSkillDiagnosticsFlags(
  variants: ProjectSkillWithSync[],
  overlaps: DeploymentOverlapDto[],
  nameCollisions: NameCollisionDto[]
): { hasOverlap: boolean; hasCollision: boolean } {
  const agentRelPairs = new Set(
    variants.map(
      (v) => `${v.agent.toLowerCase()}::${normalizeComparablePath(v.relative_path)}`
    )
  );
  const fullPaths = new Set(variants.map((v) => normalizeComparablePath(v.path)));

  const hasOverlap = overlaps.some(
    (item) =>
      agentRelPairs.has(
        `${item.project_agent_group.toLowerCase()}::${normalizeComparablePath(item.project_relative_path)}`
      ) || fullPaths.has(normalizeComparablePath(item.project_path))
  );

  const hasCollision = nameCollisions.some((collision) =>
    collision.entries.some(
      (entry) =>
        agentRelPairs.has(
          `${entry.agent_group.toLowerCase()}::${normalizeComparablePath(entry.relative_path)}`
        ) || fullPaths.has(normalizeComparablePath(entry.path))
    )
  );

  return { hasOverlap, hasCollision };
}
