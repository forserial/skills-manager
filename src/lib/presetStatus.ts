import type { ManagedSkill, Preset } from "./tauri";

export type PresetStatus = "active" | "partial" | "inactive" | "empty";

export const PRESET_BINDINGS_CHANGED_EVENT =
  "skills-manager:preset-bindings-changed";

/** Broadcasts a cross-view refresh signal whenever bindings, exclusions, or reconciles mutate state. */
export function notifyPresetBindingsChanged(): void {
  if (typeof window === "undefined") return;
  window.dispatchEvent(new CustomEvent(PRESET_BINDINGS_CHANGED_EVENT));
}

/** Subscribes to cross-view preset-binding mutations and returns an unsubscribe callback. */
export function onPresetBindingsChanged(listener: () => void): () => void {
  if (typeof window === "undefined") return () => {};
  const handler = () => listener();
  window.addEventListener(PRESET_BINDINGS_CHANGED_EVENT, handler);
  return () => window.removeEventListener(PRESET_BINDINGS_CHANGED_EVENT, handler);
}

/**
 * Resolves the canonical desktop route for a bound deployment target.
 * Project and linked workspace targets preserve the exact `target_id` in `?target=`
 * so multi-directory projects select the clicked target directory (`CODEX-W9-W3-15`, `AGY-W9-W3-10`).
 */
export function resolveBoundTargetRoute(
  targetId: string,
  targetKind?: string | null,
  projectId?: string | null,
): string {
  const isProjectTarget =
    Boolean(projectId) ||
    targetId.startsWith("project:") ||
    targetId.startsWith("linked:") ||
    targetKind === "project_dir" ||
    targetKind === "linked_workspace";

  if (isProjectTarget) {
    const resolvedProjectId =
      projectId?.trim() || targetId.split(":")[1]?.trim() || "";
    if (resolvedProjectId) {
      return `/project/${encodeURIComponent(resolvedProjectId)}?target=${encodeURIComponent(targetId)}`;
    }
  }
  return `/effective-load?target=${encodeURIComponent(targetId)}`;
}

export interface PresetStatusResult {
  status: PresetStatus;
  installed: number;
  total: number;
}

/** Granularity of the preset status tally. */
export type PresetStatusMode = "agent-pair" | "logical-skill";

/** Collects `presetId` and every transitively included child preset ID without looping on cycles. */
export function collectEffectivePresetIds(
  presetId: string,
  allPresets?: readonly Preset[]
): Set<string> {
  const byId = new Map<string, Preset>();
  if (allPresets) {
    for (const preset of allPresets) {
      byId.set(preset.id, preset);
    }
  }

  const visited = new Set<string>([presetId]);
  const stack: string[] = [presetId];

  while (stack.length > 0) {
    const currentId = stack.pop()!;
    const current = byId.get(currentId);
    const children = current?.included_preset_ids;
    if (!children || children.length === 0) continue;

    for (const childId of children) {
      if (visited.has(childId)) continue;
      visited.add(childId);
      stack.push(childId);
    }
  }

  return visited;
}

/** Returns every skill belonging directly to `preset` or transitively via `included_preset_ids`. */
export function getEffectiveSkillsForPreset(
  preset: Preset,
  skills: readonly ManagedSkill[],
  allPresets?: readonly Preset[]
): ManagedSkill[] {
  const effectiveIds = collectEffectivePresetIds(
    preset.id,
    allPresets && allPresets.length > 0 ? allPresets : [preset]
  );
  return skills.filter((skill) =>
    skill.preset_ids.some((id) => effectiveIds.has(id))
  );
}

/** How much of a preset (including any transitively included child presets) is installed in the current workspace. */
export function computePresetStatus(
  preset: Preset,
  skills: ManagedSkill[],
  agentKeys: string[],
  existsInWorkspace: (skill: ManagedSkill, agentKey: string) => boolean,
  mode: PresetStatusMode = "agent-pair",
  allPresets?: readonly Preset[]
): PresetStatusResult {
  const presetSkills = getEffectiveSkillsForPreset(preset, skills, allPresets);
  if (presetSkills.length === 0 || agentKeys.length === 0) {
    return { status: "empty", installed: 0, total: 0 };
  }
  if (mode === "logical-skill") {
    const total = presetSkills.length;
    let installed = 0;
    let anyCopy = false;
    for (const skill of presetSkills) {
      const deployed = agentKeys.filter((agentKey) => existsInWorkspace(skill, agentKey)).length;
      if (deployed > 0) anyCopy = true;
      if (deployed === agentKeys.length) installed++;
    }
    if (installed === total) return { status: "active", installed, total };
    // A skill that reached some of the project's agents but not all of them
    // is not installed — but it is not absent either. Reporting it inactive
    // would hide a half-applied preset behind the same grey pill as one that
    // was never applied at all.
    if (!anyCopy) return { status: "inactive", installed, total };
    return { status: "partial", installed, total };
  }

  const total = presetSkills.length * agentKeys.length;
  let installed = 0;
  for (const skill of presetSkills) {
    for (const agentKey of agentKeys) {
      if (existsInWorkspace(skill, agentKey)) installed++;
    }
  }
  if (installed === total) return { status: "active", installed, total };
  if (installed === 0) return { status: "inactive", installed, total };
  return { status: "partial", installed, total };
}
