// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ManagedSkill } from "../lib/tauri";
import type { LocalChangeMarker } from "../lib/localChangesApi";
import type { EvaluationSummary } from "../lib/evaluationApi";
import type { WatchedMarker } from "../lib/watchedUpstreamsApi";
import type { HermesUsageSummary } from "../lib/curationApi";
import type { SkillViewMode } from "../hooks/useSkillViewMode";
import { cleanup, mount } from "../test-utils/mount";
import { MySkills } from "./MySkills";

const fixture = vi.hoisted(() => ({
  skills: [] as ManagedSkill[],
  markers: {} as Record<string, LocalChangeMarker>,
  watchedMarkers: {} as Record<string, WatchedMarker>,
  evaluationSummaries: {} as Record<string, EvaluationSummary>,
  hermesUsageSignals: {} as Record<string, HermesUsageSummary>,
  viewMode: "list" as SkillViewMode,
  grouped: false,
  presets: [
    {
      id: "preset",
      name: "Fixture",
      description: null,
      icon: null,
      sort_order: 0,
      skill_count: 0,
      created_at: 0,
      updated_at: 0,
    },
  ] as import("../lib/tauri").Preset[],
  viewedPresetId: "preset" as string | null,
  detailSkillId: null as string | null,
}));
// Commands the view sends through the api wrappers that are not mocked below,
// and the detail sheet a card opens.
const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  openDetail: vi.fn(),
  refreshProjects: vi.fn(),
  refreshManagedSkills: vi.fn(),
  setViewedPresetId: vi.fn(),
  toastError: vi.fn(),
  toastSuccess: vi.fn(),
  toastInfo: vi.fn(),
  toastWarning: vi.fn(),
  lastDetailPanelProps: null as Record<string, unknown> | null,
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("sonner", () => ({
  toast: {
    error: mocks.toastError,
    success: mocks.toastSuccess,
    info: mocks.toastInfo,
    warning: mocks.toastWarning,
  },
}));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, options?: Record<string, unknown>) =>
      key + (options ? JSON.stringify(options) : ""),
  }),
}));
vi.mock("react-router-dom", () => ({ useNavigate: () => vi.fn() }));
vi.mock("../context/AppContext", () => {
  const context = {
    tools: [],
    projects: [],
    detailSkillId: null,
    evaluationSummaries: {},
    refreshPresets: vi.fn(),
    refreshManagedSkills: mocks.refreshManagedSkills,
    refreshTools: vi.fn(),
    refreshProjects: mocks.refreshProjects,
    setViewedPresetId: mocks.setViewedPresetId,
    openSkillDetailById: mocks.openDetail,
    closeSkillDetail: vi.fn(),
  };
  const getContext = () => {
    const viewedPreset =
      fixture.presets.find((p) => p.id === fixture.viewedPresetId) ?? null;
    return {
      ...context,
      presets: fixture.presets,
      viewedPreset,
      activePreset: null,
      detailSkillId: fixture.detailSkillId,
      managedSkills: fixture.skills,
      evaluationSummaries: fixture.evaluationSummaries,
      hermesUsageSignals: fixture.hermesUsageSignals,
    };
  };
  return { useApp: getContext, useOptionalApp: getContext };
});
vi.mock("../hooks/useSkillViewMode", async () => {
  const { useState } = await import("react");
  return {
    useSkillViewMode: () => {
      const [view, setView] = useState(fixture.viewMode);
      const [grouped, setGrouped] = useState(fixture.grouped);
      return [view, setView, grouped, setGrouped];
    },
  };
});
vi.mock("../hooks/useLocalChangeMarkers", () => ({
  useLocalChangeMarkers: () => fixture.markers,
}));
vi.mock("../hooks/useWatchedUpstreamMarkers", () => ({
  useWatchedUpstreamMarkers: () => fixture.watchedMarkers,
}));
// The card's more-actions menu renders every action these hooks return.
vi.mock("../hooks/useEvaluateCardAction", () => ({
  useEvaluateCardAction: () => () => ({ key: "evaluate", label: "evaluate", icon: null, onSelect: vi.fn() }),
}));
vi.mock("../hooks/useForkCardAction", () => ({
  useForkCardAction: () => ({
    forkAction: () => ({ key: "fork", label: "fork", icon: null, onSelect: vi.fn() }),
    dialog: null,
  }),
}));
vi.mock("../components/SkillDetailPanel", () => ({
  SkillDetailPanel: (props: Record<string, unknown>) => {
    mocks.lastDetailPanelProps = props;
    return null;
  },
}));
vi.mock("../components/OrphanedFoldersNotice", () => ({ OrphanedFoldersNotice: () => null }));
vi.mock("../lib/tauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("../lib/tauri")>(),
  getPresetSkillOrder: vi.fn(async () => []),
  gitBackupPendingConflicts: vi.fn(async () => []),
  getAllTags: vi.fn(async () => ["design", "docs"]),
  getSettings: vi.fn(async () => null),
  gitBackupStatus: vi.fn(async () => null),
}));

function skill(
  name: string,
  repo: string,
  tags: string[],
  sourceType = "git",
  enabled = true,
): ManagedSkill {
  return {
    id: name,
    name,
    description: null,
    source_type: sourceType,
    source_ref: "https://github.com/example/" + repo,
    source_ref_resolved: null,
    source_subpath: null,
    source_branch: null,
    source_revision: "installed",
    remote_revision: "installed",
    update_status: "up_to_date",
    last_checked_at: null,
    last_check_error: null,
    central_path: "/fixture/" + name,
    enabled: true,
    created_at: 0,
    updated_at: 0,
    status: "ok",
    targets: [],
    preset_ids: enabled ? ["preset"] : [],
    tags,
    pack_key: `repo:github.com/example/${repo}`,
    pack_label: `example/${repo}`,
    pack_kind: "repo",
    curation_note: null,
    in_any_preset: false,
  };
}

function changed(...ids: string[]): Record<string, LocalChangeMarker> {
  return Object.fromEntries(ids.map((id) => [
    id,
    { skill_id: id, state: "changed", change_count: 1 },
  ]));
}

