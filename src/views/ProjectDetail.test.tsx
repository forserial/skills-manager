// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { ProjectDetailDto } from "../lib/targetSyncApi";
import { ProjectDetail } from "./ProjectDetail";

const { invoke, toast, refreshManagedSkills, refreshPresets, refreshProjects } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn(), info: vi.fn() },
  refreshManagedSkills: vi.fn(async () => {}),
  refreshPresets: vi.fn(async () => {}),
  refreshProjects: vi.fn(async () => {}),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => {
  const appState = {
    projects: [
      {
        id: "proj-1",
        name: "C557711DataService",
        path: "C:\\Users\\me\\acumatica\\C557711DataService",
        workspace_type: "project",
        linked_agent_name: null,
        supports_skill_toggle: true,
        sort_order: 0,
        skill_count: 2,
        sync_health: {
          in_sync: 0,
          project_newer: 1,
          center_newer: 0,
          diverged: 1,
          project_only: 0,
        },
        created_at: 1,
        updated_at: 2,
      },
    ],
    presets: [],
    managedSkills: [],
    refreshManagedSkills,
    refreshPresets,
    refreshProjects,
  };
  return { useApp: () => appState, useOptionalApp: () => appState };
});
vi.mock("react-i18next", () => {
  const t = (key: string, opts?: Record<string, unknown>) =>
    typeof opts?.defaultValue === "string"
      ? opts.defaultValue.replace(/\{\{(\w+)\}\}/g, (_, k) => String(opts[k] ?? ""))
      : key;
  return { useTranslation: () => ({ t }) };
});

const DETAIL_FIXTURE: ProjectDetailDto = {
  project: {
    id: "proj-1",
    name: "C557711DataService",
    path: "C:\\Users\\me\\acumatica\\C557711DataService",
    workspace_type: "project",
    linked_agent_name: null,
    supports_skill_toggle: true,
    sort_order: 0,
    skill_count: 2,
    sync_health: {
      in_sync: 0,
      project_newer: 1,
      center_newer: 0,
      diverged: 1,
      project_only: 0,
    },
    created_at: 1,
    updated_at: 2,
  },
  agents: [
    {
      key: "freehand",
      display_name: "Freehand",
      enabled: true,
      installed: true,
      is_custom: false,
    },
  ],
  skills: [
    {
      name: "handoff",
      dir_name: "handoff",
      relative_path: "handoff",
      description: "Handoff skill",
      path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\handoff",
      files: ["SKILL.md"],
      enabled: true,
      agent: "freehand",
      agent_display_name: "Freehand",
      tags: [],
      in_center: true,
      sync_status: "project_newer",
      center_skill_id: "skill-handoff",
      deployment_id: "dep-handoff",
      exact_sync_state: "target_edited",
    },
    {
      name: "acumatica-dev",
      dir_name: "acumatica-dev",
      relative_path: "acumatica-dev",
      description: "Diverged skill",
      path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\acumatica-dev",
      files: ["SKILL.md"],
      enabled: true,
      agent: "freehand",
      agent_display_name: "Freehand",
      tags: [],
      in_center: true,
      sync_status: "diverged",
      center_skill_id: "skill-acu",
      deployment_id: "dep-acu",
      exact_sync_state: "diverged",
    },
  ],
  overlaps: [
    {
      agent_key: "freehand",
      project_agent_group: "freehand",
      project_relative_dir: ".freehand/skills",
      project_relative_path: "handoff",
      project_path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\handoff",
      global_target_id: "global:freehand",
      global_path: "C:\\Users\\me\\.freehand\\skills\\handoff",
      skill_id: "skill-handoff",
      frontmatter_name: "handoff",
      match_reason: "same_skill",
    },
  ],
  name_collisions: [
    {
      frontmatter_name: "handoff",
      scope: "within_target",
      affected_agents: ["freehand"],
      entries: [
        {
          agent_group: "freehand",
          relative_dir: ".freehand/skills",
          relative_path: "handoff",
          path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\handoff",
          skill_id: "skill-handoff",
        },
        {
          agent_group: "freehand",
          relative_dir: ".freehand/skills",
          relative_path: "handoff-2",
          path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\handoff-2",
          skill_id: "skill-handoff-2",
        },
      ],
    },
  ],
};

