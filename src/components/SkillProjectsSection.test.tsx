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
const toastMocks = vi.hoisted(() => ({ success: vi.fn(), error: vi.fn() }));
const appFixture = vi.hoisted(() => ({
  tools: [] as ToolInfo[],
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) =>
      opts && "defaultValue" in opts ? String(opts.defaultValue) : key,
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
});
