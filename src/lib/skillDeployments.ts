import type { ManagedSkill, Project, ProjectAgentTarget, ToolInfo } from "./tauri";

// Mirrors `SkillDeploymentDto` in src-tauri/src/commands/skills.rs (F7).
export type DeploymentTargetKind =
  | "global_agent"
  | "shared_dir"
  | "agent_instance"
  | "project_dir"
  | "linked_workspace";

export type DeploymentScope = "global" | "shared" | "instance" | "project";

export type DeploymentFilterMode =
  | "all"
  | "deployed"
  | "undeployed_in_preset"
  | "dormant"
  | "global"
  | "shared"
  | "instance"
  | "project";

export interface SkillDeployment {
  id: string;
  target_id: string;
  target_kind: DeploymentTargetKind | (string & {});
  agent_key: string;
  instance_key?: string | null;
  display_name: string;
  project_id?: string | null;
  project_name?: string | null;
  relative_path: string;
  target_path: string;
  mode: string;
  enabled: boolean;
  target_enabled?: boolean;
  effectively_enabled?: boolean;
  status: string;
  synced_at: number | null;
}

declare module "./tauri" {
  interface ManagedSkill {
    /** Unified deployments across global agents, profiles/instances, and projects (F7). */
    deployments?: SkillDeployment[];
  }
}

export interface GroupedSkillDeployments {
  global: SkillDeployment[];
  shared: SkillDeployment[];
  instance: SkillDeployment[];
  project: SkillDeployment[];
}

export interface DeploymentFilterCounts {
  deployed: number;
  undeployedInPreset: number;
  dormant: number;
  global: number;
  shared: number;
  instance: number;
  project: number;
}

export function deploymentScopeOf(targetKind: string): DeploymentScope {
  if (targetKind === "global_agent") return "global";
  if (targetKind === "shared_dir") return "shared";
  if (targetKind === "agent_instance") return "instance";
  return "project";
}

function leafName(path: string, fallback: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() || fallback;
}

type SkillDeploymentInput = Pick<ManagedSkill, "targets" | "deployments"> & {
  name?: string;
};

type SkillDormancyInput = Pick<
  ManagedSkill,
  "targets" | "deployments" | "in_any_preset"
> & {
  name?: string;
};

/** Return the skill's unified deployments, falling back to legacy global
 *  `targets` only when `deployments` is omitted (e.g. legacy test fixtures). */
export function getSkillDeployments(skill: SkillDeploymentInput): SkillDeployment[] {
  if (Array.isArray(skill.deployments)) {
    return skill.deployments;
  }

  return skill.targets.map((target) => ({
    id: target.id,
    target_id: `global:${target.tool}`,
    target_kind: "global_agent",
    agent_key: target.tool,
    instance_key: null,
    display_name: target.tool,
    project_id: null,
    project_name: null,
    relative_path: leafName(target.target_path, skill.name ?? target.skill_id),
    target_path: target.target_path,
    mode: target.mode,
    enabled: true,
    target_enabled: true,
    effectively_enabled: true,
    status: target.status,
    synced_at: target.synced_at,
  }));
}

/** Mirrors Rust CLI `is_effectively_enabled() && status == "ok"` semantics. */
export function isDeploymentActive(deployment: SkillDeployment): boolean {
  const effectivelyEnabled =
    deployment.effectively_enabled ??
    (deployment.enabled && (deployment.target_enabled ?? true));
  return effectivelyEnabled && deployment.status === "ok";
}

export function hasDeploymentWarning(deployment: SkillDeployment): boolean {
  return (
    deployment.status === "missing" ||
    deployment.status === "foreign_replaced" ||
    deployment.status === "error"
  );
}

export function isNestedRelativePath(relativePath: string): boolean {
  const normalized = relativePath
    .replace(/\\/g, "/")
    .split("/")
    .filter((segment) => segment.length > 0 && segment !== ".");
  return normalized.length > 1;
}

/** A skill is Deployed when it has at least one active deployment across
 *  Global, Profile/Instance, OR Project scopes (F7). */
export function isSkillDeployed(skill: SkillDeploymentInput): boolean {
  return getSkillDeployments(skill).some(isDeploymentActive);
}

/** A skill is truly Dormant when it has 0 active deployments AND belongs to 0
 *  direct or inherited presets (Stage 2 Track 4, F19). */
export function isSkillDormant(skill: SkillDormancyInput): boolean {
  return !isSkillDeployed(skill) && !skill.in_any_preset;
}

/** A skill is Undeployed-in-Preset when it has 0 active deployments yet is still
 *  referenced by at least one direct or inherited preset (Stage 2 Track 4, F19). */
export function isSkillUndeployedInPreset(skill: SkillDormancyInput): boolean {
  return !isSkillDeployed(skill) && Boolean(skill.in_any_preset);
}

export function skillHasActiveScope(
  skill: SkillDeploymentInput,
  scope: DeploymentScope,
): boolean {
  return getSkillDeployments(skill).some(
    (deployment) =>
      isDeploymentActive(deployment) &&
      deploymentScopeOf(deployment.target_kind) === scope,
  );
}

