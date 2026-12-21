// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Preset } from "../../../lib/tauri";
import type { PresetCompositionDetailDto } from "../../../lib/presetBindingsApi";
import { dispatchCurationNotesChanged } from "../../../lib/curationApi";
import { cleanup, mount } from "../../../test-utils/mount";
import {
  PresetCompositionHeader,
  wouldCreateIncludeCycle,
} from "../PresetCompositionHeader";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  navigate: vi.fn(),
  toastError: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("react-router-dom", () => ({ useNavigate: () => mocks.navigate }));
vi.mock("sonner", () => ({ toast: { error: mocks.toastError, success: vi.fn() } }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) => {
      if (opts && typeof opts.defaultValue === "string") {
        let out = opts.defaultValue;
        for (const [k, v] of Object.entries(opts)) {
          if (k === "defaultValue") continue;
          out = out.replaceAll(`{{${k}}}`, String(v));
        }
        return out;
      }
      return key;
    },
  }),
}));

const makePreset = (
  id: string,
  name: string,
  overrides: Partial<Preset> = {},
): Preset => ({
  id,
  name,
  description: null,
  icon: null,
  sort_order: 0,
  skill_count: 1,
  direct_skill_count: 1,
  effective_skill_count: 1,
  included_preset_ids: [],
  included_by_preset_ids: [],
  bound_target_count: 0,
  created_at: 0,
  updated_at: 0,
  ...overrides,
});

describe("wouldCreateIncludeCycle", () => {
  it("detects self-includes, direct reverse cycles, and transitive cycles", () => {
    const presets = [
      makePreset("a", "A", { included_preset_ids: ["b"] }),
      makePreset("b", "B", { included_preset_ids: ["c"] }),
      makePreset("c", "C"),
      makePreset("d", "D"),
    ];

    expect(wouldCreateIncludeCycle("a", "a", presets)).toBe(true);
    expect(wouldCreateIncludeCycle("c", "a", presets)).toBe(true);
    expect(wouldCreateIncludeCycle("b", "a", presets)).toBe(true);
    expect(wouldCreateIncludeCycle("c", "d", presets)).toBe(false);
    expect(wouldCreateIncludeCycle("a", "d", presets)).toBe(false);
  });
});

