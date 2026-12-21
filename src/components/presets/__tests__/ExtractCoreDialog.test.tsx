// @vitest-environment jsdom
import { act, useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ManagedSkill, Preset } from "../../../lib/tauri";
import type { ExtractCorePresetResult } from "../../../lib/presetBindingsApi";
import { cleanup, mount } from "../../../test-utils/mount";
import { ExtractCoreDialog } from "../ExtractCoreDialog";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn<(cmd: string, args?: Record<string, unknown>) => Promise<unknown>>(
    async () => null,
  ),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("../../../i18n", () => ({ default: { t: (key: string) => key } }));
vi.mock("react-i18next", () => {
  const t = (key: string, opts?: Record<string, unknown>) => {
    if (opts && typeof opts.defaultValue === "string") {
      let out = opts.defaultValue;
      for (const [k, v] of Object.entries(opts)) {
        if (k === "defaultValue") continue;
        out = out.replaceAll(`{{${k}}}`, String(v));
      }
      return out;
    }
    return key;
  };
  return { useTranslation: () => ({ t }) };
});

const makePreset = (id: string, name: string, direct: number, effective = direct): Preset => ({
  id,
  name,
  description: null,
  icon: null,
  sort_order: 0,
  skill_count: direct,
  direct_skill_count: direct,
  effective_skill_count: effective,
  included_preset_ids: [],
  included_by_preset_ids: [],
  bound_target_count: 0,
  created_at: 0,
  updated_at: 0,
});

const makeSkill = (id: string, name: string, presetIds: string[]): ManagedSkill => ({
  id,
  name,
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
  central_path: `/skills/${id}`,
  enabled: true,
  created_at: 0,
  updated_at: 0,
  status: "ok",
  targets: [],
  preset_ids: presetIds,
  tags: [],
  pack_key: "local:skills",
  pack_label: "skills",
  pack_kind: "local_folder",
  curation_note: null,
  in_any_preset: presetIds.length > 0,
});