beforeEach(() => {
  vi.clearAllMocks();
  mocks.invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "get_settings" || cmd === "git_backup_status") return null;
    return [];
  });
  fixture.viewMode = "list";
  fixture.grouped = false;
  fixture.watchedMarkers = {};
  fixture.evaluationSummaries = {};
  fixture.hermesUsageSignals = {};
  fixture.presets = [
    {
      id: "preset",
      name: "Fixture",
      description: null,
      icon: null,
      sort_order: 0,
      skill_count: 0,
      created_at: 0,
      updated_at: 0,
    },
  ];
  fixture.viewedPresetId = "preset";
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

async function render() {
  let node!: HTMLDivElement;
  await act(async () => { node = mount(<MySkills />); });
  return node;
}

function button(node: HTMLElement, text: string): HTMLButtonElement {
  const found = [...node.querySelectorAll<HTMLButtonElement>("button")]
    .find((candidate) => candidate.textContent?.trim() === text);
  expect(found, "button " + text).toBeDefined();
  return found!;
}

async function click(target: HTMLElement) {
  await act(async () => target.click());
}

function expectSkills(node: HTMLElement, names: string[]) {
  for (const { name } of fixture.skills) {
    expect(node.textContent?.includes(name), name).toBe(names.includes(name));
  }
}

describe("MySkills upstream filters with the fork's Edited filter", () => {
  beforeEach(() => {
    fixture.skills = [
      skill("cedar", "repo-a", ["design"]),
      skill("birch", "repo-a", ["design"]),
      skill("willow", "repo-b", ["design"]),
      skill("maple", "repo-a", ["docs"], "git", false),
      skill("spruce", "repo-a", ["design"], "skillssh"),
    ];
    fixture.markers = changed("cedar", "willow", "maple", "spruce");
  });

  it("combines Edited with channel, tag and source filters without hiding other source choices", async () => {
    const node = await render();
    await click(node.querySelector<HTMLButtonElement>('[data-testid="edited-filter-pill"]')!);
    await click(node.querySelector<HTMLButtonElement>('[data-testid="faceted-tag-pill-design"]')!);
    await click(button(node, "mySkills.sourceFilter.git"));
    expectSkills(node, ["cedar", "willow"]);

    await click(button(node, "mySkills.sourcePicker.label"));
    await click(node.querySelector<HTMLButtonElement>('button[title="example/repo-a"]')!);
    expect(node.querySelector('button[title="example/repo-b"]')).not.toBeNull();
    await click(button(node, "mySkills.sourcePicker.label (1)"));
    expectSkills(node, ["cedar"]);
  }, 15_000);

  it("refreshes the filtered rows when only local markers change and clears an empty Edited filter", async () => {
    const node = await render();
    await click(node.querySelector<HTMLButtonElement>('[data-testid="edited-filter-pill"]')!);
    fixture.markers = changed("birch");
    await render();
    expectSkills(node, ["birch"]);

    fixture.markers = {};
    await render();
    expectSkills(node, []);
    expect(node.querySelector('[data-testid="edited-filter-pill"]')?.getAttribute("aria-pressed")).toBe("true");
    await click(button(node, "mySkills.clearFilters"));
    expectSkills(node, fixture.skills.map(({ name }) => name));
    expect(node.querySelector('[data-testid="edited-filter-pill"]')).toBeNull();
  });

  it("combines Edited with preset status and normalized search", async () => {
    const node = await render();
    await click(node.querySelector<HTMLButtonElement>('[data-testid="edited-filter-pill"]')!);
    await click(button(node, "mySkills.filters.available"));
    expectSkills(node, ["maple"]);
    await click(button(node, "mySkills.filters.enabled"));
    expectSkills(node, ["cedar", "willow", "spruce"]);

    const input = node.querySelector<HTMLInputElement>('input[type="text"]')!;
    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      setValue.call(input, " CEDAR ");
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expectSkills(node, ["cedar"]);
  });

  it("discloses selections hidden when the Edited markers change", async () => {
    const node = await render();
    await click(node.querySelector<HTMLButtonElement>('[data-testid="edited-filter-pill"]')!);
    await click(button(node, "mySkills.selectMode"));
    await click(button(node, "mySkills.selectAll"));
    fixture.markers = changed("birch");
    await render();

    expectSkills(node, ["birch"]);
    expect(node.textContent).toContain('mySkills.selectedCount{"count":4}');
    expect(node.textContent).toContain('mySkills.notShownCount{"count":4}');
  });
});

