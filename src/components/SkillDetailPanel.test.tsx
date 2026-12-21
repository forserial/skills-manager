// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi, type Mock } from "vitest";
import type { ManagedSkill, Preset, SkillToolToggle } from "../lib/tauri";
import type { TargetPresetDriftReport } from "../lib/presetBindingsApi";
import { SkillDetailPanel } from "./SkillDetailPanel";

const {
  invoke,
  toast,
  refreshPresets,
  refreshManagedSkills,
  getSkillDocumentMock,
  getSourceSkillDocumentMock,
  getSkillSourceDiffMock,
  setSkillTagsMock,
} = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn() },
  refreshPresets: vi.fn(async () => {}),
  refreshManagedSkills: vi.fn(async () => {}),
  getSkillDocumentMock: vi.fn(),
  getSourceSkillDocumentMock: vi.fn(),
  getSkillSourceDiffMock: vi.fn(),
  setSkillTagsMock: vi.fn(async () => {}),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) =>
      typeof opts?.defaultValue === "string"
        ? opts.defaultValue.replace(/\{\{(\w+)\}\}/g, (_, k: string) => String(opts[k] ?? ""))
        : opts
          ? `${key}${JSON.stringify(opts)}`
          : key,
  }),
}));
vi.mock("../lib/tauri", () => ({
  getSkillDocument: getSkillDocumentMock,
  getSourceSkillDocument: getSourceSkillDocumentMock,
  getSkillSourceDiff: getSkillSourceDiffMock,
  setSkillTags: setSkillTagsMock,
}));

const MOCK_PRESETS: Preset[] = [
  {
    id: "p1",
    name: "Core",
    description: null,
    icon: null,
    sort_order: 0,
    skill_count: 1,
    created_at: 0,
    updated_at: 0,
  },
  {
    id: "p-parent",
    name: "Full Stack",
    description: null,
    icon: null,
    sort_order: 1,
    skill_count: 0,
    included_preset_ids: ["p1"],
    created_at: 0,
    updated_at: 0,
  },
];

vi.mock("../context/AppContext", () => ({
  useOptionalApp: () => ({
    presets: MOCK_PRESETS,
    refreshPresets,
    refreshManagedSkills,
  }),
}));
vi.mock("./SkillEvaluationSection", () => ({
  SkillEvaluationSection: () => <div data-testid="evaluation-section" />,
}));
vi.mock("./SkillLocalChangesSection", () => ({
  SkillLocalChangesSection: () => <div data-testid="local-changes-section" />,
}));
vi.mock("./SkillBorrowedFromSection", () => ({
  SkillBorrowedFromSection: () => <div data-testid="borrowed-from-section" />,
}));
vi.mock("./SkillPinSection", () => ({
  SkillPinSection: () => <div data-testid="pin-section" />,
}));
vi.mock("./SkillSourceStateNotice", () => ({
  SkillSourceStateNotice: () => <div data-testid="source-state-section" />,
}));

const skill: ManagedSkill = {
  id: "demo",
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
  central_path: "/fixture/demo",
  enabled: true,
  created_at: 0,
  updated_at: 0,
  status: "ok",
  targets: [],
  preset_ids: ["p1"],
  tags: [],
  pack_key: "local:fixture",
  pack_label: "fixture",
  pack_kind: "local_folder",
  curation_note: null,
  in_any_preset: true,
};