function findButton(root: ParentNode, text: string): HTMLButtonElement {
  const match = Array.from(root.querySelectorAll("button")).find(
    (btn) => btn.textContent?.includes(text) || btn.getAttribute("aria-label") === text
  );
  if (!match) throw new Error(`Button "${text}" not found`);
  return match;
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("ProjectDetail overlaps, collisions, and exact two-way sync / 3-way merge", () => {
  it("renders F8 overlap/collision banner, removes redundant overlap, pulls target_edited, and resolves 3-way merge conflicts", async () => {
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_project_detail") return DETAIL_FIXTURE;
      if (cmd === "get_project_agent_targets") return DETAIL_FIXTURE.agents;
      if (cmd === "get_settings") return null;
      if (cmd === "delete_project_skill") return null;
      if (cmd === "pull_from_target") {
        return {
          ok: true,
          dry_run: false,
          action: "pull",
          deployment_id: "dep-handoff",
          skill_id: "skill-handoff",
          skill_name: "handoff",
          target_id: "proj-target",
          target_display_name: "C557711DataService",
          state_before: "target_edited",
          state_after: "in_sync",
          changed: true,
          deployed_tree_oid: "oid-1",
          affected_files: ["SKILL.md"],
          checkpoint_updated: true,
        };
      }
      if (cmd === "merge_with_target") {
        if (!args?.resolutions) {
          return {
            status: "conflicts",
            deployment_id: "dep-acu",
            skill_id: "skill-acu",
            skill_name: "acumatica-dev",
            target_id: "proj-target",
            dry_run: false,
            auto_merged_files: ["notes.md"],
            conflicts: [
              {
                path: "SKILL.md",
                kind: "text",
                description: "changed on both sides, and the edits clash",
                base_content: "# Base",
                library_content: "# Library version",
                target_content: "# Target project version",
                is_binary: false,
              },
            ],
          };
        }
        return {
          status: "merged",
          deployment_id: "dep-acu",
          skill_id: "skill-acu",
          skill_name: "acumatica-dev",
          target_id: "proj-target",
          dry_run: false,
          state_before: "diverged",
          deployed_tree_oid: "oid-merged",
          auto_merged_files: ["notes.md"],
          resolved_files: ["SKILL.md"],
          kept_library_files: [],
          took_target_files: ["SKILL.md"],
          checkpoint_updated: true,
        };
      }
      return {};
    });

    const node = mount(
      <MemoryRouter initialEntries={["/project/proj-1"]}>
        <Routes>
          <Route path="/project/:id" element={<ProjectDetail />} />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    // 1. F8 Overlap & Name Collision banner + row badges
    const banner = node.querySelector<HTMLElement>('[data-testid="project-diagnostics-banner"]')!;
    expect(banner).not.toBeNull();
    expect(banner.textContent).toContain("Global + Project Overlaps (1)");
    expect(banner.textContent).toContain("Frontmatter Name Collisions (1)");
    expect(node.textContent).toContain("Overlap");
    expect(node.textContent).toContain("Collision");

    // 2. Remove redundant overlap copy
    await act(async () => {
      findButton(banner, "Remove Redundant Copy").click();
    });
    expect(invoke).toHaveBeenCalledWith("delete_project_skill", {
      projectId: "proj-1",
      skillRelativePath: "handoff",
      agent: "freehand",
    });

    // 3. Exact 5-state sync badges + 1-click Pull to Library for target_edited
    expect(node.textContent).toContain("Project Edited");
    expect(node.textContent).toContain("Diverged");

    await act(async () => {
      findButton(node, "Pull to Library").click();
    });
    expect(invoke).toHaveBeenCalledWith("pull_from_target", {
      deploymentId: "dep-handoff",
      force: false,
      dryRun: false,
    });

    // 4. 3-Way Merge returning conflicts -> conflict resolution modal -> submit Keep Target
    await act(async () => {
      findButton(node, "3-Way Merge").click();
    });
    expect(invoke).toHaveBeenCalledWith("merge_with_target", {
      deploymentId: "dep-acu",
      resolutions: null,
      dryRun: false,
    });

    const dialog = document.body.querySelector<HTMLElement>(
      '[data-testid="merge-conflict-dialog"]'
    )!;
    expect(dialog).not.toBeNull();
    expect(dialog.textContent).toContain("# Library version");

    const applyButton = findButton(dialog, "Apply Merge");
    expect(applyButton.disabled).toBe(true);

    await act(async () => {
      findButton(dialog, "Keep Target").click();
    });
    expect(applyButton.disabled).toBe(false);

    await act(async () => {
      applyButton.click();
    });

    expect(invoke).toHaveBeenCalledWith("merge_with_target", {
      deploymentId: "dep-acu",
      resolutions: [{ path: "SKILL.md", strategy: "keep_target" }],
      dryRun: false,
    });
    expect(document.body.querySelector('[data-testid="merge-conflict-dialog"]')).toBeNull();
    expect(toast.success).toHaveBeenCalledWith(
      expect.stringContaining("Merged acumatica-dev cleanly")
    );
  });

  it("requires explicit confirmation for diverged_no_base force pull and supports Convert to Symlink on eligible in_sync copies", async () => {
    const fixture: ProjectDetailDto = {
      ...DETAIL_FIXTURE,
      overlaps: [],
      name_collisions: [],
      skills: [
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "legacy-copy",
          dir_name: "legacy-copy",
          relative_path: "legacy-copy",
          deployment_id: "dep-nobase",
          exact_sync_state: "diverged_no_base",
        },
        {
          ...DETAIL_FIXTURE.skills[1],
          name: "clean-copy",
          dir_name: "clean-copy",
          relative_path: "clean-copy",
          deployment_id: "dep-insync",
          exact_sync_state: "in_sync",
        },
      ],
    };

    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_project_detail") return fixture;
      if (cmd === "get_project_agent_targets") return fixture.agents;
      if (cmd === "get_settings") return null;
      if (cmd === "pull_from_target") return { ok: true, changed: true };
      if (cmd === "convert_copy_to_symlink") return { ok: true, changed: true, mode: "symlink" };
      return {};
    });

    const node = mount(
      <MemoryRouter initialEntries={["/project/proj-1"]}>
        <Routes>
          <Route path="/project/:id" element={<ProjectDetail />} />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    expect(node.textContent).toContain("Diverged (No Base)");

    // Clicking Pull Target -> Library opens confirmation dialog first (never silent overwrite)
    await act(async () => {
      findButton(node, "Pull Target -> Library").click();
    });
    expect(invoke).not.toHaveBeenCalledWith("pull_from_target", expect.anything());

    // Confirming calls pull_from_target with force: true
    const confirmBtn = Array.from(node.querySelectorAll("button")).find(
      (btn) => btn.textContent === "Pull Target -> Library"
    )!;
    await act(async () => {
      confirmBtn.click();
    });
    expect(invoke).toHaveBeenCalledWith("pull_from_target", {
      deploymentId: "dep-nobase",
      force: true,
      dryRun: false,
    });

    // Eligible in_sync copy exposes Convert to Symlink
    await act(async () => {
      findButton(node, "Convert to Symlink").click();
    });
    expect(invoke).toHaveBeenCalledWith("convert_copy_to_symlink", {
      deploymentId: "dep-insync",
      dryRun: false,
    });
  });
});
