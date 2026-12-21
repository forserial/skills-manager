// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ManagedSkill, Project, ToolInfo } from "../lib/tauri";
import type { SkillDeployment } from "../lib/skillDeployments";
import { SkillProjectsSection } from "./SkillProjectsSection";

const apiMocks = vi.hoisted(() => ({
  getProjectSkills: vi.fn(),
  getProjectAgentTargets: vi.fn(),
  slugifySkillNames: vi.fn(),
  exportSkillToProject: vi.fn(),
  deleteProjectSkill: vi.fn(),
  refreshManagedSkills: vi.fn(async () => {}),
}));
const targetApiMocks = vi.hoisted(() => ({
  listDeploymentTargets: vi.fn(async () => [] as unknown[]),
  listTargetDeployDescriptors: vi.fn(async () => [] as unknown[]),
  ensureSharedUserAgentsTarget: vi.fn(),
  checkTargetDeployIdentity: vi.fn(async () => [] as unknown[]),
  deploySkillToTarget: vi.fn(),
  undeploySkillFromTarget: vi.fn(),
  forgetDeploymentDbOnly: vi.fn(async () => {}),
  relinkTrackedDeployment: vi.fn(),
}));
const toastMocks = vi.hoisted(() => ({ success: vi.fn(), warning: vi.fn(), error: vi.fn() }));
const appFixture = vi.hoisted(() => ({
  tools: [] as ToolInfo[],
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) =>
      opts && "defaultValue" in opts
        ? String(opts.defaultValue).replace(/\{\{(\w+)\}\}/g, (_, k) => String(opts[k] ?? ""))
        : key,
  }),
}));
vi.mock("sonner", () => ({ toast: toastMocks }));
vi.mock("../context/AppContext", () => ({
  useOptionalApp: () => ({
    tools: appFixture.tools,
    refreshManagedSkills: apiMocks.refreshManagedSkills,
  }),
}));
vi.mock("../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/tauri")>()),
  getProjectSkills: apiMocks.getProjectSkills,
  getProjectAgentTargets: apiMocks.getProjectAgentTargets,
  slugifySkillNames: apiMocks.slugifySkillNames,
  exportSkillToProject: apiMocks.exportSkillToProject,
  deleteProjectSkill: apiMocks.deleteProjectSkill,
}));
vi.mock("../lib/targetSyncApi", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/targetSyncApi")>()),
  listDeploymentTargets: targetApiMocks.listDeploymentTargets,
  listTargetDeployDescriptors: targetApiMocks.listTargetDeployDescriptors,
  ensureSharedUserAgentsTarget: targetApiMocks.ensureSharedUserAgentsTarget,
  checkTargetDeployIdentity: targetApiMocks.checkTargetDeployIdentity,
  deploySkillToTarget: targetApiMocks.deploySkillToTarget,
  undeploySkillFromTarget: targetApiMocks.undeploySkillFromTarget,
  forgetDeploymentDbOnly: targetApiMocks.forgetDeploymentDbOnly,
  relinkTrackedDeployment: targetApiMocks.relinkTrackedDeployment,
}));

const baseSkill: ManagedSkill = {
  id: "s-demo",
  name: "smart-home-stack",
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
  central_path: "/lib/smart-home-stack",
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
};

