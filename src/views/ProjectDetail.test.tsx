// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Route, Routes, useNavigate } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { ProjectDetailDto } from "../lib/targetSyncApi";
import { onOpenSyncInbox } from "../components/sync-inbox/inboxEvents";
import { getSkillDiagnosticsFlags } from "./project-detail/projectSyncHelpers";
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
      {
        id: "proj-2",
        name: "SecondProject",
        path: "C:\\Users\\me\\acumatica\\SecondProject",
        workspace_type: "project",
        linked_agent_name: null,
        supports_skill_toggle: true,
        sort_order: 1,
        skill_count: 1,
        sync_health: {
          in_sync: 1,
          project_newer: 0,
          center_newer: 0,
          diverged: 0,
          project_only: 0,
        },
        created_at: 1,
        updated_at: 2,
      },
      {
        id: "proj-linked",
        name: "Custom Linked WS",
        path: "C:\\Users\\me\\custom-ws",
        workspace_type: "linked",
        linked_agent_name: "Custom WS",
        linked_agent_key: "custom-linked-ws",
        supports_skill_toggle: false,
        sort_order: 2,
        skill_count: 1,
        sync_health: {
          in_sync: 0,
          project_newer: 0,
          center_newer: 0,
          diverged: 0,
          project_only: 1,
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

function RouteNavHarness({ onReady }: { onReady: (go: (path: string) => void) => void }) {
  const navigate = useNavigate();
  onReady(navigate);
  return null;
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("ProjectDetail overlaps, collisions, and exact two-way sync / 3-way merge", () => {
  it("isolates route switches so Project A overlaps/dialogs unmount immediately and late merges never open on Project B (CODEX-W3-1)", async () => {
    let resolveProjBDetail!: (detail: ProjectDetailDto) => void;
    let resolveProjAMerge!: (outcome: unknown) => void;
    let navTo!: (path: string) => void;

    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_project_detail") {
        if (args?.projectId === "proj-1") return Promise.resolve(DETAIL_FIXTURE);
        return new Promise<ProjectDetailDto>((resolve) => {
          resolveProjBDetail = resolve;
        });
      }
      if (cmd === "merge_with_target") {
        return new Promise((resolve) => {
          resolveProjAMerge = resolve;
        });
      }
      if (cmd === "get_settings") return Promise.resolve(null);
      return Promise.resolve({});
    });

    const node = mount(
      <MemoryRouter initialEntries={["/project/proj-1"]}>
        <RouteNavHarness onReady={(go) => { navTo = go; }} />
        <Routes>
          <Route path="/project/:id" element={<ProjectDetail />} />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    // No redundant get_project_agent_targets IPC when get_project_detail succeeds (AGY-W3-7).
    expect(invoke).not.toHaveBeenCalledWith("get_project_agent_targets", expect.anything());
    expect(node.querySelector('[data-testid="project-diagnostics-banner"]')).not.toBeNull();

    // Kick off a slow merge on Project A.
    await act(async () => {
      findButton(node, "3-Way Merge").click();
    });

    // Navigate to Project B while Project B's get_project_detail is still pending.
    await act(async () => {
      navTo("/project/proj-2");
    });

    // Project A's overlap banner and skill actions must immediately disappear!
    expect(node.querySelector('[data-testid="project-diagnostics-banner"]')).toBeNull();
    expect(node.textContent).not.toContain("handoff");

    // Late merge completion from Project A must NOT open MergeConflictDialog on Project B.
    await act(async () => {
      resolveProjAMerge({
        status: "conflicts",
        deployment_id: "dep-acu",
        skill_id: "skill-acu",
        skill_name: "acumatica-dev",
        target_id: "proj-target",
        dry_run: false,
        merge_witness: "w-stale-a",
        witness_stale: false,
        auto_merged_files: [],
        conflicts: [
          {
            path: "SKILL.md",
            kind: "text",
            description: "conflict",
            base_content: "a",
            library_content: "b",
            target_content: "c",
            base_present: true,
            library_present: true,
            target_present: true,
            is_binary: false,
          },
        ],
      });
    });
    expect(document.body.querySelector('[data-testid="merge-conflict-dialog"]')).toBeNull();

    // Zero mutations were issued against proj-2.
    expect(invoke).not.toHaveBeenCalledWith(
      "delete_project_skill",
      expect.objectContaining({ projectId: "proj-2" })
    );
    expect(invoke).not.toHaveBeenCalledWith(
      "remove_redundant_project_skill",
      expect.objectContaining({ projectId: "proj-2" })
    );

    // Resolve Project B cleanly.
    await act(async () => {
      resolveProjBDetail({
        ...DETAIL_FIXTURE,
        project: { ...DETAIL_FIXTURE.project, id: "proj-2", name: "SecondProject" },
        skills: [],
        overlaps: [],
        name_collisions: [],
      });
    });
    expect(node.textContent).toContain("SecondProject");
  });

  it("keeps same_frontmatter_name informational, confirms in_sync removal, upgrades target_conflict to discard confirmation, and warns on target_edited overlaps (CODEX-W3-2, AGY-W3-1)", async () => {
    const overlapFixture: ProjectDetailDto = {
      ...DETAIL_FIXTURE,
      skills: [
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "clean-overlap",
          dir_name: "clean-overlap",
          relative_path: "clean-overlap",
          path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\clean-overlap",
          deployment_id: "dep-clean",
          exact_sync_state: "in_sync",
          sync_status: "in_sync",
        },
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "edited-overlap",
          dir_name: "edited-overlap",
          relative_path: "edited-overlap",
          path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\edited-overlap",
          deployment_id: "dep-edited",
          exact_sync_state: "target_edited",
          sync_status: "project_newer",
        },
      ],
      overlaps: [
        {
          agent_key: "freehand",
          project_agent_group: "freehand",
          project_relative_dir: ".freehand/skills",
          project_relative_path: "distinct-same-name",
          project_path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\distinct-same-name",
          global_target_id: "global:freehand",
          global_path: "C:\\Users\\me\\.freehand\\skills\\distinct-same-name",
          skill_id: null,
          frontmatter_name: "distinct-same-name",
          match_reason: "same_frontmatter_name",
        },
        {
          agent_key: "freehand",
          project_agent_group: "freehand",
          project_relative_dir: ".freehand/skills",
          project_relative_path: "clean-overlap",
          project_path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\clean-overlap",
          global_target_id: "global:freehand",
          global_path: "C:\\Users\\me\\.freehand\\skills\\clean-overlap",
          skill_id: "skill-clean",
          frontmatter_name: "clean-overlap",
          match_reason: "same_skill",
        },
        {
          agent_key: "freehand",
          project_agent_group: "freehand",
          project_relative_dir: ".freehand/skills",
          project_relative_path: "edited-overlap",
          project_path: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills\\edited-overlap",
          global_target_id: "global:freehand",
          global_path: "C:\\Users\\me\\.freehand\\skills\\edited-overlap",
          skill_id: "skill-edited",
          frontmatter_name: "edited-overlap",
          match_reason: "same_skill",
        },
      ],
      name_collisions: [],
    };

    let cleanRemovalCalls = 0;
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_project_detail") return overlapFixture;
      if (cmd === "get_settings") return null;
      if (cmd === "remove_redundant_project_skill") {
        if (args?.skillRelativePath === "clean-overlap" && !args?.allowDiscardEdits) {
          cleanRemovalCalls += 1;
          throw {
            kind: "target_conflict",
            message: "Project copy changed after render",
            details: {
              conflicts: [{ path: ".env.local", reason: "local-only file present" }],
            },
          };
        }
        return null;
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

    const banner = node.querySelector<HTMLElement>('[data-testid="project-diagnostics-banner"]')!;

    // (a) same_frontmatter_name row is strictly informational with NO remove button.
    const sameNameRow = banner.querySelector<HTMLElement>(
      '[data-overlap-reason="same_frontmatter_name"]'
    )!;
    expect(sameNameRow.querySelector("button")).toBeNull();
    expect(sameNameRow.textContent).toContain("Informational");

    // (b) Clicking Remove Redundant Copy opens ConfirmDialog first; canceling writes nothing.
    await act(async () => {
      findButton(banner, "Remove Redundant Copy").click();
    });
    expect(invoke).not.toHaveBeenCalledWith("remove_redundant_project_skill", expect.anything());
    await act(async () => {
      findButton(node, "common.cancel").click();
    });
    expect(invoke).not.toHaveBeenCalledWith("remove_redundant_project_skill", expect.anything());

    // (c) Confirming sends allowDiscardEdits: false -> backend returns target_conflict ->
    //     dialog stays open and upgrades to Discard Edited Project Copy? showing '.env.local'.
    await act(async () => {
      findButton(banner, "Remove Redundant Copy").click();
    });
    const confirmCleanBtn = Array.from(node.querySelectorAll("button")).filter((b) =>
      b.textContent?.includes("Remove Redundant Copy")
    ).at(-1)!;
    await act(async () => {
      confirmCleanBtn.click();
    });
    expect(cleanRemovalCalls).toBe(1);
    expect(invoke).toHaveBeenCalledWith("remove_redundant_project_skill", {
      projectId: "proj-1",
      skillRelativePath: "clean-overlap",
      agent: "freehand",
      allowDiscardEdits: false,
    });
    expect(node.textContent).toContain("Discard Edited Project Copy?");
    expect(node.textContent).toContain(".env.local: local-only file present");

    // Confirming the upgraded discard dialog sends allowDiscardEdits: true and refreshes managedSkills.
    await act(async () => {
      findButton(node, "Discard Project Copy").click();
    });
    expect(invoke).toHaveBeenCalledWith("remove_redundant_project_skill", {
      projectId: "proj-1",
      skillRelativePath: "clean-overlap",
      agent: "freehand",
      allowDiscardEdits: true,
    });
    expect(refreshManagedSkills).toHaveBeenCalled();
    expect(refreshProjects).toHaveBeenCalled();

    // (d) target_edited row renders "Discard Edited Project Copy..." and confirms discard.
    await act(async () => {
      findButton(banner, "Discard Edited Project Copy...").click();
    });
    expect(node.textContent).toContain(".freehand/skills/edited-overlap");
    await act(async () => {
      findButton(node, "Discard Project Copy").click();
    });
    expect(invoke).toHaveBeenCalledWith("remove_redundant_project_skill", {
      projectId: "proj-1",
      skillRelativePath: "edited-overlap",
      agent: "freehand",
      allowDiscardEdits: true,
    });
  });

  it("matches diagnostics flags by (agent_group, relative_path) or full path — never bare relative_path across agents (AGY-W3-5)", () => {
    const cursorVariant = {
      ...DETAIL_FIXTURE.skills[0],
      agent: "cursor",
      agent_display_name: "Cursor",
      relative_path: "handoff",
      path: "C:\\Users\\me\\acumatica\\C557711DataService\\.cursor\\skills\\handoff",
    };
    const flags = getSkillDiagnosticsFlags(
      [cursorVariant],
      DETAIL_FIXTURE.overlaps,
      DETAIL_FIXTURE.name_collisions
    );
    expect(flags).toEqual({ hasOverlap: false, hasCollision: false });
  });

  it("respects exact_sync_state during batch Update Project and exposes per-variant actions for multi-agent grouped edits (CODEX-W3-3, CODEX-W3-18)", async () => {
    const batchAndMultiAgentFixture: ProjectDetailDto = {
      ...DETAIL_FIXTURE,
      overlaps: [],
      name_collisions: [],
      agents: [
        { key: "claude_code", display_name: "Claude Code", enabled: true, installed: true, is_custom: false },
        { key: "cursor", display_name: "Cursor", enabled: true, installed: true, is_custom: false },
      ],
      skills: [
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "ahead-skill",
          dir_name: "ahead-skill",
          relative_path: "ahead-skill",
          path: "C:\\Users\\me\\acumatica\\C557711DataService\\.claude\\skills\\ahead-skill",
          agent: "claude_code",
          agent_display_name: "Claude Code",
          sync_status: "center_newer",
          deployment_id: "dep-ahead",
          exact_sync_state: "library_ahead",
        },
        {
          ...DETAIL_FIXTURE.skills[1],
          name: "diverged-newer-lib",
          dir_name: "diverged-newer-lib",
          relative_path: "diverged-newer-lib",
          path: "C:\\Users\\me\\acumatica\\C557711DataService\\.claude\\skills\\diverged-newer-lib",
          agent: "claude_code",
          agent_display_name: "Claude Code",
          // Legacy status says center_newer (newer mtime), but exact state is diverged!
          sync_status: "center_newer",
          deployment_id: "dep-div-mtime",
          exact_sync_state: "diverged",
        },
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "shared-multi",
          dir_name: "shared-multi",
          relative_path: "shared-multi",
          path: "C:\\Users\\me\\acumatica\\C557711DataService\\.claude\\skills\\shared-multi",
          agent: "claude_code",
          agent_display_name: "Claude Code",
          sync_status: "project_newer",
          deployment_id: "dep-multi-claude",
          exact_sync_state: "target_edited",
        },
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "shared-multi",
          dir_name: "shared-multi",
          relative_path: "shared-multi",
          path: "C:\\Users\\me\\acumatica\\C557711DataService\\.cursor\\skills\\shared-multi",
          agent: "cursor",
          agent_display_name: "Cursor",
          sync_status: "project_newer",
          deployment_id: "dep-multi-cursor",
          exact_sync_state: "target_edited",
        },
      ],
    };

    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_project_detail") return batchAndMultiAgentFixture;
      if (cmd === "get_settings") return null;
      if (cmd === "push_to_target" || cmd === "pull_from_target") return { ok: true, changed: true };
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

    // Multi-agent grouped skill exposes distinct labeled actions for Claude Code and Cursor (CODEX-W3-18).
    const claudeBtn = node.querySelector<HTMLButtonElement>(
      '[data-variant-deployment-id="dep-multi-claude"] button'
    )!;
    const cursorBtn = node.querySelector<HTMLButtonElement>(
      '[data-variant-deployment-id="dep-multi-cursor"] button'
    )!;
    expect(claudeBtn.textContent).toContain("Claude Code (.claude/skills)");
    expect(cursorBtn.textContent).toContain("Cursor (.cursor/skills)");

    await act(async () => {
      cursorBtn.click();
    });
    expect(invoke).toHaveBeenCalledWith("pull_from_target", {
      deploymentId: "dep-multi-cursor",
      force: false,
      dryRun: false,
    });

    await act(async () => {
      claudeBtn.click();
    });
    expect(invoke).toHaveBeenCalledWith("pull_from_target", {
      deploymentId: "dep-multi-claude",
      force: false,
      dryRun: false,
    });

    // Enter multi-select, select all, and run Batch Update Project (CODEX-W3-3).
    invoke.mockClear();
    await act(async () => {
      findButton(node, "project.selectMode").click();
    });
    await act(async () => {
      findButton(node, "project.selectAll").click();
    });
    await act(async () => {
      findButton(node, "project.batchUpdateProject").click();
    });

    // ONLY library_ahead ('dep-ahead') receives push_to_target; diverged & target_edited untouched!
    expect(invoke).toHaveBeenCalledWith("push_to_target", {
      deploymentId: "dep-ahead",
      force: false,
      dryRun: false,
    });
    expect(invoke).not.toHaveBeenCalledWith(
      "push_to_target",
      expect.objectContaining({ deploymentId: "dep-div-mtime" })
    );
    expect(invoke).not.toHaveBeenCalledWith("update_project_skill_from_center", expect.anything());
    expect(toast.warning).toHaveBeenCalledWith(expect.stringContaining("Skipped"));
  });

  it("handles stale merge_witness refresh and explicit binary modify-vs-delete labels in both directions (CODEX-W3-6, CODEX-W3-11)", async () => {
    let mergeAttempt = 0;
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_project_detail") return DETAIL_FIXTURE;
      if (cmd === "get_settings") return null;
      if (cmd === "merge_with_target") {
        mergeAttempt += 1;
        if (mergeAttempt === 1) {
          return {
            status: "conflicts",
            deployment_id: "dep-acu",
            skill_id: "skill-acu",
            skill_name: "acumatica-dev",
            target_id: "proj-target",
            dry_run: false,
            merge_witness: "witness-v1",
            witness_stale: false,
            auto_merged_files: [],
            conflicts: [
              {
                path: "assets/logo.bin",
                kind: "binary",
                description: "deleted in library, modified in target",
                base_content: null,
                library_content: null,
                target_content: null,
                base_present: true,
                library_present: false,
                target_present: true,
                is_binary: true,
              },
              {
                path: "assets/icon.bin",
                kind: "binary",
                description: "modified in library, deleted in target",
                base_content: null,
                library_content: null,
                target_content: null,
                base_present: true,
                library_present: true,
                target_present: false,
                is_binary: true,
              },
            ],
          };
        }
        if (mergeAttempt === 2) {
          expect(args?.expectedWitness).toBe("witness-v1");
          return {
            status: "conflicts",
            deployment_id: "dep-acu",
            skill_id: "skill-acu",
            skill_name: "acumatica-dev",
            target_id: "proj-target",
            dry_run: false,
            merge_witness: "witness-v2",
            witness_stale: true,
            auto_merged_files: [],
            conflicts: [
              {
                path: "assets/logo.bin",
                kind: "binary",
                description: "deleted in library, modified again in target",
                base_content: null,
                library_content: null,
                target_content: null,
                base_present: true,
                library_present: false,
                target_present: true,
                is_binary: true,
              },
            ],
          };
        }
        expect(args?.expectedWitness).toBe("witness-v2");
        return {
          status: "merged",
          deployment_id: "dep-acu",
          skill_id: "skill-acu",
          skill_name: "acumatica-dev",
          target_id: "proj-target",
          dry_run: false,
          merge_witness: "witness-v2",
          state_before: "diverged",
          deployed_tree_oid: "oid-merged",
          auto_merged_files: [],
          resolved_files: ["assets/logo.bin"],
          kept_library_files: ["assets/logo.bin"],
          took_target_files: [],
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

    await act(async () => {
      findButton(node, "3-Way Merge").click();
    });

    let dialog = document.body.querySelector<HTMLElement>('[data-testid="merge-conflict-dialog"]')!;
    // Direction 1: deleted in library, binary modified in target
    expect(dialog.textContent).toContain("Delete File (Library)");
    expect(dialog.textContent).toContain("Keep Binary File (Target)");
    await act(async () => {
      findButton(dialog, "Keep Binary File (Target)").click();
    });

    // Direction 2: binary modified in library, deleted in target
    await act(async () => {
      findButton(dialog, "assets/icon.bin").click();
    });
    expect(dialog.textContent).toContain("Keep Binary File (Library)");
    expect(dialog.textContent).toContain("Delete File (Target)");
    await act(async () => {
      findButton(dialog, "Delete File (Target)").click();
    });

    // Apply #1 -> backend reports witness_stale: true with witness-v2 -> dialog stays open & resets choices!
    await act(async () => {
      findButton(dialog, "Apply Merge").click();
    });
    dialog = document.body.querySelector<HTMLElement>('[data-testid="merge-conflict-dialog"]')!;
    expect(dialog).not.toBeNull();
    expect(dialog.querySelector('[data-testid="merge-stale-witness-banner"]')).not.toBeNull();
    expect(findButton(dialog, "Apply Merge").disabled).toBe(true);

    // Re-approve with Delete File (Library) -> Apply #2 sends witness-v2 + keep_library.
    await act(async () => {
      findButton(dialog, "Delete File (Library)").click();
    });
    await act(async () => {
      findButton(dialog, "Apply Merge").click();
    });

    expect(invoke).toHaveBeenCalledWith("merge_with_target", {
      deploymentId: "dep-acu",
      resolutions: [{ path: "assets/logo.bin", strategy: "keep_library" }],
      expectedWitness: "witness-v2",
      dryRun: false,
    });
    expect(document.body.querySelector('[data-testid="merge-conflict-dialog"]')).toBeNull();
  });

  it("supports linked_workspace Adopt into Library, diverged_no_base confirmation, and Convert to Symlink refresh (AGY-W3-2, AGY-W3-1)", async () => {
    const linkedFixture: ProjectDetailDto = {
      project: {
        id: "proj-linked",
        name: "Custom Linked WS",
        path: "C:\\Users\\me\\custom-ws",
        workspace_type: "linked",
        linked_agent_name: "Custom WS",
        linked_agent_key: "custom-linked-ws",
        supports_skill_toggle: false,
        sort_order: 2,
        skill_count: 2,
        sync_health: {
          in_sync: 1,
          project_newer: 0,
          center_newer: 0,
          diverged: 0,
          project_only: 1,
        },
        created_at: 1,
        updated_at: 2,
      },
      agents: [
        {
          key: "custom-linked-ws",
          display_name: "Custom WS",
          enabled: true,
          installed: true,
          is_custom: false,
        },
      ],
      skills: [
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "untracked-ws-skill",
          dir_name: "untracked-ws-skill",
          relative_path: "untracked-ws-skill",
          path: "C:\\Users\\me\\custom-ws\\untracked-ws-skill",
          agent: "custom-linked-ws",
          agent_display_name: "Custom WS",
          in_center: false,
          center_skill_id: null,
          deployment_id: null,
          exact_sync_state: null,
          sync_status: "project_only",
        },
        {
          ...DETAIL_FIXTURE.skills[1],
          name: "clean-ws-copy",
          dir_name: "clean-ws-copy",
          relative_path: "clean-ws-copy",
          path: "C:\\Users\\me\\custom-ws\\clean-ws-copy",
          agent: "custom-linked-ws",
          agent_display_name: "Custom WS",
          deployment_id: "dep-insync-ws",
          exact_sync_state: "in_sync",
          can_convert_to_symlink: true,
          sync_status: "in_sync",
        },
      ],
      overlaps: [],
      name_collisions: [],
    };

    const onInboxOpen = vi.fn();
    const unsub = onOpenSyncInbox(onInboxOpen);

    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_project_detail") return linkedFixture;
      if (cmd === "get_settings") return null;
      if (cmd === "list_deployment_targets") {
        return [
          {
            id: "linked:proj-linked",
            kind: "linked_workspace",
            agent_key: "custom-linked-ws",
            instance_key: null,
            project_id: "proj-linked",
            display_name: "Custom Linked WS",
            skills_dir: "C:\\Users\\me\\custom-ws",
            disabled_dir: null,
            recursive_scan: false,
            sync_mode_override: null,
            auto_link_identical: false,
            discovery_source: "project",
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 2,
          },
        ];
      }
      if (cmd === "scan_deployment_target") return { complete: true, skipped_offline: false };
      if (cmd === "convert_copy_to_symlink") return { ok: true, changed: true, mode: "symlink" };
      return {};
    });

    const node = mount(
      <MemoryRouter initialEntries={["/project/proj-linked"]}>
        <Routes>
          <Route path="/project/:id" element={<ProjectDetail />} />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    // Adopt scans linked_workspace target without filtering kind="project_dir"!
    await act(async () => {
      findButton(node, "Adopt into Library").click();
    });
    expect(invoke).toHaveBeenCalledWith("list_deployment_targets", {
      kind: null,
      includeHidden: true,
    });
    expect(invoke).toHaveBeenCalledWith("scan_deployment_target", {
      targetId: "linked:proj-linked",
    });
    expect(onInboxOpen).toHaveBeenCalledWith({ targetId: "linked:proj-linked" });

    // Convert to Symlink refreshes managedSkills as well as projects (AGY-W3-1).
    refreshManagedSkills.mockClear();
    await act(async () => {
      findButton(node, "Convert to Symlink").click();
    });
    expect(invoke).toHaveBeenCalledWith("convert_copy_to_symlink", {
      deploymentId: "dep-insync-ws",
      dryRun: false,
    });
    expect(refreshManagedSkills).toHaveBeenCalled();

    unsub();
  });

  it("never falls back to legacy writers for tracked deployments with null exact_sync_state in either batch direction (M1)", async () => {
    const m1Fixture: ProjectDetailDto = {
      ...DETAIL_FIXTURE,
      skills: [
        // (a1) Tracked deployment with null exact_sync_state + legacy center_newer (must NEVER hit legacy writer!)
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "null-state-center-newer",
          dir_name: "null-state-center-newer",
          relative_path: "null-state-center-newer",
          path: "C:\\Users\\me\\repo\\.claude\\skills\\null-state-center-newer",
          enabled: true,
          sync_status: "center_newer",
          deployment_id: "dep-null-state",
          exact_sync_state: null,
        },
        // (a2) Tracked deployment with null exact_sync_state + legacy project_newer (must NEVER hit legacy writer!)
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "null-state-proj-newer",
          dir_name: "null-state-proj-newer",
          relative_path: "null-state-proj-newer",
          path: "C:\\Users\\me\\repo\\.claude\\skills\\null-state-proj-newer",
          enabled: true,
          sync_status: "project_newer",
          deployment_id: "dep-null-proj-newer",
          exact_sync_state: null,
        },
        // (b1) Eligible tracked library_ahead deployment
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "tracked-ahead",
          dir_name: "tracked-ahead",
          relative_path: "tracked-ahead",
          path: "C:\\Users\\me\\repo\\.claude\\skills\\tracked-ahead",
          enabled: true,
          sync_status: "center_newer",
          deployment_id: "dep-lib-ahead",
          exact_sync_state: "library_ahead",
        },
        // (b2) Eligible tracked target_edited deployment
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "tracked-edited",
          dir_name: "tracked-edited",
          relative_path: "tracked-edited",
          path: "C:\\Users\\me\\repo\\.claude\\skills\\tracked-edited",
          enabled: true,
          sync_status: "project_newer",
          deployment_id: "dep-target-edited",
          exact_sync_state: "target_edited",
        },
        // (c1) Genuinely untracked center_newer variant (deployment_id: null)
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "untracked-center-newer",
          dir_name: "untracked-center-newer",
          relative_path: "untracked-center-newer",
          path: "C:\\Users\\me\\repo\\.claude\\skills\\untracked-center-newer",
          enabled: true,
          in_center: true,
          center_skill_id: "skill-untracked-1",
          sync_status: "center_newer",
          deployment_id: null,
          exact_sync_state: null,
        },
        // (c2) Genuinely untracked project_newer variant (deployment_id: null)
        {
          ...DETAIL_FIXTURE.skills[0],
          name: "untracked-proj-newer",
          dir_name: "untracked-proj-newer",
          relative_path: "untracked-proj-newer",
          path: "C:\\Users\\me\\repo\\.claude\\skills\\untracked-proj-newer",
          enabled: true,
          in_center: true,
          center_skill_id: "skill-untracked-2",
          sync_status: "project_newer",
          deployment_id: null,
          exact_sync_state: null,
        },
      ],
      overlaps: [],
      name_collisions: [],
    };

    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_project_detail") return m1Fixture;
      if (cmd === "get_settings") return null;
      if (cmd === "push_to_target" || cmd === "pull_from_target") return { ok: true, changed: true };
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

    // Enter multi-select and select all skills.
    invoke.mockClear();
    await act(async () => {
      findButton(node, "project.selectMode").click();
    });
    await act(async () => {
      findButton(node, "project.selectAll").click();
    });

    // 1. Batch Update Project (Library -> Project)
    await act(async () => {
      findButton(node, "project.batchUpdateProject").click();
    });
    expect(invoke).toHaveBeenCalledWith("push_to_target", {
      deploymentId: "dep-lib-ahead",
      force: false,
      dryRun: false,
    });
    expect(invoke).toHaveBeenCalledWith("update_project_skill_from_center", {
      projectId: "proj-1",
      skillRelativePath: "untracked-center-newer",
      agent: "freehand",
    });
    expect(invoke).not.toHaveBeenCalledWith(
      "update_project_skill_from_center",
      expect.objectContaining({ skillRelativePath: "null-state-center-newer" })
    );
    expect(invoke).not.toHaveBeenCalledWith(
      "update_project_skill_from_center",
      expect.objectContaining({ skillRelativePath: "null-state-proj-newer" })
    );
    expect(invoke).not.toHaveBeenCalledWith(
      "push_to_target",
      expect.objectContaining({ deploymentId: "dep-null-state" })
    );

    // 2. Batch Update Center (Project -> Library)
    invoke.mockClear();
    await act(async () => {
      findButton(node, "project.batchUpdateCenter").click();
    });
    expect(invoke).toHaveBeenCalledWith("pull_from_target", {
      deploymentId: "dep-target-edited",
      force: false,
      dryRun: false,
    });
    expect(invoke).toHaveBeenCalledWith("update_project_skill_to_center", {
      projectId: "proj-1",
      skillRelativePath: "untracked-proj-newer",
      agent: "freehand",
    });
    expect(invoke).not.toHaveBeenCalledWith(
      "update_project_skill_to_center",
      expect.objectContaining({ skillRelativePath: "null-state-proj-newer" })
    );
    expect(invoke).not.toHaveBeenCalledWith(
      "update_project_skill_to_center",
      expect.objectContaining({ skillRelativePath: "null-state-center-newer" })
    );
    expect(invoke).not.toHaveBeenCalledWith(
      "pull_from_target",
      expect.objectContaining({ deploymentId: "dep-null-proj-newer" })
    );
  });

  it("renders project target selector pills and TargetPresetBindingsBar for multi-target projects", async () => {
    const projectTargets = [
      {
        id: "project:proj-1:.claude/skills",
        kind: "project_dir",
        agent_key: "claude_code",
        instance_key: ".claude/skills",
        project_id: "proj-1",
        display_name: "C557711 (.claude/skills)",
        skills_dir: "C:\\Users\\me\\acumatica\\C557711DataService\\.claude\\skills",
        disabled_dir: null,
        recursive_scan: false,
        sync_mode_override: null,
        auto_link_identical: false,
        discovery_source: "project",
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 2,
      },
      {
        id: "project:proj-1:.freehand/skills",
        kind: "project_dir",
        agent_key: "freehand",
        instance_key: ".freehand/skills",
        project_id: "proj-1",
        display_name: "C557711 (.freehand/skills)",
        skills_dir: "C:\\Users\\me\\acumatica\\C557711DataService\\.freehand\\skills",
        disabled_dir: null,
        recursive_scan: false,
        sync_mode_override: null,
        auto_link_identical: false,
        discovery_source: "project",
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 2,
      },
    ];

    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_project_detail") return DETAIL_FIXTURE;
      if (cmd === "list_deployment_targets") return projectTargets;
      if (cmd === "get_target_preset_drift") {
        return {
          target_id: String(args?.targetId ?? ""),
          target_display_name: String(args?.targetId ?? ""),
          target_kind: "project_dir",
          target_enabled: true,
          reachability: "online",
          bound_presets: [],
          desired_count: 0,
          in_sync_count: 0,
          missing_count: 0,
          blocked_disabled_count: 0,
          blocked_foreign_count: 0,
          excluded_present_count: 0,
          excluded_absent_count: 0,
          ad_hoc_extra_count: 0,
          is_drifted: false,
          items: [],
        };
      }
      return null;
    });

    const node = mount(
      <MemoryRouter initialEntries={["/project/proj-1"]}>
        <Routes>
          <Route path="/project/:id" element={<ProjectDetail />} />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(node.querySelector('[data-testid="project-target-selector"]')).not.toBeNull();
    expect(
      node.querySelector('[data-testid="target-preset-bindings-bar-project:proj-1:.claude/skills"]')
    ).not.toBeNull();

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="project-target-pill-project:proj-1:.freehand/skills"]'
        )!
        .click();
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(
      node.querySelector('[data-testid="target-preset-bindings-bar-project:proj-1:.freehand/skills"]')
    ).not.toBeNull();

    // Legacy PresetBar is omitted when registered project targets exist (CODEX-W9-W3-9)
    expect(node.textContent).not.toContain("sidebar.presets");
    cleanup();

    // Deep-link ?target= selects the requested project target directory automatically (CODEX-W9-W3-15)
    const deepLinked = mount(
      <MemoryRouter
        initialEntries={[
          "/project/proj-1?target=project%3Aproj-1%3A.freehand%2Fskills",
        ]}
      >
        <Routes>
          <Route path="/project/:id" element={<ProjectDetail />} />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(
      deepLinked.querySelector(
        '[data-testid="target-preset-bindings-bar-project:proj-1:.freehand/skills"]'
      )
    ).not.toBeNull();
  });
});
