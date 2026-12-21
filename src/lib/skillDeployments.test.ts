import { describe, expect, it } from "vitest";
import type { ManagedSkill, Project, ToolInfo } from "./tauri";
import {
  countSkillsByDeployment,
  deploymentScopeOf,
  deriveProjectAgentTargets,
  formatInstanceLabel,
  formatSharedLabel,
  getSkillDeployments,
  groupDeploymentsByScope,
  hasDeploymentWarning,
  isDeploymentActive,
  isNestedRelativePath,
  isSkillDeployed,
  isSkillDormant,
  isSkillUndeployedInPreset,
  matchesDeploymentFilter,
  type SkillDeployment,
} from "./skillDeployments";

function makeSkill(overrides: Partial<ManagedSkill> = {}): ManagedSkill {
  return {
    id: "s1",
    name: "demo",
    description: null,
    source_type: "local",
    source_ref: null,
    source_ref_resolved: null,
    source_subpath: null,
    source_branch: null,
    source_revision: null,
    remote_revision: null,
    update_status: "local_only",
    last_checked_at: null,
    last_check_error: null,
    central_path: "/lib/demo",
    enabled: true,
    created_at: 0,
    updated_at: 0,
    status: "ok",
    targets: [],
    preset_ids: [],
    tags: [],
    pack_key: "local:lib",
    pack_label: "lib",
    pack_kind: "local_folder",
    curation_note: null,
    in_any_preset: false,
    ...overrides,
  };
}

function makeDeployment(overrides: Partial<SkillDeployment> = {}): SkillDeployment {
  return {
    id: "d1",
    target_id: "global:claude_code",
    target_kind: "global_agent",
    agent_key: "claude_code",
    instance_key: null,
    display_name: "Claude Code",
    project_id: null,
    project_name: null,
    relative_path: "demo",
    target_path: "/home/.claude/skills/demo",
    mode: "symlink",
    enabled: true,
    status: "ok",
    synced_at: 100,
    ...overrides,
  };
}