// Upstream 4c9a182 (#609): the drag handle, not the card, carries the
// sortable button role, so the buttons inside a card stay reachable.
describe.each(["grid", "list"] as const)("MySkills %s accessibility", (mode) => {
  beforeEach(() => {
    fixture.skills = ["alpha", "beta"].map((id) => ({
      id, name: id, description: id, source_type: "git", source_ref: "https://example.com/skills",
      source_ref_resolved: null, source_subpath: null, source_branch: null,
      source_revision: null, remote_revision: null, update_status: "update_available",
      last_checked_at: null, last_check_error: null, central_path: `/fixture/${id}`,
      enabled: true, created_at: 0, updated_at: 0, status: "ok", targets: [],
      preset_ids: ["preset"], tags: [],
      pack_key: "repo:example.com/skills", pack_label: "skills", pack_kind: "repo",
      curation_note: null, in_any_preset: true,
    }));
    fixture.markers = {};
    fixture.viewMode = mode;
  });

  async function pressKey(element: HTMLElement, code: string) {
    await act(async () => {
      element.dispatchEvent(new KeyboardEvent("keydown", { key: code === "Space" ? " " : code, code, bubbles: true }));
      await new Promise((resolve) => setTimeout(resolve, 30));
    });
  }

  it("keeps update and more buttons outside the sortable button role", async () => {
    const node = await render();
    const handles = node.querySelectorAll<HTMLElement>('[title="mySkills.dragToReorder"]');
    expect(handles).toHaveLength(2);
    for (const handle of handles) {
      expect(handle.getAttribute("role")).toBe("button");
      expect(handle.tabIndex).toBe(0);
      expect(handle.getAttribute("aria-describedby")).toBeTruthy();
    }
    const more = node.querySelector<HTMLElement>('[aria-label="mySkills.moreActions"]')!;
    const card = more.closest(".app-panel")!;
    expect(card.querySelectorAll("button").length).toBeGreaterThanOrEqual(3);
    for (const button of card.querySelectorAll("button")) {
      expect(button.parentElement?.closest('[role="button"]')).toBeNull();
    }
    await click(handles[0]);
    expect(mocks.openDetail).not.toHaveBeenCalled();
  });

  it("does not send writes or remove a skill when deletion is declined", async () => {
    const node = await render();
    await click(node.querySelector<HTMLElement>('[aria-label="mySkills.moreActions"]')!);
    await click(button(node, "common.delete"));
    expect(node.textContent).toContain("mySkills.deleteConfirm");
    mocks.invoke.mockClear();
    await click(button(node, "common.cancel"));
    expect(node.textContent).not.toContain("mySkills.deleteConfirm");
    expect(mocks.invoke).not.toHaveBeenCalled();
    expect(node.querySelectorAll('[aria-label="mySkills.moreActions"]')).toHaveLength(2);
    expect(mocks.openDetail).not.toHaveBeenCalled();
  });

  it("sorts with Space, ArrowDown, Space from the focused handle", async () => {
    const node = await render();
    const handles = node.querySelectorAll<HTMLElement>('[title="mySkills.dragToReorder"]');
    const wrappers = Array.from(handles, (h) => h.closest(".app-panel")!.parentElement!);
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      const index = wrappers.indexOf(this);
      return { x: 0, y: Math.max(index, 0) * 100, top: Math.max(index, 0) * 100,
        left: 0, right: 200, bottom: (Math.max(index, 0) + 1) * 100, width: 200, height: 100,
        toJSON: () => ({}) };
    });
    handles[0].focus();
    await pressKey(handles[0], "Space");
    expect(handles[0].getAttribute("aria-pressed")).toBe("true");
    await pressKey(handles[0], "ArrowDown");
    await pressKey(handles[0], "Space");
    expect(mocks.invoke).toHaveBeenCalledWith("reorder_preset_skills", { presetId: "preset", skillIds: ["beta", "alpha"] });
    expect(mocks.openDetail).not.toHaveBeenCalled();
  });
});