function setInputValue(input: HTMLInputElement, value: string) {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

describe("ExtractCoreDialog", () => {
  const presets = [
    makePreset("p-a", "Alpha", 3, 3),
    makePreset("p-b", "Beta", 2, 2),
  ];
  const skills = [
    makeSkill("s-1", "Shared Lint", ["p-a", "p-b"]),
    makeSkill("s-2", "Shared Git", ["p-a", "p-b"]),
    makeSkill("s-3", "Alpha Only", ["p-a"]),
  ];

  beforeEach(() => {
    mocks.invoke.mockReset();
  });

  afterEach(cleanup);

  it("previews shared skills, shows before/after direct counts with unchanged effective counts, and executes extract_core_preset", async () => {
    const previewResult: ExtractCorePresetResult = {
      dry_run: true,
      applicable: true,
      created_preset_id: null,
      name: "Shared Core",
      min_overlap: 2,
      extracted_skill_ids: ["s-1", "s-2"],
      updated_source_preset_ids: ["p-a", "p-b"],
      skipped_source_preset_ids: [],
      removed_direct_membership_count: 4,
    };
    const appliedResult: ExtractCorePresetResult = {
      ...previewResult,
      dry_run: false,
      created_preset_id: "p-core-new",
    };

    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "preview_extract_core_preset") return previewResult;
      if (cmd === "extract_core_preset") return appliedResult;
      return null;
    });

    const onClose = vi.fn();
    const onExtracted = vi.fn(async () => {});

    const node = mount(
      <ExtractCoreDialog
        open={true}
        initialPresetId="p-a"
        presets={presets}
        managedSkills={skills}
        onClose={onClose}
        onExtracted={onExtracted}
      />,
    );
    await act(async () => {});

    const cbA = node.querySelector<HTMLInputElement>('[data-testid="extract-core-source-p-a"]')!;
    const cbB = node.querySelector<HTMLInputElement>('[data-testid="extract-core-source-p-b"]')!;
    expect(cbA.checked).toBe(true);
    expect(cbB.checked).toBe(false);

    // Select second source preset and enter name.
    await act(async () => {
      cbB.click();
    });
    const nameInput = node.querySelector<HTMLInputElement>(
      '[data-testid="extract-core-name-input"]',
    )!;
    await act(async () => {
      setInputValue(nameInput, "Shared Core");
    });

    expect(mocks.invoke).toHaveBeenCalledWith("preview_extract_core_preset", {
      newName: "Shared Core",
      description: null,
      icon: null,
      sourcePresetIds: ["p-a", "p-b"],
      minOverlap: null,
    });
    expect(node.querySelector('[data-testid="extract-core-skill-s-1"]')?.textContent).toBe(
      "Shared Lint",
    );
    expect(node.querySelector('[data-testid="extract-core-skill-s-2"]')?.textContent).toBe(
      "Shared Git",
    );
    expect(node.querySelector('[data-testid="extract-core-impact-p-a"]')?.textContent).toContain(
      "Direct 3 -> 1 · Effective 3 (unchanged)",
    );
    expect(node.querySelector('[data-testid="extract-core-impact-p-b"]')?.textContent).toContain(
      "Direct 2 -> 0 · Effective 2 (unchanged)",
    );

    const submitBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="extract-core-submit-btn"]',
    )!;
    expect(submitBtn.disabled).toBe(false);

    await act(async () => {
      submitBtn.click();
    });

    expect(mocks.invoke).toHaveBeenCalledWith("extract_core_preset", {
      newName: "Shared Core",
      description: null,
      icon: null,
      sourcePresetIds: ["p-a", "p-b"],
      minOverlap: null,
    });
    expect(onExtracted).toHaveBeenCalledWith(appliedResult);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("refuses execution when dry-run preview reports zero overlap or invalid minOverlap", async () => {
    mocks.invoke.mockResolvedValue({
      dry_run: true,
      applicable: false,
      inapplicable_reason: "No shared skills across selected presets",
      created_preset_id: null,
      name: "Empty Core",
      min_overlap: 2,
      extracted_skill_ids: [],
      updated_source_preset_ids: [],
      skipped_source_preset_ids: ["p-a", "p-b"],
      removed_direct_membership_count: 0,
    } satisfies ExtractCorePresetResult);

    const node = mount(
      <ExtractCoreDialog
        open={true}
        initialPresetId="p-a"
        presets={presets}
        managedSkills={skills}
        onClose={vi.fn()}
      />,
    );
    await act(async () => {});

    await act(async () => {
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-source-p-b"]')!.click();
    });
    await act(async () => {
      setInputValue(
        node.querySelector<HTMLInputElement>('[data-testid="extract-core-name-input"]')!,
        "Empty Core",
      );
    });

    expect(node.querySelector('[data-testid="extract-core-inapplicable"]')?.textContent).toContain(
      "No shared skills across selected presets",
    );
    const submitBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="extract-core-submit-btn"]',
    )!;
    expect(submitBtn.disabled).toBe(true);

    // Invalid minOverlap < 2 shows validation message and blocks submit.
    await act(async () => {
      setInputValue(
        node.querySelector<HTMLInputElement>('[data-testid="extract-core-min-overlap-input"]')!,
        "1",
      );
    });
    expect(node.querySelector('[data-testid="extract-core-min-overlap-error"]')).not.toBeNull();
    expect(submitBtn.disabled).toBe(true);
  });

  it("preserves in-progress draft inputs across presets refreshes and prunes only deleted preset IDs", async () => {
    mocks.invoke.mockResolvedValue({
      dry_run: true,
      applicable: true,
      created_preset_id: null,
      name: "My Core Draft",
      min_overlap: 2,
      extracted_skill_ids: ["s-1"],
      updated_source_preset_ids: ["p-a", "p-b"],
      skipped_source_preset_ids: [],
      removed_direct_membership_count: 2,
    } satisfies ExtractCorePresetResult);

    const presetC = makePreset("p-c", "Gamma", 1, 1);

    function Harness() {
      const [list, setList] = useState([...presets, presetC]);
      return (
        <>
          <button
            type="button"
            data-testid="harness-refresh-presets"
            onClick={() => setList((prev) => prev.map((item) => ({ ...item })))}
          >
            refresh
          </button>
          <button
            type="button"
            data-testid="harness-delete-c"
            onClick={() => setList((prev) => prev.filter((item) => item.id !== "p-c"))}
          >
            deleteC
          </button>
          <ExtractCoreDialog
            open={true}
            initialPresetId="p-a"
            presets={list}
            managedSkills={skills}
            onClose={vi.fn()}
          />
        </>
      );
    }

    const node = mount(<Harness />);
    await act(async () => {});

    // User fills draft name, description, minOverlap, and selects p-b + p-c
    await act(async () => {
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-source-p-b"]')!.click();
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-source-p-c"]')!.click();
    });
    await act(async () => {
      setInputValue(
        node.querySelector<HTMLInputElement>('[data-testid="extract-core-name-input"]')!,
        "My Core Draft",
      );
      setInputValue(
        node.querySelector<HTMLInputElement>('[data-testid="extract-core-description-input"]')!,
        "Keep my description",
      );
      setInputValue(
        node.querySelector<HTMLInputElement>('[data-testid="extract-core-min-overlap-input"]')!,
        "2",
      );
    });

    // Background refresh clones presets array -> draft must survive intact
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="harness-refresh-presets"]')!.click();
    });

    expect(
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-name-input"]')!.value,
    ).toBe("My Core Draft");
    expect(
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-description-input"]')!.value,
    ).toBe("Keep my description");
    expect(
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-min-overlap-input"]')!.value,
    ).toBe("2");
    expect(
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-source-p-b"]')!.checked,
    ).toBe(true);
    expect(
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-source-p-c"]')!.checked,
    ).toBe(true);

    // Deleting p-c while open prunes p-c without wiping name or surviving selections
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="harness-delete-c"]')!.click();
    });
    expect(
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-name-input"]')!.value,
    ).toBe("My Core Draft");
    expect(
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-source-p-a"]')!.checked,
    ).toBe(true);
    expect(
      node.querySelector<HTMLInputElement>('[data-testid="extract-core-source-p-b"]')!.checked,
    ).toBe(true);
    expect(node.querySelector('[data-testid="extract-core-source-p-c"]')).toBeNull();
  });
});