describe("skillDeployments helpers", () => {
  it("maps target_kind values to unified scopes", () => {
    expect(deploymentScopeOf("global_agent")).toBe("global");
    expect(deploymentScopeOf("shared_dir")).toBe("shared");
    expect(deploymentScopeOf("agent_instance")).toBe("instance");
    expect(deploymentScopeOf("project_dir")).toBe("project");
    expect(deploymentScopeOf("linked_workspace")).toBe("project");
  });

  it("treats project-only and profile-only active deployments as Deployed, never Dormant", () => {
    const globalOnly = makeSkill({
      id: "global-only",
      deployments: [makeDeployment({ target_kind: "global_agent" })],
    });
    const profileOnly = makeSkill({
      id: "profile-only",
      deployments: [
        makeDeployment({
          id: "d-prof",
          target_id: "instance:hermes:profile:acumatica-dev",
          target_kind: "agent_instance",
          agent_key: "hermes",
          instance_key: "profile:acumatica-dev",
          display_name: "Hermes (acumatica-dev)",
          mode: "copy",
        }),
      ],
    });
    const projectOnly = makeSkill({
      id: "project-only",
      deployments: [
        makeDeployment({
          id: "d-proj",
          target_id: "project:p1:.freehand/skills",
          target_kind: "project_dir",
          agent_key: "freehand",
          display_name: "C557711DataService (.freehand/skills)",
          project_id: "p1",
          project_name: "C557711DataService",
        }),
      ],
    });
    const disabledProjectOnly = makeSkill({
      id: "disabled-proj",
      deployments: [
        makeDeployment({
          id: "d-disabled",
          target_kind: "project_dir",
          project_id: "p1",
          enabled: false,
          status: "ok",
        }),
      ],
    });
    const missingOnly = makeSkill({
      id: "missing-only",
      deployments: [
        makeDeployment({
          id: "d-missing",
          target_kind: "agent_instance",
          enabled: true,
          status: "missing",
        }),
      ],
    });
    const dormant = makeSkill({ id: "dormant", deployments: [] });

    expect(isSkillDeployed(globalOnly)).toBe(true);
    expect(isSkillDeployed(profileOnly)).toBe(true);
    expect(isSkillDeployed(projectOnly)).toBe(true);
    expect(isSkillDormant(projectOnly)).toBe(false);
    expect(isSkillDormant(profileOnly)).toBe(false);

    expect(isSkillDeployed(disabledProjectOnly)).toBe(false);
    expect(isSkillDormant(disabledProjectOnly)).toBe(true);
    expect(isSkillDeployed(missingOnly)).toBe(false);
    expect(isSkillDormant(dormant)).toBe(true);

    const counts = countSkillsByDeployment([
      globalOnly,
      profileOnly,
      projectOnly,
      disabledProjectOnly,
      missingOnly,
      dormant,
    ]);
    expect(counts).toEqual({
      deployed: 3,
      undeployedInPreset: 0,
      dormant: 3,
      global: 1,
      shared: 0,
      instance: 1,
      project: 1,
    });

    expect(matchesDeploymentFilter(projectOnly, "project")).toBe(true);
    expect(matchesDeploymentFilter(projectOnly, "global")).toBe(false);
    expect(matchesDeploymentFilter(profileOnly, "instance")).toBe(true);
    expect(matchesDeploymentFilter(dormant, "dormant")).toBe(true);
  });

  it("falls back to legacy targets only when deployments is undefined", () => {
    const legacy = makeSkill({
      targets: [
        {
          id: "t1",
          skill_id: "s1",
          tool: "claude_code",
          target_path: "/home/.claude/skills/demo",
          mode: "symlink",
          status: "ok",
          synced_at: 1,
        },
      ],
    });
    const deps = getSkillDeployments(legacy);
    expect(deps).toHaveLength(1);
    expect(deps[0].target_kind).toBe("global_agent");
    expect(isSkillDeployed(legacy)).toBe(true);

    const explicitEmpty = makeSkill({
      targets: legacy.targets,
      deployments: [],
    });
    expect(getSkillDeployments(explicitEmpty)).toEqual([]);
  });

  it("groups scopes, flags nested paths and warnings, and formats profile labels", () => {
    const globalDep = makeDeployment({ id: "g1", target_kind: "global_agent" });
    const instanceDep = makeDeployment({
      id: "i1",
      target_kind: "agent_instance",
      agent_key: "hermes",
      instance_key: "profile:acumatica-dev",
      display_name: "Hermes (acumatica-dev)",
      relative_path: "taught/smart-home-stack",
      status: "foreign_replaced",
    });
    const projectDep = makeDeployment({
      id: "p1",
      target_kind: "linked_workspace",
      project_id: "proj-1",
      project_name: "lingotorte",
      relative_path: "demo",
      enabled: false,
      status: "ok",
    });

    const grouped = groupDeploymentsByScope([globalDep, instanceDep, projectDep]);
    expect(grouped.global).toHaveLength(1);
    expect(grouped.instance).toHaveLength(1);
    expect(grouped.project).toHaveLength(1);

    expect(formatInstanceLabel(instanceDep)).toBe("Hermes · acumatica-dev");
    expect(isNestedRelativePath(instanceDep.relative_path)).toBe(true);
    expect(isNestedRelativePath(projectDep.relative_path)).toBe(false);
    expect(hasDeploymentWarning(instanceDep)).toBe(true);
    expect(isDeploymentActive(instanceDep)).toBe(false);
    expect(isDeploymentActive(projectDep)).toBe(false);
  });

  it("derives deduplicated project agent targets from tools without disk scans", () => {
    const project: Project = {
      id: "proj-1",
      name: "lingotorte",
      path: "/work/lingotorte",
      workspace_type: "project",
      linked_agent_name: null,
      supports_skill_toggle: true,
      sort_order: 0,
      skill_count: 2,
      sync_health: { in_sync: 2, project_newer: 0, center_newer: 0, diverged: 0, project_only: 0 },
      created_at: 0,
      updated_at: 0,
    };
    const tools: ToolInfo[] = [
      {
        key: "claude_code",
        display_name: "Claude Code",
        installed: true,
        skills_dir: "/home/.claude/skills",
        enabled: true,
        is_custom: false,
        has_path_override: false,
        project_relative_skills_dir: ".claude/skills",
        has_project_path_override: false,
        category: "coding",
        icon: null,
      },
      {
        key: "cline",
        display_name: "Cline",
        installed: false,
        skills_dir: "/home/.cline/skills",
        enabled: true,
        is_custom: false,
        has_path_override: false,
        project_relative_skills_dir: ".agents/skills",
        has_project_path_override: false,
        category: "coding",
        icon: null,
      },
      {
        key: "antigravity",
        display_name: "Antigravity",
        installed: true,
        skills_dir: "/home/.gemini/skills",
        enabled: true,
        is_custom: false,
        has_path_override: false,
        project_relative_skills_dir: ".agents/skills",
        has_project_path_override: false,
        category: "coding",
        icon: null,
      },
    ];

    const targets = deriveProjectAgentTargets(project, tools);
    expect(targets).toHaveLength(2);
    expect(targets[0]).toMatchObject({ key: "claude_code", installed: true, enabled: true });
    // Shared `.agents/skills` group is installed & enabled because Antigravity is installed & enabled.
    expect(targets[1]).toMatchObject({ key: "cline", installed: true, enabled: true });
  });

  it("treats enabled deployments under paused parent targets as Dormant (effectively_enabled=false)", () => {
    const pausedProfileSkill = makeSkill({
      id: "paused-profile-skill",
      deployments: [
        makeDeployment({
          id: "dep-paused",
          target_id: "instance:hermes:profile:cadence",
          target_kind: "agent_instance",
          agent_key: "hermes",
          instance_key: "profile:cadence",
          display_name: "Hermes (cadence)",
          enabled: true,
          target_enabled: false,
          effectively_enabled: false,
          status: "ok",
        }),
      ],
    });
    const disabledActiveParentSkill = makeSkill({
      id: "disabled-active-parent",
      deployments: [
        makeDeployment({
          id: "dep-disabled",
          target_id: "instance:hermes:profile:lumen",
          target_kind: "agent_instance",
          agent_key: "hermes",
          enabled: false,
          target_enabled: true,
          effectively_enabled: false,
          status: "ok",
        }),
      ],
    });
    const activeProfileSkill = makeSkill({
      id: "active-profile-skill",
      deployments: [
        makeDeployment({
          id: "dep-active",
          target_id: "instance:hermes:profile:lumen",
          target_kind: "agent_instance",
          agent_key: "hermes",
          enabled: true,
          target_enabled: true,
          effectively_enabled: true,
          status: "ok",
        }),
      ],
    });

    expect(isDeploymentActive(pausedProfileSkill.deployments![0])).toBe(false);
    expect(isSkillDeployed(pausedProfileSkill)).toBe(false);
    expect(isSkillDormant(pausedProfileSkill)).toBe(true);
    expect(matchesDeploymentFilter(pausedProfileSkill, "deployed")).toBe(false);
    expect(matchesDeploymentFilter(pausedProfileSkill, "instance")).toBe(false);
    expect(matchesDeploymentFilter(pausedProfileSkill, "dormant")).toBe(true);

    expect(
      countSkillsByDeployment([
        pausedProfileSkill,
        disabledActiveParentSkill,
        activeProfileSkill,
      ])
    ).toEqual({
      deployed: 1,
      undeployedInPreset: 0,
      dormant: 2,
      global: 0,
      shared: 0,
      instance: 1,
      project: 0,
    });
  });

  it("supports shared_dir (~/.agents/skills) in scopes, counts, grouping, and filters", () => {
    const sharedDeployment = makeDeployment({
      id: "d-shared",
      target_id: "shared:user_agents",
      target_kind: "shared_dir",
      agent_key: "agents_shared",
      display_name: "Shared (~/.agents/skills)",
      target_path: "/home/.agents/skills/demo",
      mode: "symlink",
      enabled: true,
      status: "ok",
    });
    const sharedSkill = makeSkill({
      id: "shared-only",
      deployments: [sharedDeployment],
    });

    expect(isSkillDeployed(sharedSkill)).toBe(true);
    expect(isSkillDormant(sharedSkill)).toBe(false);
    expect(matchesDeploymentFilter(sharedSkill, "shared")).toBe(true);
    expect(matchesDeploymentFilter(sharedSkill, "global")).toBe(false);
    expect(formatSharedLabel(sharedDeployment)).toBe("Shared (~/.agents/skills)");

    const grouped = groupDeploymentsByScope([sharedDeployment]);
    expect(grouped.shared).toHaveLength(1);
    expect(grouped.global).toHaveLength(0);

    expect(countSkillsByDeployment([sharedSkill])).toEqual({
      deployed: 1,
      undeployedInPreset: 0,
      dormant: 0,
      global: 0,
      shared: 1,
      instance: 0,
      project: 0,
    });
  });

  it("uses linked_agent_key from backend for linked workspaces instead of synthesizing linked_<id>", () => {
    const linked: Project = {
      id: "ws-42",
      name: "My Custom Workspace",
      path: "/work/custom-ws",
      workspace_type: "linked",
      linked_agent_name: "Custom WS",
      linked_agent_key: "my-custom-workspace",
      supports_skill_toggle: false,
      sort_order: 0,
      skill_count: 1,
      sync_health: { in_sync: 1, project_newer: 0, center_newer: 0, diverged: 0, project_only: 0 },
      created_at: 0,
      updated_at: 0,
    };

    const targets = deriveProjectAgentTargets(linked, []);
    expect(targets).toHaveLength(1);
    expect(targets[0].key).toBe("my-custom-workspace");
  });

  it("separates true Dormant from Undeployed-in-Preset using in_any_preset (F19)", () => {
    const deployedInPreset = makeSkill({
      id: "s-deployed-preset",
      deployments: [makeDeployment({ target_kind: "global_agent" })],
      in_any_preset: true,
    });
    const undeployedInPreset = makeSkill({
      id: "s-undeployed-preset",
      deployments: [],
      in_any_preset: true,
    });
    const trulyDormant = makeSkill({
      id: "s-truly-dormant",
      deployments: [],
      in_any_preset: false,
    });
    const legacyNoFlag = makeSkill({
      id: "s-legacy-dormant",
      deployments: [],
    });

    expect(isSkillDeployed(deployedInPreset)).toBe(true);
    expect(isSkillUndeployedInPreset(deployedInPreset)).toBe(false);
    expect(isSkillDormant(deployedInPreset)).toBe(false);

    expect(isSkillDeployed(undeployedInPreset)).toBe(false);
    expect(isSkillUndeployedInPreset(undeployedInPreset)).toBe(true);
    expect(isSkillDormant(undeployedInPreset)).toBe(false);
    expect(matchesDeploymentFilter(undeployedInPreset, "undeployed_in_preset")).toBe(true);
    expect(matchesDeploymentFilter(undeployedInPreset, "dormant")).toBe(false);

    expect(isSkillDormant(trulyDormant)).toBe(true);
    expect(isSkillUndeployedInPreset(trulyDormant)).toBe(false);
    expect(matchesDeploymentFilter(trulyDormant, "dormant")).toBe(true);
    expect(matchesDeploymentFilter(trulyDormant, "undeployed_in_preset")).toBe(false);

    expect(isSkillDormant(legacyNoFlag)).toBe(true);
    expect(isSkillUndeployedInPreset(legacyNoFlag)).toBe(false);

    expect(
      countSkillsByDeployment([
        deployedInPreset,
        undeployedInPreset,
        trulyDormant,
        legacyNoFlag,
      ]),
    ).toEqual({
      deployed: 1,
      undeployedInPreset: 1,
      dormant: 2,
      global: 1,
      shared: 0,
      instance: 0,
      project: 0,
    });
  });

  it("enforces required Wave 10 DTO fields on ManagedSkill at compile time (CODEX-W10-W3-9)", () => {
    const valid: ManagedSkill = makeSkill({
      pack_key: "repo:github.com/acme/tools",
      pack_label: "acme/tools",
      pack_kind: "repo",
      curation_note: null,
      in_any_preset: false,
    });
    expect(valid.curation_note).toBeNull();
    expect(valid.in_any_preset).toBe(false);

    // @ts-expect-error in_any_preset and pack metadata are required on ManagedSkill
    const missingRequired: ManagedSkill = {
      id: "missing",
      name: "missing",
      description: null,
      source_type: "local",
      source_ref: null,
      source_ref_resolved: null,
      source_subpath: null,
      source_branch: null,
      source_revision: null,
      remote_revision: null,
      update_status: "local_only",
      last_checked_at: null,
      last_check_error: null,
      central_path: "/lib/missing",
      enabled: true,
      created_at: 0,
      updated_at: 0,
      status: "ok",
      targets: [],
      preset_ids: [],
      tags: [],
    };
    expect(missingRequired.id).toBe("missing");
  });
});