describe("MySkills unified deployment Deployed/Dormant & scope filtering (F7)", () => {
  beforeEach(() => {
    fixture.markers = {};
    fixture.viewMode = "list";
    fixture.skills = [
      {
        ...skill("alpha-global", "repo-a", []),
        deployments: [
          {
            id: "d-global",
            target_id: "global:claude_code",
            target_kind: "global_agent",
            agent_key: "claude_code",
            instance_key: null,
            display_name: "Claude Code",
            project_id: null,
            project_name: null,
            relative_path: "alpha-global",
            target_path: "/home/.claude/skills/alpha-global",
            mode: "symlink",
            enabled: true,
            status: "ok",
            synced_at: 100,
          },
        ],
      },
      {
        ...skill("beta-profile", "repo-a", []),
        deployments: [
          {
            id: "d-profile",
            target_id: "instance:hermes:profile:acumatica-dev",
            target_kind: "agent_instance",
            agent_key: "hermes",
            instance_key: "profile:acumatica-dev",
            display_name: "Hermes (acumatica-dev)",
            project_id: null,
            project_name: null,
            relative_path: "productivity/beta-profile",
            target_path: "/hermes/profiles/acumatica-dev/skills/productivity/beta-profile",
            mode: "copy",
            enabled: true,
            status: "ok",
            synced_at: 100,
          },
        ],
      },
      {
        ...skill("gamma-project", "repo-a", []),
        deployments: [
          {
            id: "d-project",
            target_id: "project:p-acu:.freehand/skills",
            target_kind: "project_dir",
            agent_key: "freehand",
            instance_key: null,
            display_name: "C557711DataService (.freehand/skills)",
            project_id: "p-acu",
            project_name: "C557711DataService",
            relative_path: "gamma-project",
            target_path: "/work/C557711DataService/.freehand/skills/gamma-project",
            mode: "symlink",
            enabled: true,
            status: "ok",
            synced_at: 100,
          },
        ],
      },
      {
        ...skill("delta-disabled", "repo-a", []),
        deployments: [
          {
            id: "d-proj-disabled",
            target_id: "project:p-acu:.freehand/skills",
            target_kind: "project_dir",
            agent_key: "freehand",
            instance_key: null,
            display_name: "C557711DataService (.freehand/skills)",
            project_id: "p-acu",
            project_name: "C557711DataService",
            relative_path: "delta-disabled",
            target_path: "/work/C557711DataService/.freehand/skills-disabled/delta-disabled",
            mode: "symlink",
            enabled: false,
            status: "ok",
            synced_at: 100,
          },
        ],
      },
      {
        ...skill("omega-dormant", "repo-a", []),
        deployments: [],
      },
    ];
  });

  it("counts and filters project-only and profile-only skills as Deployed, never Dormant", async () => {
    const node = await render();

    expect(node.querySelector('[data-testid="deployment-count-deployed"]')?.textContent).toBe("3");
    expect(node.querySelector('[data-testid="deployment-count-dormant"]')?.textContent).toBe("2");
    expect(node.querySelector('[data-testid="deployment-count-global"]')?.textContent).toBe("1");
    expect(node.querySelector('[data-testid="deployment-count-instance"]')?.textContent).toBe("1");
    expect(node.querySelector('[data-testid="deployment-count-project"]')?.textContent).toBe("1");

    // Deployed filter includes global-only, profile-only, and project-only skills.
    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-deployed"]')!);
    expectSkills(node, ["alpha-global", "beta-profile", "gamma-project"]);

    // Dormant filter shows only skills with zero active deployments.
    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-dormant"]')!);
    expectSkills(node, ["delta-disabled", "omega-dormant"]);

    // Scope pills isolate Global, Profiles, and Projects individually.
    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-project"]')!);
    expectSkills(node, ["gamma-project"]);

    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-instance"]')!);
    expectSkills(node, ["beta-profile"]);

    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-global"]')!);
    expectSkills(node, ["alpha-global"]);

    // Clicking the active pill again clears the filter back to all skills.
    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-global"]')!);
    expectSkills(node, fixture.skills.map((s) => s.name));
  });

  it("displays non-global Profile and Project scope badges on cards and rows", async () => {
    fixture.viewMode = "grid";
    const node = await render();

    const instanceBadges = [...node.querySelectorAll('[data-testid="skill-instance-scope-badge"]')];
    expect(instanceBadges.map((el) => el.textContent)).toContain("Hermes · acumatica-dev");

    const projectBadges = [...node.querySelectorAll('[data-testid="skill-project-scope-badge"]')];
    expect(projectBadges.map((el) => el.textContent)).toContain("C557711DataService");
  });

  it("counts an enabled deployment under a paused target as Dormant and excludes it from Deployed and Profiles filters", async () => {
    fixture.skills = [
      ...fixture.skills,
      {
        ...skill("zeta-paused-profile", "repo-a", []),
        deployments: [
          {
            id: "d-paused",
            target_id: "instance:hermes:profile:paused-one",
            target_kind: "agent_instance",
            agent_key: "hermes",
            instance_key: "profile:paused-one",
            display_name: "Hermes (paused-one)",
            project_id: null,
            project_name: null,
            relative_path: "zeta-paused-profile",
            target_path: "/hermes/profiles/paused-one/skills/zeta-paused-profile",
            mode: "copy",
            enabled: true,
            target_enabled: false,
            effectively_enabled: false,
            status: "ok",
            synced_at: 100,
          },
        ],
      },
    ];

    const node = await render();
    expect(node.querySelector('[data-testid="deployment-count-deployed"]')?.textContent).toBe("3");
    expect(node.querySelector('[data-testid="deployment-count-dormant"]')?.textContent).toBe("3");
    expect(node.querySelector('[data-testid="deployment-count-instance"]')?.textContent).toBe("1");

    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-deployed"]')!);
    expectSkills(node, ["alpha-global", "beta-profile", "gamma-project"]);

    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-instance"]')!);
    expectSkills(node, ["beta-profile"]);

    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-dormant"]')!);
    expectSkills(node, ["delta-disabled", "omega-dormant", "zeta-paused-profile"]);

    // SkillDetailPanel must wire onProjectsChanged to refreshProjects (AGY-W3-4).
    expect(mocks.lastDetailPanelProps?.onProjectsChanged).toBe(mocks.refreshProjects);
  });

  it("supports Shared (~/.agents/skills) scope filter pill and scope badge", async () => {
    fixture.skills = [
      ...fixture.skills,
      {
        ...skill("sigma-shared", "repo-a", []),
        deployments: [
          {
            id: "d-shared",
            target_id: "shared:user_agents",
            target_kind: "shared_dir",
            agent_key: "agents_shared",
            instance_key: null,
            display_name: "Shared (~/.agents/skills)",
            project_id: null,
            project_name: null,
            relative_path: "sigma-shared",
            target_path: "/home/.agents/skills/sigma-shared",
            mode: "symlink",
            enabled: true,
            status: "ok",
            synced_at: 100,
          },
        ],
      },
    ];
    fixture.viewMode = "grid";

    const node = await render();
    expect(node.querySelector('[data-testid="deployment-count-shared"]')?.textContent).toBe("1");
    expect(node.querySelectorAll('[data-testid="skill-shared-scope-badge"]')).toHaveLength(1);

    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-shared"]')!);
    expectSkills(node, ["sigma-shared"]);
  });

  it("exposes multi-select Undeploy from Target in My Skills and removes selected skills from one instance while leaving sibling instances intact (CODEX-W8-W3-10)", async () => {
    const targetAlpha = {
      id: "instance:hermes:profile:acumatica-dev",
      kind: "agent_instance",
      agent_key: "hermes",
      instance_key: "profile:acumatica-dev",
      project_id: null,
      display_name: "Hermes (acumatica-dev)",
      skills_dir: "/hermes/profiles/acumatica-dev/skills",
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
    const targetSibling = {
      ...targetAlpha,
      id: "instance:hermes:profile:sibling",
      instance_key: "profile:sibling",
      display_name: "Hermes (sibling)",
      skills_dir: "/hermes/profiles/sibling/skills",
    };

    mocks.invoke.mockImplementation(async (cmd: string, args?: { skillId?: string; targetId?: string }) => {
      if (cmd === "get_settings" || cmd === "git_backup_status") return null;
      if (cmd === "list_deployment_targets") return [targetAlpha, targetSibling];
      if (cmd === "list_target_deploy_descriptors") return [];
      if (cmd === "undeploy_skill_from_target") {
        return {
          ok: true,
          dry_run: false,
          changed: true,
          removed_from_disk: true,
          removed_db_record: true,
          skill_id: args?.skillId ?? "",
          skill_name: args?.skillId ?? "",
          target_id: args?.targetId ?? "",
          target_display_name: targetAlpha.display_name,
          target_kind: "agent_instance",
          deployment_id: "d-profile",
        };
      }
      return [];
    });

    const node = await render();
    await click(button(node, "mySkills.selectMode"));
    await click(button(node, "mySkills.selectAll"));

    const undeployToolbarBtn = [...node.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("deployments.picker.undeployFromTarget")
    )!;
    expect(undeployToolbarBtn).toBeDefined();
    await click(undeployToolbarBtn);

    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
    expect(dialog).not.toBeNull();
    expect(
      dialog.querySelector('[data-testid="batch-mode-undeploy"]')?.getAttribute("aria-selected")
    ).toBe("true");

    const submitBtn = dialog.querySelector<HTMLButtonElement>(
      '[data-testid="batch-target-submit-btn"]'
    )!;
    await click(submitBtn);

    const undeployCalls = mocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "undeploy_skill_from_target"
    );
    expect(undeployCalls).toEqual([
      [
        "undeploy_skill_from_target",
        {
          skillId: "beta-profile",
          targetId: targetAlpha.id,
          discardUnpushedCopyEdits: false,
          dryRun: false,
        },
      ],
    ]);
    expect(undeployCalls.some(([, args]) => args.targetId === targetSibling.id)).toBe(false);
    expect(mocks.refreshManagedSkills).toHaveBeenCalledTimes(1);
  }, 15_000);
});