const DRIFT_FIXTURES: TargetPresetDriftReport[] = [
  {
    target_id: "global:codex",
    target_display_name: "Codex Global",
    target_kind: "global_agent",
    target_enabled: true,
    reachability: "online",
    bound_presets: [{ id: "p-parent", name: "Full Stack" }],
    desired_count: 1,
    in_sync_count: 1,
    missing_count: 0,
    blocked_disabled_count: 0,
    blocked_foreign_count: 0,
    excluded_present_count: 0,
    excluded_absent_count: 0,
    ad_hoc_extra_count: 0,
    is_drifted: false,
    items: [
      {
        skill_id: "demo",
        skill_name: "demo",
        status: "in_sync",
        supplied_by: [[{ id: "p-parent", name: "Full Stack" }, { id: "p1", name: "Core" }]],
      },
    ],
  },
  {
    target_id: "global:claude_code",
    target_display_name: "Claude Code",
    target_kind: "global_agent",
    target_enabled: true,
    reachability: "online",
    bound_presets: [{ id: "p1", name: "Core" }],
    desired_count: 1,
    in_sync_count: 0,
    missing_count: 0,
    blocked_disabled_count: 0,
    blocked_foreign_count: 0,
    excluded_present_count: 0,
    excluded_absent_count: 1,
    ad_hoc_extra_count: 0,
    is_drifted: false,
    items: [
      {
        skill_id: "demo",
        skill_name: "demo",
        status: "excluded_absent",
        exclusion_reason: "skip on claude",
      },
    ],
  },
];

function toggle(tool: string, enabled: boolean, deployed: boolean): SkillToolToggle {
  return { tool, display_name: tool, installed: true, globally_enabled: true, enabled, deployed };
}

const toggles = [
  toggle("codex", true, true),
  toggle("claude_code", true, false),
];

let container: HTMLDivElement;
let root: Root;
let onToggleTool: Mock<(tool: string, enabled: boolean) => void>;

beforeEach(() => {
  vi.clearAllMocks();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  onToggleTool = vi.fn<(tool: string, enabled: boolean) => void>();
  getSkillDocumentMock.mockImplementation(() => new Promise(() => {}));
  getSourceSkillDocumentMock.mockImplementation(() => new Promise(() => {}));
  getSkillSourceDiffMock.mockImplementation(() => new Promise(() => {}));
  invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "get_all_target_preset_drifts") return DRIFT_FIXTURES;
    if (cmd === "list_target_skill_exclusions") return [];
    if (cmd === "set_target_skill_exclusion") return { target_id: "global:codex", skill_id: "demo", excluded: true };
    if (cmd === "get_hermes_usage_signals") return {};
    if (cmd === "list_skill_files") return [];
    return null;
  });
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