describe("PresetCompositionHeader", () => {
  const presets = [
    makePreset("parent", "Parent", { included_preset_ids: ["cipher"] }),
    makePreset("cipher", "Cipher", {
      direct_skill_count: 2,
      effective_skill_count: 5,
      included_preset_ids: ["core"],
      included_by_preset_ids: ["parent"],
      bound_target_count: 2,
    }),
    makePreset("core", "Core", {
      direct_skill_count: 3,
      effective_skill_count: 3,
      included_by_preset_ids: ["cipher"],
    }),
    makePreset("extra", "Extra", {
      direct_skill_count: 4,
      effective_skill_count: 4,
    }),
  ];

  const detail: PresetCompositionDetailDto = {
    preset_id: "cipher",
    preset_name: "Cipher",
    direct_skill_ids: ["s-1", "s-2"],
    effective_skill_ids: ["s-1", "s-2", "s-3", "s-4", "s-5"],
    inherited_skills: [
      { skill_id: "s-3", direct: false, via_chains: [[{ id: "core", name: "Core" }]] },
      { skill_id: "s-4", direct: false, via_chains: [[{ id: "core", name: "Core" }]] },
      { skill_id: "s-5", direct: false, via_chains: [[{ id: "core", name: "Core" }]] },
    ],
    supplying_preset_ids_by_skill: {
      "s-1": ["cipher"],
      "s-2": ["cipher"],
      "s-3": ["core"],
      "s-4": ["core"],
      "s-5": ["core"],
    },
    included_presets: [{ id: "core", name: "Core" }],
    included_by_presets: [{ id: "parent", name: "Parent" }],
    bound_targets: [
      {
        target_id: "global:codex",
        target_display_name: "Codex",
        target_kind: "global_agent",
        reachability: "online",
        in_sync_count: 4,
        missing_count: 1,
        excluded_present_count: 0,
        blocked_count: 0,
        ad_hoc_extra_count: 2,
      },
      {
        target_id: "project:proj-1:.claude/skills",
        target_display_name: "WebApp",
        target_kind: "project_dir",
        reachability: "online",
        in_sync_count: 5,
        missing_count: 0,
        excluded_present_count: 0,
        blocked_count: 0,
        ad_hoc_extra_count: 0,
      },
    ],
  };

  beforeEach(() => {
    mocks.invoke.mockReset();
    mocks.navigate.mockReset();
    mocks.toastError.mockReset();
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_preset_composition") return detail;
      return null;
    });
  });

  afterEach(cleanup);

  it("renders counts, includes, included-by, bound target statuses, cycle-safe include picker, and add/remove mutations", async () => {
    const onCompositionLoaded = vi.fn();
    const onSelectPreset = vi.fn();
    const onSelectMembershipFilter = vi.fn();
    const onOpenExtractCore = vi.fn();
    const onCompositionMutated = vi.fn(async () => {});

    const node = mount(
      <PresetCompositionHeader
        preset={presets[1]}
        presets={presets}
        membershipFilter="all"
        presetScopeActive={false}
        onSelectMembershipFilter={onSelectMembershipFilter}
        onCompositionLoaded={onCompositionLoaded}
        onSelectPreset={onSelectPreset}
        onOpenExtractCore={onOpenExtractCore}
        onCompositionMutated={onCompositionMutated}
      />,
    );
    await act(async () => {});

    expect(onCompositionLoaded).toHaveBeenCalledWith(detail);
    expect(node.querySelector('[data-testid="preset-composition-counts"]')?.textContent).toContain(
      "Effective: 5 · Direct: 2 · Inherited: 3",
    );

    // Clicking included-by parent chip selects that parent preset.
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="included-by-pill-parent"]')!.click();
    });
    expect(onSelectPreset).toHaveBeenCalledWith("parent");

    // Bound target pills render live drift status and navigate to Effective Load or Project detail.
    const codexPill = node.querySelector<HTMLButtonElement>(
      '[data-testid="bound-target-pill-global:codex"]',
    )!;
    expect(codexPill.textContent).toContain("1 missing");
    expect(codexPill.textContent).toContain("+2 ad-hoc");
    await act(async () => {
      codexPill.click();
    });
    expect(mocks.navigate).toHaveBeenCalledWith("/effective-load?target=global%3Acodex");

    const projectPill = node.querySelector<HTMLButtonElement>(
      '[data-testid="bound-target-pill-project:proj-1:.claude/skills"]',
    )!;
    expect(projectPill.textContent).toContain("in sync");
    await act(async () => {
      projectPill.click();
    });
    expect(mocks.navigate).toHaveBeenCalledWith(
      "/project/proj-1?target=project%3Aproj-1%3A.claude%2Fskills",
    );

    // Include picker excludes self ("cipher"), existing child ("core"), and ancestor ("parent").
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="add-include-btn"]')!.click();
    });
    expect(node.querySelector('[data-testid="add-include-option-cipher"]')).toBeNull();
    expect(node.querySelector('[data-testid="add-include-option-core"]')).toBeNull();
    expect(node.querySelector('[data-testid="add-include-option-parent"]')).toBeNull();
    const extraOpt = node.querySelector<HTMLButtonElement>(
      '[data-testid="add-include-option-extra"]',
    )!;
    expect(extraOpt).not.toBeNull();

    // Selecting "extra" calls add_preset_include and refreshes composition.
    await act(async () => {
      extraOpt.click();
    });
    expect(mocks.invoke).toHaveBeenCalledWith("add_preset_include", {
      presetId: "cipher",
      includedPresetId: "extra",
    });
    expect(onCompositionMutated).toHaveBeenCalledTimes(1);

    // Removing "core" calls remove_preset_include.
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="remove-include-core"]')!.click();
    });
    expect(mocks.invoke).toHaveBeenCalledWith("remove_preset_include", {
      presetId: "cipher",
      includedPresetId: "core",
    });

    // External W3-B preset-bindings-changed event triggers a live composition reload.
    const callsBefore = mocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "get_preset_composition",
    ).length;
    await act(async () => {
      window.dispatchEvent(new Event("skills-manager:preset-bindings-changed"));
    });
    const callsAfter = mocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "get_preset_composition",
    ).length;
    expect(callsAfter).toBeGreaterThan(callsBefore);
  });

  it("surfaces backend cycle/error responses inline when add_preset_include rejects", async () => {
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_preset_composition") return detail;
      if (cmd === "add_preset_include") throw new Error("Cycle detected in preset_includes");
      return null;
    });

    const node = mount(
      <PresetCompositionHeader
        preset={presets[1]}
        presets={presets}
        membershipFilter="all"
        presetScopeActive={false}
        onSelectMembershipFilter={vi.fn()}
        onCompositionLoaded={vi.fn()}
        onSelectPreset={vi.fn()}
        onOpenExtractCore={vi.fn()}
        onCompositionMutated={vi.fn()}
      />,
    );
    await act(async () => {});

    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="add-include-btn"]')!.click();
    });
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="add-include-option-extra"]')!.click();
    });

    expect(node.querySelector('[data-testid="composition-mutation-error"]')?.textContent).toContain(
      "Cycle detected in preset_includes",
    );
    expect(mocks.toastError).toHaveBeenCalled();
  });

  it("keeps countsStrip additive (Effective = Direct + InheritedOnly) even when a skill is both direct and inherited", async () => {
    const dualDetail: PresetCompositionDetailDto = {
      ...detail,
      direct_skill_ids: ["s-1", "s-2"],
      effective_skill_ids: ["s-1", "s-2", "s-3"],
      inherited_skills: [
        { skill_id: "s-2", direct: true, via_chains: [[{ id: "core", name: "Core" }]] },
        { skill_id: "s-3", direct: false, via_chains: [[{ id: "core", name: "Core" }]] },
      ],
    };
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_preset_composition") return dualDetail;
      return null;
    });

    const node = mount(
      <PresetCompositionHeader
        preset={presets[1]}
        presets={presets}
        membershipFilter="all"
        presetScopeActive={true}
        inheritedFilterCount={2}
        onSelectMembershipFilter={vi.fn()}
        onCompositionLoaded={vi.fn()}
        onSelectPreset={vi.fn()}
        onOpenExtractCore={vi.fn()}
        onCompositionMutated={vi.fn()}
      />,
    );
    await act(async () => {});

    expect(node.querySelector('[data-testid="preset-composition-counts"]')?.textContent).toContain(
      "Effective: 3 · Direct: 2 · Inherited: 1",
    );
    expect(
      node.querySelector('[data-testid="composition-filter-inherited"]')?.textContent,
    ).toContain("Inherited (2)");
  });

  it("loads and edits preset curation notes and prevents stale preset-switch responses from leaking across presets", async () => {
    let resolveFirstNotes!: (records: unknown[]) => void;
    let notesCall = 0;

    mocks.invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_preset_composition") return Promise.resolve(detail);
      if (cmd === "get_curation_notes") {
        notesCall += 1;
        if (notesCall === 1) {
          return new Promise((resolve) => {
            resolveFirstNotes = resolve;
          });
        }
        return Promise.resolve([
          {
            schema_version: 1,
            scope: "preset",
            target_key: "core",
            note: "Core preset note",
            updated_at: 20,
          },
        ]);
      }
      if (cmd === "set_curation_note") {
        return Promise.resolve({
          schema_version: 1,
          scope: "preset",
          target_key: args?.targetKey,
          note: args?.note,
          updated_at: 30,
        });
      }
      return Promise.resolve(null);
    });

    const node = mount(
      <PresetCompositionHeader
        preset={presets[1]}
        presets={presets}
        membershipFilter="all"
        presetScopeActive={false}
        onSelectMembershipFilter={vi.fn()}
        onCompositionLoaded={vi.fn()}
        onSelectPreset={vi.fn()}
        onOpenExtractCore={vi.fn()}
        onCompositionMutated={vi.fn()}
      />,
    );
    await act(async () => {});

    // Switch to preset "core" before "cipher"'s slow note fetch resolves.
    mount(
      <PresetCompositionHeader
        preset={presets[2]}
        presets={presets}
        membershipFilter="all"
        presetScopeActive={false}
        onSelectMembershipFilter={vi.fn()}
        onCompositionLoaded={vi.fn()}
        onSelectPreset={vi.fn()}
        onOpenExtractCore={vi.fn()}
        onCompositionMutated={vi.fn()}
      />,
    );
    await act(async () => {});

    expect(
      node.querySelector('[data-testid="preset-curation-note-row"]')?.textContent,
    ).toContain("Core preset note");

    // Stale response from preset "cipher" resolves late -> MUST NOT overwrite "core"'s note.
    await act(async () => {
      resolveFirstNotes([
        {
          schema_version: 1,
          scope: "preset",
          target_key: "core",
          note: "STALE OVERWRITE",
          updated_at: 1,
        },
        {
          schema_version: 1,
          scope: "preset",
          target_key: "cipher",
          note: "Cipher note",
          updated_at: 2,
        },
      ]);
    });
    expect(
      node.querySelector('[data-testid="preset-curation-note-row"]')?.textContent,
    ).toContain("Core preset note");
    expect(
      node.querySelector('[data-testid="preset-curation-note-row"]')?.textContent,
    ).not.toContain("STALE OVERWRITE");

    // External preset note change updates the displayed note immediately.
    await act(async () => {
      dispatchCurationNotesChanged({
        scope: "preset",
        targetKey: "core",
        note: "Updated core note",
      });
    });
    expect(
      node.querySelector('[data-testid="preset-curation-note-row"]')?.textContent,
    ).toContain("Updated core note");
  });

  it("blocks blind note overwrite while preset notes are loading or failed, and recovers on Retry (CODEX-W10-W3-2)", async () => {
    let resolveDelayed!: (records: unknown[]) => void;
    let shouldFail = false;

    mocks.invoke.mockImplementation((cmd: string) => {
      if (cmd === "get_preset_composition") return Promise.resolve(detail);
      if (cmd === "get_curation_notes") {
        if (shouldFail) {
          return Promise.reject(new Error("notes store busy"));
        }
        return new Promise((resolve) => {
          resolveDelayed = resolve;
        });
      }
      return Promise.resolve(null);
    });

    const node = mount(
      <PresetCompositionHeader
        preset={presets[1]}
        presets={presets}
        membershipFilter="all"
        presetScopeActive={false}
        onSelectMembershipFilter={vi.fn()}
        onCompositionLoaded={vi.fn()}
        onSelectPreset={vi.fn()}
        onOpenExtractCore={vi.fn()}
        onCompositionMutated={vi.fn()}
      />,
    );
    await act(async () => {});

    // While loading: shows loading state and does NOT mount the Add/Edit note editor.
    expect(node.querySelector('[data-testid="preset-curation-note-loading"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="curation-note-editor"]')).toBeNull();

    // Once resolved: displays the existing note in CurationNoteEditor.
    await act(async () => {
      resolveDelayed([
        {
          schema_version: 1,
          scope: "preset",
          target_key: "cipher",
          note: "Existing cipher note",
          updated_at: 10,
        },
      ]);
    });
    expect(node.querySelector('[data-testid="preset-curation-note-loading"]')).toBeNull();
    expect(
      node.querySelector('[data-testid="preset-curation-note-row"]')?.textContent,
    ).toContain("Existing cipher note");

    // Switching presets when get_curation_notes fails renders Retry (NOT Add note).
    shouldFail = true;
    mount(
      <PresetCompositionHeader
        preset={presets[2]}
        presets={presets}
        membershipFilter="all"
        presetScopeActive={false}
        onSelectMembershipFilter={vi.fn()}
        onCompositionLoaded={vi.fn()}
        onSelectPreset={vi.fn()}
        onOpenExtractCore={vi.fn()}
        onCompositionMutated={vi.fn()}
      />,
    );
    await act(async () => {});

    expect(node.querySelector('[data-testid="preset-curation-note-error"]')?.textContent).toContain(
      "notes store busy",
    );
    expect(node.querySelector('[data-testid="curation-note-editor"]')).toBeNull();

    // Clicking Retry reloads notes and mounts the recovered existing note.
    shouldFail = false;
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="preset-curation-note-retry"]')!.click();
    });
    expect(node.querySelector('[data-testid="preset-curation-note-loading"]')).not.toBeNull();
    await act(async () => {
      resolveDelayed([
        {
          schema_version: 1,
          scope: "preset",
          target_key: "core",
          note: "Recovered core note",
          updated_at: 20,
        },
      ]);
    });
    expect(node.querySelector('[data-testid="preset-curation-note-error"]')).toBeNull();
    expect(
      node.querySelector('[data-testid="preset-curation-note-row"]')?.textContent,
    ).toContain("Recovered core note");
  });
});