describe("MySkills preset composition direct vs inherited membership (W3-A)", () => {
  beforeEach(() => {
    fixture.markers = {};
    fixture.viewMode = "grid";
    fixture.presets = [
      {
        id: "preset-app",
        name: "App Dev",
        description: null,
        icon: null,
        sort_order: 0,
        skill_count: 2,
        direct_skill_count: 2,
        effective_skill_count: 3,
        included_preset_ids: ["preset-cipher"],
        included_by_preset_ids: [],
        bound_target_count: 0,
        created_at: 0,
        updated_at: 0,
      },
      {
        id: "preset-cipher",
        name: "Cipher",
        description: null,
        icon: null,
        sort_order: 1,
        skill_count: 0,
        direct_skill_count: 0,
        effective_skill_count: 2,
        included_preset_ids: ["preset-core"],
        included_by_preset_ids: ["preset-app"],
        bound_target_count: 0,
        created_at: 0,
        updated_at: 0,
      },
      {
        id: "preset-core",
        name: "Persona Core",
        description: null,
        icon: null,
        sort_order: 2,
        skill_count: 2,
        direct_skill_count: 2,
        effective_skill_count: 2,
        included_preset_ids: [],
        included_by_preset_ids: ["preset-cipher"],
        bound_target_count: 0,
        created_at: 0,
        updated_at: 0,
      },
    ];
    fixture.viewedPresetId = "preset-app";
    fixture.skills = [
      { ...skill("direct-only", "repo-a", []), preset_ids: ["preset-app"] },
      { ...skill("direct-and-inherited", "repo-a", []), preset_ids: ["preset-app", "preset-core"] },
      { ...skill("inherited-only", "repo-a", []), preset_ids: ["preset-core"] },
      { ...skill("not-in-preset", "repo-a", []), preset_ids: [] },
    ];

    mocks.invoke.mockImplementation(async (cmd: string, args?: { presetId?: string }) => {
      if (cmd === "get_settings" || cmd === "git_backup_status") return null;
      if (cmd === "get_preset_composition" && args?.presetId === "preset-app") {
        return {
          preset_id: "preset-app",
          preset_name: "App Dev",
          direct_skill_ids: ["direct-only", "direct-and-inherited"],
          effective_skill_ids: ["direct-only", "direct-and-inherited", "inherited-only"],
          inherited_skills: [
            {
              skill_id: "direct-and-inherited",
              direct: true,
              via_chains: [[{ id: "preset-cipher", name: "Cipher" }, { id: "preset-core", name: "Persona Core" }]],
            },
            {
              skill_id: "inherited-only",
              direct: false,
              via_chains: [[{ id: "preset-cipher", name: "Cipher" }, { id: "preset-core", name: "Persona Core" }]],
            },
          ],
          supplying_preset_ids_by_skill: {
            "direct-only": ["preset-app"],
            "direct-and-inherited": ["preset-app", "preset-core"],
            "inherited-only": ["preset-core"],
          },
          included_presets: [{ id: "preset-cipher", name: "Cipher" }],
          included_by_presets: [],
          bound_targets: [],
        };
      }
      return [];
    });
  });

  it("shows via <preset> and + via <preset> badges with multi-hop chain tooltips, jumps on click, filters All/Direct/Inherited, and protects inherited-only skills from direct toggle/batch removal", async () => {
    const node = await render();

    // Filter to All Effective (3 skills: direct-only, direct-and-inherited, inherited-only).
    await click(node.querySelector<HTMLButtonElement>('[data-testid="composition-filter-all"]')!);
    expectSkills(node, ["direct-only", "direct-and-inherited", "inherited-only"]);

    // Filter to Direct Only (2 skills).
    await click(node.querySelector<HTMLButtonElement>('[data-testid="composition-filter-direct"]')!);
    expectSkills(node, ["direct-only", "direct-and-inherited"]);

    // Filter to Inherited Only (2 skills: direct-and-inherited + inherited-only).
    await click(node.querySelector<HTMLButtonElement>('[data-testid="composition-filter-inherited"]')!);
    expectSkills(node, ["direct-and-inherited", "inherited-only"]);

    // Multi-hop chain tooltip and click navigation on inherited-only badge.
    const inheritedBadge = node.querySelector<HTMLButtonElement>(
      '[data-testid="skill-inherited-via-inherited-only"]',
    )!;
    expect(inheritedBadge.title).toBe("Cipher → Persona Core");
    expect(inheritedBadge.textContent).toContain("presetComposition.viaPreset");
    await click(inheritedBadge);
    expect(mocks.setViewedPresetId).toHaveBeenCalledWith("preset-core");

    // Both Direct & Inherited badge shows "+ via" distinction.
    const bothBadge = node.querySelector<HTMLButtonElement>(
      '[data-testid="skill-inherited-via-direct-and-inherited"]',
    )!;
    expect(bothBadge.textContent).toContain("presetComposition.alsoViaPreset");

    // Inherited-only card toggle is disabled so users cannot directly remove it.
    const inheritedCard = inheritedBadge.closest(".app-panel")!;
    const inheritedSwitch = inheritedCard.querySelector<HTMLButtonElement>('button[role="switch"]')!;
    expect(inheritedSwitch.disabled).toBe(true);

    // Direct+inherited card toggle stays enabled so direct membership can be removed.
    const bothCard = bothBadge.closest(".app-panel")!;
    const bothSwitch = bothCard.querySelector<HTMLButtonElement>('button[role="switch"]')!;
    expect(bothSwitch.disabled).toBe(false);

    // Multi-select batch remove excludes inherited-only skills and only targets direct members.
    await click(button(node, "mySkills.selectMode"));
    await click(button(node, "mySkills.selectAll"));
    const disableBtn = [...node.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("mySkills.batchDisable")
    )!;
    expect(disableBtn.textContent).toContain('"count":1');
  });

  it("renders empty state cleanly for an empty preset (0 direct, 0 inherited) without showing library skills", async () => {
    fixture.presets = [
      {
        id: "preset-empty",
        name: "Empty",
        description: null,
        icon: null,
        sort_order: 0,
        skill_count: 0,
        direct_skill_count: 0,
        effective_skill_count: 0,
        included_preset_ids: [],
        included_by_preset_ids: [],
        bound_target_count: 0,
        created_at: 0,
        updated_at: 0,
      },
    ];
    fixture.viewedPresetId = "preset-empty";
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_settings" || cmd === "git_backup_status") return null;
      if (cmd === "get_preset_composition") {
        return {
          preset_id: "preset-empty",
          preset_name: "Empty",
          direct_skill_ids: [],
          effective_skill_ids: [],
          inherited_skills: [],
          supplying_preset_ids_by_skill: {},
          included_presets: [],
          included_by_presets: [],
          bound_targets: [],
        };
      }
      return [];
    });

    const node = await render();
    await click(node.querySelector<HTMLButtonElement>('[data-testid="composition-filter-all"]')!);
    expectSkills(node, []);
    expect(node.textContent).toContain("mySkills.noSkills");
  });

  it("never calls retired get_skill_tool_toggles when opening SkillDetailPanel and resolves deep fallback inheritance chains linearly", async () => {
    // Build a 120-preset linear chain ending in p-leaf with a skill on p-leaf
    const chainLength = 120;
    const chainPresets = Array.from({ length: chainLength }, (_, idx) => ({
      id: `p-${idx}`,
      name: `Preset ${idx}`,
      description: null,
      icon: null,
      sort_order: idx,
      skill_count: idx === chainLength - 1 ? 1 : 0,
      direct_skill_count: idx === chainLength - 1 ? 1 : 0,
      effective_skill_count: 1,
      included_preset_ids: idx < chainLength - 1 ? [`p-${idx + 1}`] : [],
      included_by_preset_ids: idx > 0 ? [`p-${idx - 1}`] : [],
      bound_target_count: 0,
      created_at: 0,
      updated_at: 0,
    }));
    fixture.presets = chainPresets;
    fixture.viewedPresetId = "p-0";
    fixture.skills = [
      { ...skill("deep-skill", "repo-a", []), preset_ids: [`p-${chainLength - 1}`] },
    ];
    fixture.detailSkillId = "deep-skill";

    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_settings" || cmd === "git_backup_status") return null;
      // Keep get_preset_composition pending so buildFallbackInheritedMap runs
      if (cmd === "get_preset_composition") return new Promise(() => {});
      return [];
    });

    const node = await render();
    // Fallback inheritance detected deep-skill across 120 hops without blowing up
    expect(
      node.querySelector('[data-testid="skill-inherited-via-deep-skill"]')
    ).not.toBeNull();
    // Retired legacy get_skill_tool_toggles is never invoked (AGY-W9-W3-7, CODEX-W9-W3-10)
    expect(
      mocks.invoke.mock.calls.filter(([cmd]) => cmd === "get_skill_tool_toggles")
    ).toHaveLength(0);
    expect(mocks.lastDetailPanelProps?.skill).toMatchObject({ id: "deep-skill" });
    expect(mocks.lastDetailPanelProps).not.toHaveProperty("toolToggles");
    expect(mocks.lastDetailPanelProps).not.toHaveProperty("onToggleTool");
    expect(mocks.lastDetailPanelProps).not.toHaveProperty("isActivePreset");
    fixture.detailSkillId = null;
  });
});