const projectA: Project = {
  id: "proj-lingo",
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

const projectB: Project = {
  id: "proj-acu",
  name: "C557711DataService",
  path: "/work/C557711DataService",
  workspace_type: "project",
  linked_agent_name: null,
  supports_skill_toggle: true,
  sort_order: 1,
  skill_count: 43,
  sync_health: { in_sync: 43, project_newer: 0, center_newer: 0, diverged: 0, project_only: 0 },
  created_at: 0,
  updated_at: 0,
};

const claudeTool: ToolInfo = {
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
};

const freehandTool: ToolInfo = {
  key: "freehand",
  display_name: "Freehand",
  installed: true,
  skills_dir: "/home/.freehand/skills",
  enabled: true,
  is_custom: false,
  has_path_override: false,
  project_relative_skills_dir: ".freehand/skills",
  has_project_path_override: false,
  category: "coding",
  icon: null,
};

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.clearAllMocks();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  appFixture.tools = [claudeTool, freehandTool];
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

describe("SkillProjectsSection unified scope deployments", () => {
  it("groups Global, Profile, and Project deployments from skill.deployments with zero disk rescans", async () => {
    const deployments: SkillDeployment[] = [
      {
        id: "dep-global",
        target_id: "global:claude_code",
        target_kind: "global_agent",
        agent_key: "claude_code",
        instance_key: null,
        display_name: "Claude Code",
        project_id: null,
        project_name: null,
        relative_path: "smart-home-stack",
        target_path: "/home/.claude/skills/smart-home-stack",
        mode: "symlink",
        enabled: true,
        status: "ok",
        synced_at: 100,
      },
      {
        id: "dep-profile",
        target_id: "instance:hermes:profile:acumatica-dev",
        target_kind: "agent_instance",
        agent_key: "hermes",
        instance_key: "profile:acumatica-dev",
        display_name: "Hermes (acumatica-dev)",
        project_id: null,
        project_name: null,
        relative_path: "taught/smart-home-stack",
        target_path: "/hermes/profiles/acumatica-dev/skills/taught/smart-home-stack",
        mode: "copy",
        enabled: true,
        status: "foreign_replaced",
        synced_at: 100,
      },
      {
        id: "dep-proj-disabled",
        target_id: "project:proj-lingo:.claude/skills",
        target_kind: "project_dir",
        agent_key: "claude_code",
        instance_key: null,
        display_name: "lingotorte (.claude/skills)",
        project_id: "proj-lingo",
        project_name: "lingotorte",
        relative_path: "smart-home-stack",
        target_path: "/work/lingotorte/.claude/skills-disabled/smart-home-stack",
        mode: "symlink",
        enabled: false,
        status: "ok",
        synced_at: 100,
      },
      {
        id: "dep-proj-missing",
        target_id: "project:proj-acu:.freehand/skills",
        target_kind: "project_dir",
        agent_key: "freehand",
        instance_key: null,
        display_name: "C557711DataService (.freehand/skills)",
        project_id: "proj-acu",
        project_name: "C557711DataService",
        relative_path: "smart-home-stack",
        target_path: "/work/C557711DataService/.freehand/skills/smart-home-stack",
        mode: "symlink",
        enabled: true,
        status: "missing",
        synced_at: 100,
      },
    ];

    await act(async () =>
      root.render(
        <SkillProjectsSection
          skill={{ ...baseSkill, deployments }}
          projects={[projectA, projectB]}
        />,
      ),
    );

    // Zero O(N) disk rescans or slugify RPCs on mount/render!
    expect(apiMocks.getProjectSkills).not.toHaveBeenCalled();
    expect(apiMocks.getProjectAgentTargets).not.toHaveBeenCalled();
    expect(apiMocks.slugifySkillNames).not.toHaveBeenCalled();

    const globalSection = container.querySelector('[data-testid="deployments-scope-global"]')!;
    expect(globalSection.textContent).toContain("Claude Code");
    expect(globalSection.textContent).toContain("symlink");

    const instanceSection = container.querySelector('[data-testid="deployments-scope-instance"]')!;
    expect(instanceSection.textContent).toContain("Hermes · acumatica-dev");
    expect(instanceSection.textContent).toContain("copy");
    expect(instanceSection.querySelector('[data-testid="deployment-nested-path"]')?.textContent)
      .toBe("taught/smart-home-stack");
    expect(
      instanceSection.querySelector('[data-testid="deployment-warning-badge"]')?.getAttribute("data-status"),
    ).toBe("foreign_replaced");

    const projectSection = container.querySelector('[data-testid="deployments-scope-project"]')!;
    expect(projectSection.textContent).toContain("lingotorte");
    expect(projectSection.textContent).toContain("C557711DataService");
    expect(projectSection.querySelector('[data-testid="deployment-disabled-badge"]')).toBeTruthy();
    expect(
      projectSection.querySelector('[data-testid="deployment-warning-badge"]')?.getAttribute("data-status"),
    ).toBe("missing");
  });

  it("adds and removes project deployments via backend commands with confirmation", async () => {
    const onChanged = vi.fn();
    apiMocks.exportSkillToProject.mockResolvedValue(undefined);
    apiMocks.deleteProjectSkill.mockResolvedValue(undefined);

    const existingDep: SkillDeployment = {
      id: "dep-proj-1",
      target_id: "project:proj-lingo:.claude/skills",
      target_kind: "project_dir",
      agent_key: "claude_code",
      instance_key: null,
      display_name: "Claude Code",
      project_id: "proj-lingo",
      project_name: "lingotorte",
      relative_path: "nested/smart-home-stack",
      target_path: "/work/lingotorte/.claude/skills/nested/smart-home-stack",
      mode: "symlink",
      enabled: true,
      status: "ok",
      synced_at: 100,
    };

    await act(async () =>
      root.render(
        <SkillProjectsSection
          skill={{ ...baseSkill, deployments: [existingDep] }}
          projects={[projectA]}
          onChanged={onChanged}
        />,
      ),
    );

    // Add to Freehand in lingotorte.
    const addFreehandBtn = [...container.querySelectorAll("button")].find(
      (b) => b.getAttribute("title") === "Freehand",
    )!;
    await act(async () => addFreehandBtn.click());
    expect(apiMocks.exportSkillToProject).toHaveBeenCalledWith("s-demo", "proj-lingo", ["freehand"]);
    expect(onChanged).toHaveBeenCalledTimes(1);
    expect(apiMocks.refreshManagedSkills).toHaveBeenCalledTimes(1);

    // Click existing Claude Code chip -> confirm removal via portaled ConfirmDialog.
    const removeClaudeBtn = [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Claude Code"),
    )!;
    await act(async () => removeClaudeBtn.click());
    const confirmDelete = [...document.body.querySelectorAll("button")].find(
      (b) => b.textContent?.trim() === "common.delete",
    )!;
    await act(async () => confirmDelete.click());
    expect(apiMocks.deleteProjectSkill).toHaveBeenCalledWith(
      "proj-lingo",
      "nested/smart-home-stack",
      "claude_code",
    );
    expect(onChanged).toHaveBeenCalledTimes(2);
  });

  it("renders Global and Profile scopes even when no projects are registered", async () => {
    const profileDep: SkillDeployment = {
      id: "dep-profile-only",
      target_id: "instance:hermes:profile:lumen",
      target_kind: "agent_instance",
      agent_key: "hermes",
      instance_key: "profile:lumen",
      display_name: "Hermes (lumen)",
      project_id: null,
      project_name: null,
      relative_path: "taught/smart-home-stack",
      target_path: "/hermes/profiles/lumen/skills/taught/smart-home-stack",
      mode: "copy",
      enabled: true,
      status: "ok",
      synced_at: 100,
    };

    await act(async () =>
      root.render(
        <SkillProjectsSection
          skill={{ ...baseSkill, deployments: [profileDep] }}
          projects={[]}
        />,
      ),
    );

    expect(container.querySelector('[data-testid="deployments-scope-instance"]')?.textContent)
      .toContain("Hermes · lumen");
    expect(container.querySelector('[data-testid="deployments-scope-project"]')).toBeNull();
  });

  it("uses authoritative CommittedProjectDeploymentDto relative_path ('demo-2') instead of fabricating skill.name ('demo') even when refreshManagedSkills is delayed/rejected", async () => {
    const demo2Skill: ManagedSkill = {
      ...baseSkill,
      id: "s-demo-2",
      name: "demo",
      central_path: "/lib/demo-2",
      deployments: [],
    };

    // Delayed/rejected refreshManagedSkills must never leave a fabricated 'demo' row.
    apiMocks.refreshManagedSkills.mockRejectedValueOnce(new Error("refresh stalled"));
    apiMocks.exportSkillToProject.mockResolvedValueOnce([
      {
        deployment_id: "dep-committed-demo-2",
        skill_id: "s-demo-2",
        agent_key: "claude_code",
        relative_path: "demo-2",
        target_path: "/work/lingotorte/.claude/skills/demo-2",
        mode: "copy",
      },
    ]);
    apiMocks.deleteProjectSkill.mockResolvedValueOnce(undefined);

    await act(async () =>
      root.render(
        <SkillProjectsSection
          skill={demo2Skill}
          projects={[projectA]}
        />,
      ),
    );

    const addClaudeBtn = [...container.querySelectorAll("button")].find(
      (b) => b.getAttribute("title") === "Claude Code",
    )!;
    await act(async () => addClaudeBtn.click());

    // The newly rendered row carries the real committed mode ('copy') and relative_path ('demo-2').
    const removeClaudeBtn = [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Claude Code"),
    )!;
    expect(removeClaudeBtn.textContent).toContain("copy");

    await act(async () => removeClaudeBtn.click());
    const confirmDelete = [...document.body.querySelectorAll("button")].find(
      (b) => b.textContent?.trim() === "common.delete",
    )!;
    await act(async () => confirmDelete.click());

    // Must remove 'demo-2', NEVER sibling 'demo'!
    expect(apiMocks.deleteProjectSkill).toHaveBeenCalledWith(
      "proj-lingo",
      "demo-2",
      "claude_code",
    );
  });

  it("hides + Add on already-deployed linked workspaces and renders Paused badge when target_enabled is false", async () => {
    const linkedWorkspace: Project = {
      ...projectA,
      id: "proj-linked",
      name: "My Custom Workspace",
      path: "/work/custom-ws",
      workspace_type: "linked",
      linked_agent_name: "Custom WS",
      linked_agent_key: "my-custom-workspace",
    };

    const deployments: SkillDeployment[] = [
      {
        id: "dep-linked-1",
        target_id: "linked:proj-linked",
        target_kind: "linked_workspace",
        agent_key: "my-custom-workspace",
        instance_key: null,
        display_name: "Custom WS",
        project_id: "proj-linked",
        project_name: "My Custom Workspace",
        relative_path: "smart-home-stack",
        target_path: "/work/custom-ws/smart-home-stack",
        mode: "symlink",
        enabled: true,
        target_enabled: true,
        effectively_enabled: true,
        status: "ok",
        synced_at: 100,
      },
      {
        id: "dep-paused-prof",
        target_id: "instance:hermes:profile:paused",
        target_kind: "agent_instance",
        agent_key: "hermes",
        instance_key: "profile:paused",
        display_name: "Hermes (paused)",
        project_id: null,
        project_name: null,
        relative_path: "smart-home-stack",
        target_path: "/hermes/profiles/paused/skills/smart-home-stack",
        mode: "copy",
        enabled: true,
        target_enabled: false,
        effectively_enabled: false,
        status: "ok",
        synced_at: 100,
      },
    ];

    await act(async () =>
      root.render(
        <SkillProjectsSection
          skill={{ ...baseSkill, deployments }}
          projects={[linkedWorkspace]}
        />,
      ),
    );

    const linkedCard = container.querySelector('[data-testid="project-deployment-card-proj-linked"]')!;
    expect(linkedCard.textContent).toContain("Custom WS");
    expect(linkedCard.textContent).not.toContain("addFromLibrary.add");

    const instanceSection = container.querySelector('[data-testid="deployments-scope-instance"]')!;
    expect(instanceSection.querySelector('[data-testid="deployment-paused-badge"]')?.textContent).toBe("Paused");
    // Only the active linked deployment counts toward activeCount (paused profile is excluded).
    expect(container.querySelector('[data-testid="deployments-active-count"]')?.textContent).toContain("1");
  });

  it("enables opt-in Shared (~/.agents/skills) target, previews identity collisions, deploys, and undeploys", async () => {
    const sharedTarget = {
      id: "shared:user_agents",
      kind: "shared_dir" as const,
      agent_key: "agents_shared",
      instance_key: null,
      project_id: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "/home/.agents/skills",
      disabled_dir: null,
      recursive_scan: false,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "builtin_shared",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };
    targetApiMocks.listDeploymentTargets.mockResolvedValueOnce([]);
    targetApiMocks.ensureSharedUserAgentsTarget.mockResolvedValueOnce(sharedTarget);
    targetApiMocks.checkTargetDeployIdentity.mockResolvedValueOnce([
      {
        frontmatter_name: "smart-home-stack",
        normalized_key: "smart-home-stack",
        target_id: "shared:user_agents",
        candidate_skill_id: "s-demo",
        candidate_relative_path: "smart-home-stack",
        colliding_relative_path: "smart-home-stack-2",
        colliding_path: "/home/.agents/skills/smart-home-stack-2",
        colliding_skill_id: "s-other",
        colliding_source: "tracked_deployment",
        message: "Another skill already uses frontmatter name 'smart-home-stack'",
      },
    ]);
    targetApiMocks.deploySkillToTarget.mockResolvedValueOnce({
      ok: true,
      dry_run: false,
      changed: true,
      skill_id: "s-demo",
      skill_name: "smart-home-stack",
      target_id: "shared:user_agents",
      target_display_name: "Shared (~/.agents/skills)",
      target_kind: "shared_dir",
      deployment_id: "dep-shared-1",
      relative_path: "smart-home-stack",
      target_path: "/home/.agents/skills/smart-home-stack",
      mode: "symlink",
      identity_warnings: [],
    });
    targetApiMocks.undeploySkillFromTarget.mockResolvedValueOnce({
      ok: true,
      dry_run: false,
      changed: true,
      removed_from_disk: true,
      removed_db_record: true,
      skill_id: "s-demo",
      skill_name: "smart-home-stack",
      target_id: "shared:user_agents",
      target_display_name: "Shared (~/.agents/skills)",
      target_kind: "shared_dir",
      deployment_id: "dep-shared-1",
    });

    await act(async () =>
      root.render(
        <SkillProjectsSection skill={{ ...baseSkill, deployments: [] }} projects={[]} />,
      ),
    );

    // 1-click opt-in Enable Shared target
    const enableBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="enable-shared-target-btn"]',
    )!;
    expect(enableBtn).not.toBeNull();
    await act(async () => enableBtn.click());
    expect(targetApiMocks.ensureSharedUserAgentsTarget).toHaveBeenCalledTimes(1);

    // Click Deploy -> pre-deploy identity collision preview appears before writing
    const sharedRow = container.querySelector<HTMLElement>('[data-testid="shared-target-row"]')!;
    const deployBtn = [...sharedRow.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Deploy"),
    )!;
    await act(async () => deployBtn.click());
    expect(targetApiMocks.checkTargetDeployIdentity).toHaveBeenCalledWith(
      "s-demo",
      "shared:user_agents",
    );
    expect(targetApiMocks.deploySkillToTarget).not.toHaveBeenCalled();

    const banner = container.querySelector<HTMLElement>('[data-testid="identity-collision-banner"]')!;
    expect(banner).not.toBeNull();
    expect(banner.textContent).toContain("smart-home-stack-2");

    // Click Deploy Anyway -> executes deploy_skill_to_target
    const proceedBtn = [...banner.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Deploy Anyway"),
    )!;
    await act(async () => proceedBtn.click());
    expect(targetApiMocks.deploySkillToTarget).toHaveBeenCalledWith("s-demo", "shared:user_agents");

    // Now Undeploy is offered on the deployed shared row
    const undeployBtn = [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Undeploy"),
    )!;
    await act(async () => undeployBtn.click());
    expect(targetApiMocks.undeploySkillFromTarget).toHaveBeenCalledWith(
      "s-demo",
      "shared:user_agents",
    );
  });

  it("offers Forget Record (DB-only) for foreign_replaced agent instance deployments", async () => {
    targetApiMocks.listDeploymentTargets.mockResolvedValueOnce([
      {
        id: "instance:hermes:wsl:openclaw",
        kind: "agent_instance",
        agent_key: "hermes",
        instance_key: "wsl:openclaw",
        project_id: null,
        display_name: "Hermes (openclaw)",
        skills_dir: "\\\\wsl.localhost\\openclaw\\home\\openclaw\\.hermes\\skills",
        disabled_dir: null,
        recursive_scan: true,
        sync_mode_override: "copy",
        auto_link_identical: false,
        discovery_source: "wsl_probe",
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 2,
      },
    ]);

    const foreignDep: SkillDeployment = {
      id: "dep-wsl-foreign",
      target_id: "instance:hermes:wsl:openclaw",
      target_kind: "agent_instance",
      agent_key: "hermes",
      instance_key: "wsl:openclaw",
      display_name: "Hermes (openclaw)",
      project_id: null,
      project_name: null,
      relative_path: "smart-home-stack",
      target_path: "\\\\wsl.localhost\\openclaw\\home\\openclaw\\.hermes\\skills\\smart-home-stack",
      mode: "copy",
      enabled: true,
      status: "foreign_replaced",
      synced_at: 100,
    };

    await act(async () =>
      root.render(
        <SkillProjectsSection skill={{ ...baseSkill, deployments: [foreignDep] }} projects={[]} />,
      ),
    );

    const row = container.querySelector<HTMLElement>(
      '[data-testid="instance-target-row-instance:hermes:wsl:openclaw"]',
    )!;
    expect(row.textContent).toContain("WSL");
    const forgetBtn = [...row.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Forget Record"),
    )!;
    await act(async () => forgetBtn.click());
    expect(targetApiMocks.forgetDeploymentDbOnly).toHaveBeenCalledWith("dep-wsl-foreign", true);
  });

  it("removes missing deployment records via exact-ID DB-only forget and refreshes on restored-placement conflict (CODEX-W8-W3-1)", async () => {
    const sharedTarget = {
      id: "shared:user_agents",
      kind: "shared_dir" as const,
      agent_key: "agents_shared",
      instance_key: null,
      project_id: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "/home/.agents/skills",
      disabled_dir: null,
      recursive_scan: false,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "builtin_shared",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };
    const missingDep: SkillDeployment = {
      id: "dep-missing-exact-1",
      target_id: "shared:user_agents",
      target_kind: "shared_dir",
      agent_key: "agents_shared",
      instance_key: null,
      display_name: "Shared (~/.agents/skills)",
      project_id: null,
      project_name: null,
      relative_path: "smart-home-stack",
      target_path: "/home/.agents/skills/smart-home-stack",
      mode: "symlink",
      enabled: true,
      status: "missing",
      synced_at: 100,
    };
    const onChanged = vi.fn();
    targetApiMocks.listDeploymentTargets.mockResolvedValue([sharedTarget]);

    // First: successful exact-ID removal
    await act(async () =>
      root.render(
        <SkillProjectsSection
          skill={{ ...baseSkill, deployments: [missingDep] }}
          projects={[]}
          onChanged={onChanged}
        />,
      ),
    );
    const removeRecordBtn = [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Remove Record"),
    )!;
    await act(async () => removeRecordBtn.click());

    expect(targetApiMocks.undeploySkillFromTarget).not.toHaveBeenCalled();
    expect(targetApiMocks.forgetDeploymentDbOnly).toHaveBeenCalledWith(
      "dep-missing-exact-1",
      false,
      { requireMissingOnDisk: true },
    );

    // Second: conflict rejection because an ordinary sync restored the placement on disk
    vi.clearAllMocks();
    targetApiMocks.listDeploymentTargets.mockResolvedValue([sharedTarget]);
    targetApiMocks.forgetDeploymentDbOnly.mockRejectedValueOnce(
      new Error("Placement already exists on disk"),
    );

    await act(async () =>
      root.render(
        <SkillProjectsSection
          skill={{ ...baseSkill, id: "s-restored", deployments: [{ ...missingDep, id: "dep-missing-exact-2" }] }}
          projects={[]}
          onChanged={onChanged}
        />,
      ),
    );
    const conflictBtn = [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Remove Record"),
    )!;
    await act(async () => conflictBtn.click());

    expect(targetApiMocks.undeploySkillFromTarget).not.toHaveBeenCalled();
    expect(targetApiMocks.forgetDeploymentDbOnly).toHaveBeenCalledWith(
      "dep-missing-exact-2",
      false,
      { requireMissingOnDisk: true },
    );
    expect(toastMocks.warning).toHaveBeenCalledWith("Placement already exists on disk");
    expect(onChanged).toHaveBeenCalledTimes(1);
    expect(apiMocks.refreshManagedSkills).toHaveBeenCalledTimes(1);
  });

  it("keeps post-deploy IdentityCollisionBanner visible across skill.deployments refreshes and clears only on dismiss or skill.id change (AGY-W8-W3-1)", async () => {
    const sharedTarget = {
      id: "shared:user_agents",
      kind: "shared_dir" as const,
      agent_key: "agents_shared",
      instance_key: null,
      project_id: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "/home/.agents/skills",
      disabled_dir: null,
      recursive_scan: false,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "builtin_shared",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };
    targetApiMocks.listDeploymentTargets.mockResolvedValue([sharedTarget]);
    targetApiMocks.checkTargetDeployIdentity.mockResolvedValueOnce([]);
    targetApiMocks.deploySkillToTarget.mockResolvedValueOnce({
      ok: true,
      dry_run: false,
      changed: true,
      skill_id: "s-demo",
      skill_name: "smart-home-stack",
      target_id: "shared:user_agents",
      target_display_name: "Shared (~/.agents/skills)",
      target_kind: "shared_dir",
      deployment_id: "dep-shared-1",
      relative_path: "smart-home-stack",
      target_path: "/home/.agents/skills/smart-home-stack",
      mode: "symlink",
      identity_warnings: [
        {
          frontmatter_name: "smart-home-stack",
          normalized_key: "smart-home-stack",
          target_id: "shared:user_agents",
          candidate_skill_id: "s-demo",
          candidate_relative_path: "smart-home-stack",
          colliding_relative_path: "smart-home-stack-copy",
          colliding_path: "/home/.agents/skills/smart-home-stack-copy",
          colliding_source: "tracked_deployment",
          message: "Collision detected after deploy",
        },
      ],
    });

    await act(async () =>
      root.render(
        <SkillProjectsSection skill={{ ...baseSkill, deployments: [] }} projects={[]} />,
      ),
    );

    const deployBtn = [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Deploy"),
    )!;
    await act(async () => deployBtn.click());
    expect(container.querySelector('[data-testid="identity-collision-banner"]')?.textContent)
      .toContain("smart-home-stack-copy");

    // Simulate refreshManagedSkills() re-rendering with a new skill.deployments array reference
    const refreshedDep: SkillDeployment = {
      id: "dep-shared-1",
      target_id: "shared:user_agents",
      target_kind: "shared_dir",
      agent_key: "agents_shared",
      instance_key: null,
      display_name: "Shared (~/.agents/skills)",
      project_id: null,
      project_name: null,
      relative_path: "smart-home-stack",
      target_path: "/home/.agents/skills/smart-home-stack",
      mode: "symlink",
      enabled: true,
      status: "ok",
      synced_at: 200,
    };
    await act(async () =>
      root.render(
        <SkillProjectsSection skill={{ ...baseSkill, deployments: [refreshedDep] }} projects={[]} />,
      ),
    );
    expect(container.querySelector('[data-testid="identity-collision-banner"]')?.textContent)
      .toContain("smart-home-stack-copy");

    // Switching to another skill clears the banner
    await act(async () =>
      root.render(
        <SkillProjectsSection
          skill={{ ...baseSkill, id: "s-other-skill", name: "other-skill", deployments: [] }}
          projects={[]}
        />,
      ),
    );
    expect(container.querySelector('[data-testid="identity-collision-banner"]')).toBeNull();
  });

  it("blocks silent deploy when checkTargetDeployIdentity rejects and requires explicit Retry or Deploy Anyway (CODEX-W8-W3-6)", async () => {
    const sharedTarget = {
      id: "shared:user_agents",
      kind: "shared_dir" as const,
      agent_key: "agents_shared",
      instance_key: null,
      project_id: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "/home/.agents/skills",
      disabled_dir: null,
      recursive_scan: false,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "builtin_shared",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };
    targetApiMocks.listDeploymentTargets.mockResolvedValue([sharedTarget]);
    targetApiMocks.checkTargetDeployIdentity.mockRejectedValueOnce(
      new Error("Identity preflight service unreachable"),
    );
    targetApiMocks.deploySkillToTarget.mockResolvedValueOnce({
      ok: true,
      dry_run: false,
      changed: true,
      skill_id: "s-demo",
      skill_name: "smart-home-stack",
      target_id: "shared:user_agents",
      target_display_name: "Shared (~/.agents/skills)",
      target_kind: "shared_dir",
      deployment_id: "dep-shared-override",
      relative_path: "smart-home-stack",
      target_path: "/home/.agents/skills/smart-home-stack",
      mode: "symlink",
      identity_warnings: [],
    });

    await act(async () =>
      root.render(
        <SkillProjectsSection skill={{ ...baseSkill, deployments: [] }} projects={[]} />,
      ),
    );

    const deployBtn = [...container.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Deploy"),
    )!;
    await act(async () => deployBtn.click());

    // Zero silent live writes after failed preflight
    expect(targetApiMocks.deploySkillToTarget).not.toHaveBeenCalled();
    const errorBanner = container.querySelector<HTMLElement>('[data-testid="deploy-preflight-error"]')!;
    expect(errorBanner).not.toBeNull();
    expect(errorBanner.textContent).toContain("Identity preflight service unreachable");

    // Explicit Deploy Anyway proceeds to live deploy
    const proceedBtn = [...errorBanner.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Deploy Anyway"),
    )!;
    await act(async () => proceedBtn.click());
    expect(targetApiMocks.deploySkillToTarget).toHaveBeenCalledWith("s-demo", "shared:user_agents");
  });

  it("holds independent per-target locks so concurrent mutations on target B cannot unlock target A (CODEX-W8-W3-9)", async () => {
    const targetA = {
      id: "instance:hermes:profile:alpha",
      kind: "agent_instance" as const,
      agent_key: "hermes",
      instance_key: "profile:alpha",
      project_id: null,
      display_name: "Hermes (alpha)",
      skills_dir: "/hermes/profiles/alpha/skills",
      disabled_dir: null,
      recursive_scan: true,
      sync_mode_override: "copy",
      auto_link_identical: false,
      discovery_source: "hermes_profile",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };
    const targetB = {
      ...targetA,
      id: "instance:hermes:profile:beta",
      instance_key: "profile:beta",
      display_name: "Hermes (beta)",
      skills_dir: "/hermes/profiles/beta/skills",
    };

    const depA: SkillDeployment = {
      id: "dep-alpha-missing",
      target_id: targetA.id,
      target_kind: "agent_instance",
      agent_key: "hermes",
      instance_key: "profile:alpha",
      display_name: "Hermes (alpha)",
      project_id: null,
      project_name: null,
      relative_path: "smart-home-stack",
      target_path: "/hermes/profiles/alpha/skills/smart-home-stack",
      mode: "copy",
      enabled: true,
      status: "missing",
      synced_at: 100,
    };

    let resolveA!: () => void;
    let resolveB!: (value: unknown) => void;
    targetApiMocks.listDeploymentTargets.mockResolvedValue([targetA, targetB]);
    targetApiMocks.checkTargetDeployIdentity.mockResolvedValue([]);
    targetApiMocks.forgetDeploymentDbOnly.mockImplementation(
      () => new Promise<void>((res) => { resolveA = res; }),
    );
    targetApiMocks.deploySkillToTarget.mockImplementation(
      () => new Promise((res) => { resolveB = res; }),
    );

    await act(async () =>
      root.render(
        <SkillProjectsSection skill={{ ...baseSkill, deployments: [depA] }} projects={[]} />,
      ),
    );

    const rowA = container.querySelector<HTMLElement>(
      `[data-testid="instance-target-row-${targetA.id}"]`,
    )!;
    const rowB = container.querySelector<HTMLElement>(
      `[data-testid="instance-target-row-${targetB.id}"]`,
    )!;

    // Start Remove Record on Target A (deferred)
    const removeA = [...rowA.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Remove Record"),
    )!;
    const redeployA = [...rowA.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Re-deploy"),
    )!;
    await act(async () => removeA.click());

    // Both conflicting buttons on Target A are disabled
    expect(removeA.disabled).toBe(true);
    expect(redeployA.disabled).toBe(true);

    // Target B remains independently actionable; start and finish Deploy on Target B
    const deployB = [...rowB.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Deploy"),
    )!;
    expect(deployB.disabled).toBe(false);
    await act(async () => deployB.click());
    expect(deployB.disabled).toBe(true);

    await act(async () => {
      resolveB({
        ok: true,
        dry_run: false,
        changed: true,
        skill_id: "s-demo",
        skill_name: "smart-home-stack",
        target_id: targetB.id,
        target_display_name: targetB.display_name,
        target_kind: "agent_instance",
        deployment_id: "dep-beta-new",
        relative_path: "smart-home-stack",
        target_path: "/hermes/profiles/beta/skills/smart-home-stack",
        mode: "copy",
        identity_warnings: [],
      });
    });

    // Target B finishing must NOT unlock Target A's still-pending controls
    expect(removeA.disabled).toBe(true);
    expect(redeployA.disabled).toBe(true);

    await act(async () => resolveA());
  });

  it("renders authoritative mode and non-waking Offline reachability badges from target descriptors (CODEX-W8-W3-15)", async () => {
    const sharedTarget = {
      id: "shared:user_agents",
      kind: "shared_dir" as const,
      agent_key: "agents_shared",
      instance_key: null,
      project_id: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "/home/.agents/skills",
      disabled_dir: null,
      recursive_scan: false,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "builtin_shared",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };
    const nonHermesInstance = {
      id: "instance:codex:profile:work",
      kind: "agent_instance" as const,
      agent_key: "codex",
      instance_key: "profile:work",
      project_id: null,
      display_name: "Codex (work)",
      skills_dir: "/home/.codex-work/skills",
      disabled_dir: null,
      recursive_scan: false,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "manual",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };
    const stoppedWslTarget = {
      id: "instance:hermes:wsl:ubuntu",
      kind: "agent_instance" as const,
      agent_key: "hermes",
      instance_key: "wsl:ubuntu",
      project_id: null,
      display_name: "Hermes (ubuntu)",
      skills_dir: "\\\\wsl.localhost\\ubuntu\\home\\me\\.hermes\\skills",
      disabled_dir: null,
      recursive_scan: true,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "wsl_probe",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };

    targetApiMocks.listDeploymentTargets.mockResolvedValue([
      sharedTarget,
      nonHermesInstance,
      stoppedWslTarget,
    ]);
    targetApiMocks.listTargetDeployDescriptors.mockResolvedValue([
      {
        target_id: sharedTarget.id,
        effective_sync_mode: "copy",
        mode_source: "global_setting",
        is_wsl: false,
        reachability: "online",
      },
      {
        target_id: nonHermesInstance.id,
        effective_sync_mode: "symlink",
        mode_source: "global_setting",
        is_wsl: false,
        reachability: "online",
      },
      {
        target_id: stoppedWslTarget.id,
        effective_sync_mode: "copy",
        mode_source: "wsl_copy_only",
        is_wsl: true,
        reachability: "offline",
        reachability_reason: "WSL distro ubuntu is stopped",
      },
    ]);

    await act(async () =>
      root.render(
        <SkillProjectsSection skill={{ ...baseSkill, deployments: [] }} projects={[]} />,
      ),
    );

    const sharedRow = container.querySelector<HTMLElement>('[data-testid="shared-target-row"]')!;
    expect(sharedRow.querySelector('[data-testid="target-mode-badge"]')?.textContent).toBe("copy");

    const codexRow = container.querySelector<HTMLElement>(
      `[data-testid="instance-target-row-${nonHermesInstance.id}"]`,
    )!;
    expect(codexRow.querySelector('[data-testid="target-mode-badge"]')?.textContent).toBe("symlink");

    const wslRow = container.querySelector<HTMLElement>(
      `[data-testid="instance-target-row-${stoppedWslTarget.id}"]`,
    )!;
    expect(wslRow.querySelector('[data-testid="target-mode-badge"]')?.textContent).toBe("copy");
    expect(wslRow.textContent).toContain("WSL");
    const reachBadge = wslRow.querySelector<HTMLElement>('[data-testid="target-reachability-badge"]')!;
    expect(reachBadge.textContent).toBe("Offline");
    expect(reachBadge.getAttribute("data-reachability")).toBe("offline");
  });

  it("suppresses witness-less Re-link on foreign_replaced rows in Skill Detail while keeping Forget Record (CODEX-W8-W3-7)", async () => {
    const sharedTarget = {
      id: "shared:user_agents",
      kind: "shared_dir" as const,
      agent_key: "agents_shared",
      instance_key: null,
      project_id: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "/home/.agents/skills",
      disabled_dir: null,
      recursive_scan: false,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "builtin_shared",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };
    const foreignSymlinkDep: SkillDeployment = {
      id: "dep-shared-foreign-symlink",
      target_id: "shared:user_agents",
      target_kind: "shared_dir",
      agent_key: "agents_shared",
      instance_key: null,
      display_name: "Shared (~/.agents/skills)",
      project_id: null,
      project_name: null,
      relative_path: "smart-home-stack",
      target_path: "/home/.agents/skills/smart-home-stack",
      mode: "symlink",
      enabled: true,
      status: "foreign_replaced",
      synced_at: 100,
    };
    targetApiMocks.listDeploymentTargets.mockResolvedValue([sharedTarget]);

    await act(async () =>
      root.render(
        <SkillProjectsSection
          skill={{ ...baseSkill, deployments: [foreignSymlinkDep] }}
          projects={[]}
        />,
      ),
    );

    const row = container.querySelector<HTMLElement>('[data-testid="shared-target-row"]')!;
    const relinkBtn = [...row.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Re-link"),
    );
    expect(relinkBtn).toBeUndefined();

    const forgetBtn = [...row.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Forget Record"),
    )!;
    expect(forgetBtn).toBeDefined();
  });

  it("holds per-target lock until refreshManagedSkills settles on both conflict recovery and normal mutations (CODEX-W8-W3-9)", async () => {
    const sharedTarget = {
      id: "shared:user_agents",
      kind: "shared_dir" as const,
      agent_key: "agents_shared",
      instance_key: null,
      project_id: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "/home/.agents/skills",
      disabled_dir: null,
      recursive_scan: false,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "builtin_shared",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };
    const missingDep: SkillDeployment = {
      id: "dep-missing-lock-test",
      target_id: "shared:user_agents",
      target_kind: "shared_dir",
      agent_key: "agents_shared",
      instance_key: null,
      display_name: "Shared (~/.agents/skills)",
      project_id: null,
      project_name: null,
      relative_path: "smart-home-stack",
      target_path: "/home/.agents/skills/smart-home-stack",
      mode: "symlink",
      enabled: true,
      status: "missing",
      synced_at: 100,
    };
    targetApiMocks.listDeploymentTargets.mockResolvedValue([sharedTarget]);

    // 1. Conflict path: forgetDeploymentDbOnly rejects, refreshManagedSkills is deferred.
    let resolveConflictRefresh!: () => void;
    targetApiMocks.forgetDeploymentDbOnly.mockRejectedValueOnce(
      new Error("Slot is no longer missing on disk"),
    );
    apiMocks.refreshManagedSkills.mockImplementationOnce(
      () => new Promise<void>((res) => { resolveConflictRefresh = res; }),
    );

    await act(async () =>
      root.render(
        <SkillProjectsSection skill={{ ...baseSkill, deployments: [missingDep] }} projects={[]} />,
      ),
    );

    const row = container.querySelector<HTMLElement>('[data-testid="shared-target-row"]')!;
    const removeBtn = [...row.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Remove Record"),
    )!;
    const redeployBtn = [...row.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Re-deploy"),
    )!;

    await act(async () => removeBtn.click());
    // Conflict settled, but refreshManagedSkills is still pending -> BOTH buttons MUST stay disabled!
    expect(removeBtn.disabled).toBe(true);
    expect(redeployBtn.disabled).toBe(true);

    await act(async () => {
      resolveConflictRefresh();
    });
    expect(removeBtn.disabled).toBe(false);
    expect(redeployBtn.disabled).toBe(false);

    // 2. Normal mutation path: undeploy succeeds, refreshManagedSkills is deferred.
    const okDep: SkillDeployment = { ...missingDep, id: "dep-ok-lock-test", status: "ok" };
    let resolveSuccessRefresh!: () => void;
    targetApiMocks.undeploySkillFromTarget.mockResolvedValueOnce({
      ok: true,
      dry_run: false,
      changed: true,
      removed_from_disk: true,
      removed_db_record: true,
      skill_id: "s-demo",
      skill_name: "smart-home-stack",
      target_id: "shared:user_agents",
      target_display_name: "Shared (~/.agents/skills)",
      target_kind: "shared_dir",
      deployment_id: "dep-ok-lock-test",
    });
    apiMocks.refreshManagedSkills.mockImplementationOnce(
      () => new Promise<void>((res) => { resolveSuccessRefresh = res; }),
    );

    await act(async () =>
      root.render(
        <SkillProjectsSection skill={{ ...baseSkill, deployments: [okDep] }} projects={[]} />,
      ),
    );

    const row2 = container.querySelector<HTMLElement>('[data-testid="shared-target-row"]')!;
    const undeployBtn = [...row2.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Undeploy"),
    )!;
    await act(async () => undeployBtn.click());

    // After optimistic removal the row shows Deploy — it MUST stay disabled until refresh settles!
    const deployAfterUndeploy = [...row2.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Deploy"),
    )!;
    expect(deployAfterUndeploy.disabled).toBe(true);

    await act(async () => {
      resolveSuccessRefresh();
    });
    expect(deployAfterUndeploy.disabled).toBe(false);
  });
});