async function flush() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("SkillDetailPanel preset provenance and retired agent toggles", () => {
  it("retires legacy AgentToggleSection while preserving caller props and rendering preset provenance & target exclusions", async () => {
    await act(async () =>
      root.render(
        <SkillDetailPanel
          skill={skill}
          onClose={() => {}}
          toolToggles={toggles}
          onToggleTool={onToggleTool}
          isActivePreset={true}
        />
      )
    );
    await flush();

    // Legacy toggle buttons (`button[data-state]`) are retired.
    expect(document.body.querySelectorAll("button[data-state]").length).toBe(0);

    // Core detail sections still render.
    for (const section of ["source-state", "evaluation", "local-changes", "borrowed-from", "pin"]) {
      expect(document.body.querySelector('[data-testid="' + section + '-section"]')).not.toBeNull();
    }

    // Direct preset + inherited parent preset + bound target provenance render.
    expect(document.body.querySelector('[data-testid="skill-preset-bindings-section"]')).not.toBeNull();
    expect(document.body.querySelector('[data-testid="skill-direct-preset-p1"]')?.textContent).toBe("Core");
    expect(document.body.querySelector('[data-testid="skill-inherited-preset-p-parent"]')?.textContent).toBe("Full Stack");
    expect(document.body.querySelector('[data-testid="skill-target-binding-row-global:codex"]')?.textContent).toContain(
      "Full Stack → Core"
    );
    expect(document.body.querySelector('[data-testid="skill-target-binding-row-global:claude_code"]')?.textContent).toContain(
      "Excluded on Target"
    );

    // 1-click Exclude on Target calls set_target_skill_exclusion.
    const exclBtn = document.body.querySelector<HTMLButtonElement>(
      '[data-testid="skill-target-exclusion-btn-global:codex"]'
    )!;
    await act(async () => exclBtn.click());
    await flush();

    expect(invoke).toHaveBeenCalledWith("set_target_skill_exclusion", {
      targetId: "global:codex",
      skillId: "demo",
      excluded: true,
      reason: null,
      reconcileNow: false,
    });
  });

  it("renders Global and Hermes Profile deployments even when projects is empty", async () => {
    const deployedSkill: ManagedSkill = {
      ...skill,
      deployments: [
        {
          id: "dep-global",
          target_id: "global:codex",
          target_kind: "global_agent",
          agent_key: "codex",
          instance_key: null,
          display_name: "Codex",
          project_id: null,
          project_name: null,
          relative_path: "demo",
          target_path: "/home/user/.codex/skills/demo",
          mode: "symlink",
          status: "ok",
          enabled: true,
          synced_at: null,
        },
        {
          id: "dep-profile",
          target_id: "instance:hermes:profile:work",
          target_kind: "agent_instance",
          agent_key: "hermes",
          instance_key: "profile:work",
          display_name: "Hermes (work)",
          project_id: null,
          project_name: null,
          relative_path: "ops/demo",
          target_path: "/home/user/.hermes/profiles/work/skills/ops/demo",
          mode: "copy",
          status: "ok",
          enabled: true,
          synced_at: null,
        },
      ],
    };

    await act(async () =>
      root.render(
        <SkillDetailPanel
          skill={deployedSkill}
          projects={[]}
          onClose={() => {}}
          toolToggles={toggles}
          onToggleTool={onToggleTool}
          isActivePreset={true}
        />
      )
    );
    await flush();

    expect(document.body.querySelector('[data-testid="skill-deployments-section"]')).not.toBeNull();
    expect(document.body.querySelector('[data-testid="deployments-scope-global"]')).not.toBeNull();
    expect(document.body.querySelector('[data-testid="deployments-scope-instance"]')).not.toBeNull();
    expect(document.body.textContent).toContain("Codex");
    expect(document.body.textContent).toContain("Hermes · work");
  });

  it("shows Unexclude on dormant exclusions over ad_hoc_extra rows and preserves library provenance with Retry banner on target drift load error", async () => {
    let failDrifts = true;
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_all_target_preset_drifts") {
        if (failDrifts) {
          failDrifts = false;
          throw new Error("drift query failed");
        }
        return [
          {
            target_id: "global:codex",
            target_display_name: "Codex Global",
            target_kind: "global_agent",
            target_enabled: true,
            reachability: "online",
            bound_presets: [{ id: "p-other", name: "Other" }],
            desired_count: 1,
            in_sync_count: 1,
            missing_count: 0,
            blocked_disabled_count: 0,
            blocked_foreign_count: 0,
            excluded_present_count: 0,
            excluded_absent_count: 0,
            ad_hoc_extra_count: 1,
            is_drifted: false,
            items: [{ skill_id: "demo", skill_name: "demo", status: "ad_hoc_extra" }],
          },
        ];
      }
      if (cmd === "list_target_skill_exclusions") {
        return [
          {
            target_id: "global:codex",
            skill_id: "demo",
            reason: "dormant policy",
            created_at: 1,
          },
        ];
      }
      if (cmd === "set_target_skill_exclusion") {
        return { target_id: "global:codex", skill_id: "demo", excluded: false };
      }
      return null;
    });

    await act(async () =>
      root.render(
        <SkillDetailPanel
          skill={skill}
          onClose={() => {}}
        />
      )
    );
    await flush();

    // Library preset provenance survives target-drift failure, and Retry banner is rendered (CODEX-W9-W3-13)
    expect(document.body.querySelector('[data-testid="skill-direct-preset-p1"]')?.textContent).toBe("Core");
    expect(document.body.querySelector('[data-testid="skill-preset-bindings-error"]')?.textContent).toContain(
      "drift query failed"
    );

    // Retry recovers target rows; dormant exclusion on ad_hoc_extra row offers Unexclude (CODEX-W9-W3-14)
    await act(async () => {
      document.body
        .querySelector<HTMLButtonElement>('[data-testid="skill-preset-bindings-retry"]')!
        .click();
    });
    await flush();

    expect(
      document.body.querySelector('[data-testid="skill-target-dormant-exclusion-global:codex"]')
    ).not.toBeNull();
    const unexclBtn = document.body.querySelector<HTMLButtonElement>(
      '[data-testid="skill-target-exclusion-btn-global:codex"]'
    )!;
    expect(unexclBtn.textContent).toContain("Unexclude on Target");

    await act(async () => unexclBtn.click());
    await flush();
    expect(invoke).toHaveBeenCalledWith("set_target_skill_exclusion", {
      targetId: "global:codex",
      skillId: "demo",
      excluded: false,
      reason: null,
      reconcileNow: false,
    });
  });

  it("keeps Source and Diff lazy on initial open, opens Files tab on click, and renders 2-column aside with curation note, tag editor, dormancy badge, pack badge, and Hermes usage", async () => {
    const gitSkill: ManagedSkill = {
      ...skill,
      id: "git-lazy",
      name: "git-lazy",
      source_type: "git",
      source_ref: "https://github.com/acme/tools.git",
      pack_key: "repo:github.com/acme/tools",
      pack_label: "acme/tools",
      pack_kind: "repo",
      curation_note: "Keep pinned for Acumatica",
      in_any_preset: true,
      tags: ["domain:acumatica"],
      deployments: [],
    };
    getSkillDocumentMock.mockResolvedValue({
      skill_id: "git-lazy",
      filename: "SKILL.md",
      content: "# Lazy Skill",
      central_path: "/fixture/git-lazy",
    });
    getSourceSkillDocumentMock.mockResolvedValue({
      skill_id: "git-lazy",
      filename: "SKILL.md",
      content: "# Upstream Source",
      source_label: "acme/tools",
      revision: "abcdef123456",
    });
    getSkillSourceDiffMock.mockResolvedValue({
      skill_id: "git-lazy",
      source_label: "acme/tools",
      revision: "abcdef123456",
      entries: [],
    });
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_all_target_preset_drifts") return [];
      if (cmd === "list_target_skill_exclusions") return [];
      if (cmd === "list_skill_files") {
        return [{ relative_path: "SKILL.md", size: 42, executable: false }];
      }
      if (cmd === "read_skill_file") {
        return {
          relative_path: String(args?.relativePath ?? "SKILL.md"),
          content_kind: "text",
          text: "# From Files Tab",
          byte_len: 16,
        };
      }
      return null;
    });

    await act(async () =>
      root.render(
        <SkillDetailPanel
          skill={gitSkill}
          onClose={() => {}}
          hermesUsage={{
            use_count: 7,
            view_count: 12,
            last_used_at: "2026-12-20T00:00:00Z",
            last_used_at_ms: 1,
            profile_count: 1,
            sources: ["default"],
          }}
        />,
      ),
    );
    await flush();

    // Critical lazy-loading invariant: opening a Git skill MUST NOT fetch Source or Diff!
    expect(getSkillDocumentMock).toHaveBeenCalledWith("git-lazy");
    expect(getSourceSkillDocumentMock).not.toHaveBeenCalled();
    expect(getSkillSourceDiffMock).not.toHaveBeenCalled();

    // 2-column aside + curation surfaces render.
    expect(document.body.querySelector('[data-testid="detail-sheet-aside"]')).not.toBeNull();
    expect(document.body.querySelector('[data-testid="curation-note-editor"]')?.textContent).toContain(
      "Keep pinned for Acumatica",
    );
    expect(document.body.querySelector('[data-testid="skill-tag-editor"]')).not.toBeNull();
    expect(
      document.body.querySelector('[data-testid="skill-deployment-status-badge"]')?.textContent,
    ).toBe("Undeployed (in preset)");
    expect(document.body.querySelector('[data-testid="skill-pack-badge"]')?.textContent).toContain(
      "acme/tools",
    );
    expect(
      document.body.querySelector('[data-testid="skill-hermes-usage-badge"]')?.textContent,
    ).toContain("Hermes: 7 uses");

    // Clicking Files tab loads SkillFilesBrowser.
    const tabs = Array.from(document.body.querySelectorAll<HTMLButtonElement>('[role="tab"]'));
    await act(async () => tabs.find((b) => b.textContent === "Files")!.click());
    await flush();
    expect(document.body.querySelector('[data-testid="skill-files-browser"]')).not.toBeNull();
    expect(invoke).toHaveBeenCalledWith("list_skill_files", { skillId: "git-lazy" });
    expect(getSourceSkillDocumentMock).not.toHaveBeenCalled();
    expect(getSkillSourceDiffMock).not.toHaveBeenCalled();

    // Clicking Source tab lazily fetches getSourceSkillDocument (still not Diff).
    await act(async () => tabs.find((b) => b.textContent === "Source")!.click());
    await flush();
    expect(getSourceSkillDocumentMock).toHaveBeenCalledTimes(1);
    expect(getSkillSourceDiffMock).not.toHaveBeenCalled();

    // Clicking Diff tab lazily fetches getSkillSourceDiff.
    await act(async () => tabs.find((b) => b.textContent === "Diff")!.click());
    await flush();
    expect(getSkillSourceDiffMock).toHaveBeenCalledTimes(1);

    // Keyboard roving tabindex, ArrowLeft/ArrowRight/Home/End navigation, and linked tabpanel (CODEX-W10-W3-8).
    const activeDiffTab = tabs.find((b) => b.getAttribute("aria-selected") === "true")!;
    expect(activeDiffTab.textContent).toBe("Diff");
    expect(activeDiffTab.tabIndex).toBe(0);
    expect(tabs.filter((b) => b !== activeDiffTab).every((b) => b.tabIndex === -1)).toBe(true);

    const panel = document.body.querySelector<HTMLElement>('[role="tabpanel"]')!;
    expect(panel).not.toBeNull();
    expect(panel.id).toBe(activeDiffTab.getAttribute("aria-controls"));
    expect(panel.getAttribute("aria-labelledby")).toBe(activeDiffTab.id);

    // Home jumps to first tab ("Installed") and moves focus.
    activeDiffTab.focus();
    await act(async () => {
      activeDiffTab.dispatchEvent(new KeyboardEvent("keydown", { key: "Home", bubbles: true }));
    });
    await flush();
    expect(document.activeElement).toBe(tabs[0]);
    expect(tabs[0].getAttribute("aria-selected")).toBe("true");
    expect(tabs[0].tabIndex).toBe(0);
    expect(document.body.querySelector('[role="tabpanel"]')?.getAttribute("aria-labelledby")).toBe(
      tabs[0].id,
    );

    // ArrowRight moves to "Files" tab and updates tabpanel linkage.
    await act(async () => {
      tabs[0].dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
    });
    await flush();
    expect(document.activeElement).toBe(tabs[1]);
    expect(tabs[1].textContent).toBe("Files");
    expect(tabs[1].getAttribute("aria-selected")).toBe("true");
    expect(document.body.querySelector('[role="tabpanel"]')?.id).toBe(
      tabs[1].getAttribute("aria-controls"),
    );

    // ArrowLeft wraps back to "Installed".
    await act(async () => {
      tabs[1].dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true }));
    });
    await flush();
    expect(document.activeElement).toBe(tabs[0]);
    expect(tabs[0].getAttribute("aria-selected")).toBe("true");

    // End jumps to last tab ("Diff").
    await act(async () => {
      tabs[0].dispatchEvent(new KeyboardEvent("keydown", { key: "End", bubbles: true }));
    });
    await flush();
    expect(document.activeElement).toBe(tabs[tabs.length - 1]);
    expect(tabs[tabs.length - 1].getAttribute("aria-selected")).toBe("true");
  });

  it("revalidates Local-tab relative links live across valid-first, missing-second, file create/delete, and enumeration errors (CODEX-W10-W3-3)", async () => {
    const localSkill: ManagedSkill = {
      ...skill,
      id: "local-link-verify",
      name: "local-link-verify",
    };
    let diskFiles = [
      { relative_path: "SKILL.md", size: 80, executable: false },
      { relative_path: "references/guide.md", size: 42, executable: false },
    ];
    let listError: string | null = null;

    getSkillDocumentMock.mockResolvedValue({
      skill_id: "local-link-verify",
      filename: "SKILL.md",
      content: "See [Valid Guide](references/guide.md) and [Broken Ref](references/missing.md).",
      central_path: "/fixture/local-link-verify",
    });
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_all_target_preset_drifts") return [];
      if (cmd === "list_target_skill_exclusions") return [];
      if (cmd === "list_skill_files") {
        if (listError) throw new Error(listError);
        return diskFiles;
      }
      if (cmd === "read_skill_file") {
        const rel = String(args?.relativePath ?? "");
        return {
          relative_path: rel,
          content_kind: "text",
          text: `# Loaded ${rel}`,
          byte_len: 24,
        };
      }
      return null;
    });

    await act(async () =>
      root.render(<SkillDetailPanel skill={localSkill} onClose={() => {}} />),
    );
    await flush();

    // Opening Local tab MUST NOT eagerly call list_skill_files.
    expect(invoke.mock.calls.filter(([c]) => c === "list_skill_files")).toHaveLength(0);

    const findLocalLink = (label: string) =>
      Array.from(document.body.querySelectorAll<HTMLAnchorElement>("a")).find(
        (a) => a.textContent === label,
      )!;
    const clickTab = async (label: string) => {
      const tab = Array.from(document.body.querySelectorAll<HTMLButtonElement>('[role="tab"]')).find(
        (b) => b.textContent === label,
      )!;
      await act(async () => tab.click());
      await flush();
    };

    // 1. Click VALID link first -> switches to Files and loads references/guide.md.
    await act(async () => findLocalLink("Valid Guide").click());
    await flush();
    expect(document.body.querySelector('[data-testid="skill-files-browser"]')).not.toBeNull();
    expect(
      document.body.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("references/guide.md");
    expect(document.body.textContent).toContain("Loaded references/guide.md");

    // 2. Return to Local and click MISSING link second -> stays on Local and shows missing notice.
    await clickTab("Local");
    const readsBeforeMissing = invoke.mock.calls.filter(([c]) => c === "read_skill_file").length;
    await act(async () => findLocalLink("Broken Ref").click());
    await flush();
    expect(document.body.querySelector('[data-testid="skill-files-browser"]')).toBeNull();
    expect(
      document.body.querySelector('[data-testid="local-missing-link-notice"]')?.textContent,
    ).toContain("references/missing.md");
    expect(document.body.querySelector('[data-testid="local-link-error-notice"]')).toBeNull();
    expect(invoke.mock.calls.filter(([c]) => c === "read_skill_file")).toHaveLength(
      readsBeforeMissing,
    );

    // 3. Create references/missing.md on disk and retry in the same panel -> opens references/missing.md.
    diskFiles = [
      ...diskFiles,
      { relative_path: "references/missing.md", size: 32, executable: false },
    ];
    await act(async () => findLocalLink("Broken Ref").click());
    await flush();
    expect(document.body.querySelector('[data-testid="local-missing-link-notice"]')).toBeNull();
    expect(document.body.querySelector('[data-testid="skill-files-browser"]')).not.toBeNull();
    expect(
      document.body.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("references/missing.md");
    expect(document.body.textContent).toContain("Loaded references/missing.md");

    // 4. Return to Local, delete references/guide.md on disk, click Valid Guide -> stays on Local with missing notice.
    await clickTab("Local");
    diskFiles = [{ relative_path: "SKILL.md", size: 80, executable: false }];
    await act(async () => findLocalLink("Valid Guide").click());
    await flush();
    expect(document.body.querySelector('[data-testid="skill-files-browser"]')).toBeNull();
    expect(
      document.body.querySelector('[data-testid="local-missing-link-notice"]')?.textContent,
    ).toContain("references/guide.md");

    // 5. Enumeration error from list_skill_files -> renders distinct error notice (NOT missing-file notice).
    listError = "Permission denied";
    await act(async () => findLocalLink("Valid Guide").click());
    await flush();
    expect(document.body.querySelector('[data-testid="skill-files-browser"]')).toBeNull();
    expect(document.body.querySelector('[data-testid="local-missing-link-notice"]')).toBeNull();
    const errorNotice = document.body.querySelector('[data-testid="local-link-error-notice"]');
    expect(errorNotice).not.toBeNull();
    expect(errorNotice?.textContent).toContain("references/guide.md");
    expect(errorNotice?.textContent).toContain("Permission denied");
  });
});