export function matchesDeploymentFilter(
  skill: SkillDormancyInput,
  filter: DeploymentFilterMode,
): boolean {
  switch (filter) {
    case "all":
      return true;
    case "deployed":
      return isSkillDeployed(skill);
    case "undeployed_in_preset":
      return isSkillUndeployedInPreset(skill);
    case "dormant":
      return isSkillDormant(skill);
    case "global":
    case "shared":
    case "instance":
    case "project":
      return skillHasActiveScope(skill, filter);
  }
}

export function countSkillsByDeployment(
  skills: readonly SkillDormancyInput[],
): DeploymentFilterCounts {
  let deployed = 0;
  let undeployedInPreset = 0;
  let dormant = 0;
  let global = 0;
  let shared = 0;
  let instance = 0;
  let project = 0;

  for (const skill of skills) {
    const deployments = getSkillDeployments(skill);
    let hasGlobal = false;
    let hasShared = false;
    let hasInstance = false;
    let hasProject = false;

    for (const deployment of deployments) {
      if (!isDeploymentActive(deployment)) continue;
      const scope = deploymentScopeOf(deployment.target_kind);
      if (scope === "global") hasGlobal = true;
      else if (scope === "shared") hasShared = true;
      else if (scope === "instance") hasInstance = true;
      else hasProject = true;
    }

    if (hasGlobal || hasShared || hasInstance || hasProject) {
      deployed += 1;
    } else if (skill.in_any_preset) {
      undeployedInPreset += 1;
    } else {
      dormant += 1;
    }

    if (hasGlobal) global += 1;
    if (hasShared) shared += 1;
    if (hasInstance) instance += 1;
    if (hasProject) project += 1;
  }

  return { deployed, undeployedInPreset, dormant, global, shared, instance, project };
}

export function groupDeploymentsByScope(
  deployments: readonly SkillDeployment[],
): GroupedSkillDeployments {
  const global: SkillDeployment[] = [];
  const shared: SkillDeployment[] = [];
  const instance: SkillDeployment[] = [];
  const project: SkillDeployment[] = [];

  for (const deployment of deployments) {
    const scope = deploymentScopeOf(deployment.target_kind);
    if (scope === "global") global.push(deployment);
    else if (scope === "shared") shared.push(deployment);
    else if (scope === "instance") instance.push(deployment);
    else project.push(deployment);
  }

  return { global, shared, instance, project };
}

/** Format a shared directory deployment label (e.g. `"Shared (~/.agents/skills)"`). */
export function formatSharedLabel(deployment: SkillDeployment): string {
  return deployment.display_name.trim() || "Shared (~/.agents/skills)";
}

/** Format an agent instance label like `"Hermes (acumatica-dev)"` as
 *  `"Hermes · acumatica-dev"` for scannable chips and badges. */
export function formatInstanceLabel(deployment: SkillDeployment): string {
  const raw = deployment.display_name.trim();
  const parenMatch = raw.match(/^(.+?)\s*\((.+)\)$/);
  if (parenMatch) {
    return `${parenMatch[1].trim()} · ${parenMatch[2].trim()}`;
  }
  if (raw) return raw;

  const instanceSuffix = deployment.instance_key?.replace(/^(?:profile|wsl):/, "");
  return instanceSuffix ? `${deployment.agent_key} · ${instanceSuffix}` : deployment.agent_key;
}

/** Format a global deployment's display name using known tool metadata when available. */
export function formatGlobalLabel(
  deployment: SkillDeployment,
  tools?: readonly ToolInfo[],
): string {
  const known = tools?.find((tool) => tool.key === deployment.agent_key)?.display_name;
  return known || deployment.display_name || deployment.agent_key;
}

/** Format a project deployment's human-readable project name. */
export function formatProjectName(
  deployment: SkillDeployment,
  projects?: readonly Project[],
): string {
  if (deployment.project_name) return deployment.project_name;
  if (deployment.project_id && projects) {
    const found = projects.find((project) => project.id === deployment.project_id);
    if (found) return found.name;
  }
  return deployment.display_name || deployment.target_id;
}

function slugifyLinkedKey(name: string): string {
  return name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

/** Deduplicate project-capable tools by their relative skills directory,
 *  matching Rust `project_agent_targets_for_record` without IPC or disk scans. */
export function deriveProjectAgentTargets(
  project: Project,
  tools: readonly ToolInfo[],
): ProjectAgentTarget[] {
  if (project.workspace_type === "linked") {
    const linkedKey =
      project.linked_agent_key?.trim() ||
      slugifyLinkedKey(project.name) ||
      `linked_${project.id}`;
    return [
      {
        key: linkedKey,
        display_name: project.linked_agent_name || project.name,
        enabled: true,
        installed: true,
        is_custom: false,
      },
    ];
  }

  const byRelDir = new Map<string, ToolInfo[]>();
  for (const tool of tools) {
    const rel = tool.project_relative_skills_dir?.trim().replace(/\\/g, "/").replace(/^\/+|\/+$/g, "");
    if (!rel) continue;
    const list = byRelDir.get(rel);
    if (list) list.push(tool);
    else byRelDir.set(rel, [tool]);
  }

  const targets: ProjectAgentTarget[] = [];
  for (const group of byRelDir.values()) {
    const primary = group[0];
    const anyInstalled = group.some((tool) => tool.installed);
    const enabled = group.some((tool) => tool.installed && tool.enabled);
    targets.push({
      key: primary.key,
      display_name: primary.display_name,
      installed: anyInstalled,
      enabled,
      is_custom: primary.is_custom,
    });
  }

  return targets;
}