describe("MySkills Wave 3 Lane B curation workbench & sm-566 error surfaces", () => {
  const setSelect = async (select: HTMLSelectElement, value: string) => {
    await act(async () => {
      select.value = value;
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
  };

  it("distinguishes Deployed, Undeployed-in-Preset (In Preset), and truly Dormant skills across filters and badges", async () => {
    fixture.viewMode = "grid";
    fixture.viewedPresetId = null;
    fixture.skills = [
      {
        ...skill("sk-deployed", "repo-a", []),
        in_any_preset: false,
        deployments: [
          {
            id: "dep-1",
            target_id: "global:codex",
            target_kind: "global_agent",
            agent_key: "codex",
            display_name: "Codex",
            relative_path: "sk-deployed",
            target_path: "/codex/sk-deployed",
            mode: "symlink",
            enabled: true,
            status: "ok",
            synced_at: 1,
          },
        ],
      },
      {
        ...skill("sk-in-preset", "repo-a", []),
        in_any_preset: true,
        deployments: [],
      },
      {
        ...skill("sk-dormant", "repo-a", []),
        in_any_preset: false,
        deployments: [],
      },
    ];

    const node = await render();

    expect(node.querySelector('[data-testid="deployment-count-deployed"]')?.textContent).toBe("1");
    expect(
      node.querySelector('[data-testid="deployment-count-undeployed_in_preset"]')?.textContent,
    ).toBe("1");
    expect(node.querySelector('[data-testid="deployment-count-dormant"]')?.textContent).toBe("1");

    expect(node.querySelectorAll('[data-testid="skill-in-preset-badge"]')).toHaveLength(1);
    expect(node.querySelectorAll('[data-testid="skill-dormant-badge"]')).toHaveLength(1);

    await click(
      node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-undeployed_in_preset"]')!,
    );
    expectSkills(node, ["sk-in-preset"]);

    await click(node.querySelector<HTMLButtonElement>('[data-testid="deployment-filter-dormant"]')!);
    expectSkills(node, ["sk-dormant"]);
  });

  it("filters by evaluation grade (including verdict-only Ungraded and Stale), watch status, and sorts deterministically by Hermes Most Used and Dormant First", async () => {
    fixture.viewMode = "list";
    fixture.viewedPresetId = null;
    fixture.skills = [
      { ...skill("Beta", "repo-a", []), id: "id-beta", updated_at: 20, in_any_preset: false, deployments: [] },
      { ...skill("alpha", "repo-a", []), id: "id-alpha", updated_at: 30, in_any_preset: true, deployments: [] },
      {
        ...skill("Gamma", "repo-a", []),
        id: "id-gamma",
        updated_at: 10,
        in_any_preset: false,
        deployments: [
          {
            id: "dep-g",
            target_id: "global:codex",
            target_kind: "global_agent",
            agent_key: "codex",
            display_name: "Codex",
            relative_path: "Gamma",
            target_path: "/codex/Gamma",
            mode: "symlink",
            enabled: true,
            status: "ok",
            synced_at: 1,
          },
        ],
      },
      { ...skill("Delta", "repo-a", []), id: "id-delta", updated_at: 40, in_any_preset: false, deployments: [] },
    ];
    fixture.evaluationSummaries = {
      "id-alpha": {
        skill_id: "id-alpha",
        evaluation_id: "ev-a",
        grade: "A",
        score_value: 96,
        score_max: 100,
        stale: false,
        finished_at: 100,
      },
      "id-beta": {
        skill_id: "id-beta",
        evaluation_id: "ev-b",
        grade: "C",
        score_value: 72,
        score_max: 100,
        stale: true,
        finished_at: 90,
      },
      // Verdict-only evaluation with grade == null must count as Ungraded!
      "id-gamma": {
        skill_id: "id-gamma",
        evaluation_id: "ev-g",
        grade: null,
        score_value: null,
        score_max: null,
        stale: false,
        finished_at: 80,
      },
    };
    fixture.watchedMarkers = {
      "id-alpha": { skill_id: "id-alpha", watch_count: 1, moved_count: 0 },
      "id-beta": { skill_id: "id-beta", watch_count: 2, moved_count: 1 },
    };
    fixture.hermesUsageSignals = {
      "id-gamma": {
        use_count: 15,
        view_count: 20,
        last_used_at: null,
        last_used_at_ms: null,
        profile_count: 2,
        sources: ["default", "work"],
      },
      "id-beta": {
        use_count: 5,
        view_count: 8,
        last_used_at: null,
        last_used_at_ms: null,
        profile_count: 1,
        sources: ["default"],
      },
      "id-alpha": {
        use_count: 5,
        view_count: 6,
        last_used_at: null,
        last_used_at_ms: null,
        profile_count: 1,
        sources: ["default"],
      },
    };

    const node = await render();

    // Hermes usage pill rendered for skills with use_count > 0.
    expect(node.querySelector('[data-testid="skill-hermes-usage-id-gamma"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="skill-hermes-usage-id-delta"]')).toBeNull();

    const gradeSelect = node.querySelector<HTMLSelectElement>('[data-testid="eval-grade-filter"]')!;
    const watchSelect = node.querySelector<HTMLSelectElement>('[data-testid="watch-filter"]')!;
    const sortSelect = node.querySelector<HTMLSelectElement>('[data-testid="skill-sort-selector"]')!;

    await setSelect(gradeSelect, "A");
    expectSkills(node, ["alpha"]);

    // Ungraded includes both never-evaluated (Delta) AND verdict-only grade==null (Gamma).
    await setSelect(gradeSelect, "ungraded");
    expectSkills(node, ["Gamma", "Delta"]);

    await setSelect(gradeSelect, "stale");
    expectSkills(node, ["Beta"]);

    await setSelect(gradeSelect, "all");
    await setSelect(watchSelect, "watched");
    expectSkills(node, ["alpha", "Beta"]);

    await setSelect(watchSelect, "moved");
    expectSkills(node, ["Beta"]);

    await setSelect(watchSelect, "all");

    // Sort by Hermes Most Used: Gamma (15), then tie at 5 broken by lowercase name: alpha before Beta, then Delta (0).
    await setSelect(sortSelect, "hermes_used");
    const headingsAfterHermes = [...node.querySelectorAll("h3")].map((h) => h.textContent?.trim());
    expect(headingsAfterHermes).toEqual(["Gamma", "alpha", "Beta", "Delta"]);

    // Sort by Dormant First: truly dormant (Beta, Delta) -> In Preset (alpha) -> Deployed (Gamma).
    await setSelect(sortSelect, "dormant_first");
    const headingsAfterDormant = [...node.querySelectorAll("h3")].map((h) => h.textContent?.trim());
    expect(headingsAfterDormant).toEqual(["Beta", "Delta", "alpha", "Gamma"]);
  }, 15_000);

  it("groups by canonical pack_key with PackGroupHeader, selects only truly dormant skills, and opens Deploy Pack dialog", async () => {
    fixture.viewMode = "grid";
    fixture.grouped = true;
    fixture.viewedPresetId = null;
    fixture.skills = [
      {
        ...skill("p-in-preset", "repo-x", []),
        pack_key: "repo:github.com/acme/suite",
        pack_label: "acme/suite",
        pack_kind: "repo",
        in_any_preset: true,
        deployments: [],
      },
      {
        ...skill("p-dormant", "repo-x", []),
        pack_key: "repo:github.com/acme/suite",
        pack_label: "acme/suite",
        pack_kind: "repo",
        in_any_preset: false,
        deployments: [],
      },
    ];

    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_settings" || cmd === "git_backup_status") return null;
      if (cmd === "list_skill_packs") {
        return [
          {
            pack_key: "repo:github.com/acme/suite",
            pack_label: "acme/suite",
            pack_kind: "repo",
            total_count: 2,
            deployed_count: 0,
            undeployed_count: 2,
            in_preset_count: 1,
            dormant_count: 1,
            error_count: 0,
            evaluated_count: 0,
            watched_moved_count: 0,
            hermes_used_count: 0,
            curation_note: "Suite note from pack",
            skill_ids: ["p-in-preset", "p-dormant"],
          },
        ];
      }
      if (cmd === "get_curation_notes") return [];
      if (cmd === "list_deployment_targets") return [];
      if (cmd === "list_target_deploy_descriptors") return [];
      return [];
    });

    const node = await render();
    const header = node.querySelector<HTMLElement>(
      '[data-testid="pack-group-header-repo:github.com/acme/suite"]',
    )!;
    expect(header).not.toBeNull();
    expect(header.textContent).toContain("Suite note from pack");

    // Select Dormant selects ONLY p-dormant (count 1), never p-in-preset.
    await click(header.querySelector<HTMLButtonElement>('[data-testid="pack-select-dormant-btn"]')!);
    expect(node.textContent).toContain('mySkills.selectedCount{"count":1}');

    // Deploy Pack opens BatchTargetDeployDialog for the pack's skills.
    await click(header.querySelector<HTMLButtonElement>('[data-testid="pack-deploy-btn"]')!);
    expect(document.body.querySelector('[role="dialog"]')).not.toBeNull();
  }, 15_000);

  it("keeps cleared pack curation notes empty instead of resurrecting stale packSummary.curation_note (AGY-W10-W3-1, CODEX-W10-W3-4)", async () => {
    fixture.viewMode = "grid";
    fixture.grouped = true;
    fixture.viewedPresetId = null;
    fixture.skills = [
      {
        ...skill("p-clear", "repo-clear", []),
        pack_key: "repo:github.com/acme/clearable",
        pack_label: "acme/clearable",
        pack_kind: "repo",
        in_any_preset: false,
        deployments: [],
      },
    ];

    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_settings" || cmd === "git_backup_status") return null;
      if (cmd === "list_skill_packs") {
        return [
          {
            pack_key: "repo:github.com/acme/clearable",
            pack_label: "acme/clearable",
            pack_kind: "repo",
            total_count: 1,
            deployed_count: 0,
            undeployed_count: 1,
            in_preset_count: 0,
            dormant_count: 1,
            error_count: 0,
            evaluated_count: 0,
            watched_moved_count: 0,
            hermes_used_count: 0,
            curation_note: "Stale summary pack note",
            skill_ids: ["p-clear"],
          },
        ];
      }
      if (cmd === "get_curation_notes") {
        return [
          {
            schema_version: 1,
            scope: "pack",
            target_key: "repo:github.com/acme/clearable",
            note: "Stale summary pack note",
            updated_at: 10,
          },
        ];
      }
      if (cmd === "set_curation_note") return null;
      return [];
    });

    const node = await render();
    const header = node.querySelector<HTMLElement>(
      '[data-testid="pack-group-header-repo:github.com/acme/clearable"]',
    )!;
    expect(header.textContent).toContain("Stale summary pack note");

    // Clear via inline PackGroupHeader CurationNoteEditor -> must NOT fall back to summary note.
    const clearBtn = [...header.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("curationNote.clearButton"),
    )!;
    await click(clearBtn);
    expect(header.textContent).not.toContain("Stale summary pack note");

    // Now test cross-view event clearing a re-populated note.
    const { dispatchCurationNotesChanged } = await import("../lib/curationApi");
    await act(async () => {
      dispatchCurationNotesChanged({
        scope: "pack",
        targetKey: "repo:github.com/acme/clearable",
        note: "Updated remotely",
      });
    });
    expect(header.textContent).toContain("Updated remotely");

    await act(async () => {
      dispatchCurationNotesChanged({
        scope: "pack",
        targetKey: "repo:github.com/acme/clearable",
        note: null,
      });
    });
    expect(header.textContent).not.toContain("Updated remotely");
    expect(header.textContent).not.toContain("Stale summary pack note");
  }, 15_000);

  it("renders accessible error badges with last_check_error tooltip, Retry button, and informative batch-update failure toast (sm-566)", async () => {
    fixture.viewMode = "grid";
    fixture.viewedPresetId = null;
    fixture.skills = [
      {
        ...skill("broken-skill", "repo-a", []),
        update_status: "error",
        last_check_error: "HTTP 403 rate limit exceeded",
      },
      {
        ...skill("updatable-skill", "repo-a", []),
        update_status: "update_available",
        last_check_error: null,
      },
    ];

    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_settings" || cmd === "git_backup_status") return null;
      if (cmd === "check_skill_update") return fixture.skills[0];
      if (cmd === "batch_update_skills") {
        return {
          refreshed: 0,
          unchanged: 0,
          held_back: [],
          failed: ["updatable-skill: https://user:secret@github.com/acme/repo denied"],
          pinned: [],
          source_gone: [],
          source_unreachable: [],
        };
      }
      return [];
    });

    const node = await render();

    const errorBadge = node.querySelector<HTMLElement>(
      '[data-testid="skill-error-badge-broken-skill"]',
    )!;
    expect(errorBadge).not.toBeNull();
    expect(errorBadge.title).toBe("HTTP 403 rate limit exceeded");
    expect(errorBadge.getAttribute("aria-label")).toContain("HTTP 403 rate limit exceeded");

    // Retry button triggers check_skill_update for the failed skill.
    await click(node.querySelector<HTMLButtonElement>('[data-testid="skill-error-retry-broken-skill"]')!);
    expect(mocks.invoke).toHaveBeenCalledWith("check_skill_update", {
      skillId: "broken-skill",
      force: true,
    });

    // Batch update failure toast names the failed skill and sanitizes URL credentials.
    const updateAllBtn = [...node.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("mySkills.updateActions.updateAvailable"),
    )!;
    await click(updateAllBtn);

    expect(mocks.toastError).toHaveBeenCalledTimes(1);
    const toastArg = String(mocks.toastError.mock.calls[0][0]);
    expect(toastArg).toContain("mySkills.batchUpdateFailedDetail");
    expect(toastArg).toContain("updatable-skill");
    expect(toastArg).not.toContain("user:secret");
    expect(toastArg).toContain("***@");
  }, 15_000);

  it("toasts action-specific skillCheckFailed on failed check retry and hides dead Retry button on uncheckable/source_gone skills (AGY-W10-W3-4)", async () => {
    fixture.viewMode = "grid";
    fixture.viewedPresetId = null;
    fixture.skills = [
      {
        ...skill("check-fail-git", "repo-a", []),
        update_status: "error",
        last_check_error: "network timeout",
      },
      {
        ...skill("gone-with-err", "repo-a", []),
        update_status: "source_gone",
        last_check_error: "404 Not Found",
      },
      {
        ...skill("local-no-ref-err", "repo-a", [], "local"),
        source_ref: null,
        update_status: "error",
        last_check_error: "orphaned check error",
      },
    ];

    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_settings" || cmd === "git_backup_status") return null;
      if (cmd === "check_skill_update") throw new Error("timeout reaching origin");
      return [];
    });

    const node = await render();

    // Checkable git skill shows Retry button and toasts skillCheckFailed (not skillUpdateFailed).
    const retryBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="skill-error-retry-check-fail-git"]',
    )!;
    expect(retryBtn).not.toBeNull();
    await click(retryBtn);
    expect(mocks.toastError).toHaveBeenCalledTimes(1);
    expect(String(mocks.toastError.mock.calls[0][0])).toContain("mySkills.skillCheckFailed");
    expect(String(mocks.toastError.mock.calls[0][0])).not.toContain("mySkills.skillUpdateFailed");

    // source_gone and uncheckable local skill still display error badges but omit Retry-check buttons.
    expect(node.querySelector('[data-testid="skill-error-badge-gone-with-err"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="skill-error-retry-gone-with-err"]')).toBeNull();
    expect(node.querySelector('[data-testid="skill-error-badge-local-no-ref-err"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="skill-error-retry-local-no-ref-err"]')).toBeNull();
  }, 15_000);
});
