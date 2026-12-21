// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { ManagedSkill } from "../lib/tauri";
import { PackGroupHeader } from "./PackGroupHeader";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) =>
      key + (opts ? JSON.stringify(opts) : ""),
  }),
}));

function makeSkill(id: string, overrides: Partial<ManagedSkill> = {}): ManagedSkill {
  return {
    id,
    name: id,
    description: null,
    source_type: "git",
    source_ref: "https://github.com/acme/tools",
    source_ref_resolved: null,
    source_subpath: null,
    source_branch: null,
    source_revision: null,
    remote_revision: null,
    update_status: "up_to_date",
    last_checked_at: null,
    last_check_error: null,
    central_path: `/lib/${id}`,
    enabled: true,
    created_at: 0,
    updated_at: 0,
    status: "ok",
    targets: [],
    deployments: [],
    preset_ids: [],
    in_any_preset: false,
    tags: [],
    pack_key: "repo:github.com/acme/tools",
    pack_label: "acme/tools",
    pack_kind: "repo",
    curation_note: null,
    ...overrides,
  };
}

beforeEach(() => {
  mocks.invoke.mockReset();
});

afterEach(() => {
  cleanup();
});

describe("PackGroupHeader", () => {
  it("renders summary pills, Hermes usage, error/watch indicators, inline pack note, and selects ONLY truly dormant skills", async () => {
    const deployedSkill = makeSkill("s-deployed", {
      deployments: [
        {
          id: "d1",
          target_id: "global:codex",
          target_kind: "global_agent",
          agent_key: "codex",
          display_name: "Codex",
          relative_path: "s-deployed",
          target_path: "/codex/s-deployed",
          mode: "symlink",
          enabled: true,
          status: "ok",
          synced_at: 1,
        },
      ],
    });
    const inPresetSkill = makeSkill("s-in-preset", {
      deployments: [],
      in_any_preset: true,
      update_status: "error",
      last_check_error: "401 unauthorized",
    });
    const dormantSkill = makeSkill("s-dormant", {
      deployments: [],
      in_any_preset: false,
    });

    const onSelectPack = vi.fn();
    const onSelectDormant = vi.fn();
    const onDeployPack = vi.fn();
    const onNoteSaved = vi.fn();

    mocks.invoke.mockResolvedValueOnce({
      schema_version: 1,
      scope: "pack",
      target_key: "repo:github.com/acme/tools",
      note: "Core utility pack",
      updated_at: 42,
    });

    const node = mount(
      <PackGroupHeader
        packKey="repo:github.com/acme/tools"
        packLabel="acme/tools"
        packKind="repo"
        skills={[deployedSkill, inPresetSkill, dormantSkill]}
        hermesUsageSignals={{
          "s-deployed": {
            use_count: 9,
            view_count: 15,
            last_used_at: null,
            last_used_at_ms: null,
            profile_count: 1,
            sources: ["default"],
          },
        }}
        watchedMarkers={{
          "s-deployed": { skill_id: "s-deployed", watch_count: 1, moved_count: 1 },
        }}
        packNote={null}
        expanded={true}
        collapsible={true}
        onToggleExpand={vi.fn()}
        onSelectPack={onSelectPack}
        onSelectDormant={onSelectDormant}
        onDeployPack={onDeployPack}
        onNoteSaved={onNoteSaved}
      />,
    );

    expect(node.querySelector('[data-testid="pack-deployed-pill"]')?.textContent).toContain('"count":1');
    expect(node.querySelector('[data-testid="pack-in-preset-pill"]')?.textContent).toContain('"count":1');
    expect(node.querySelector('[data-testid="pack-dormant-pill"]')?.textContent).toContain('"count":1');
    expect(node.querySelector('[data-testid="pack-total-pill"]')?.textContent).toContain('"count":3');
    expect(node.querySelector('[data-testid="pack-hermes-usage-pill"]')?.textContent).toContain('"count":9');
    expect(node.querySelector('[data-testid="pack-error-pill"]')?.textContent).toContain('"count":1');
    expect(node.querySelector('[data-testid="pack-watched-moved-pill"]')?.textContent).toContain('"count":1');

    // Select Pack selects all visible skills in the pack.
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="pack-select-all-btn"]')!.click();
    });
    expect(onSelectPack).toHaveBeenCalledWith(["s-deployed", "s-in-preset", "s-dormant"]);

    // Select Dormant selects ONLY truly dormant skills (never deployed or in-preset).
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="pack-select-dormant-btn"]')!.click();
    });
    expect(onSelectDormant).toHaveBeenCalledWith(["s-dormant"]);

    // Deploy Pack passes all pack skill IDs.
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="pack-deploy-btn"]')!.click();
    });
    expect(onDeployPack).toHaveBeenCalledWith(["s-deployed", "s-in-preset", "s-dormant"]);

    // Inline pack curation note saves with scope "pack".
    const addNoteBtn = [...node.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("curationNote.addButton"),
    )!;
    await act(async () => addNoteBtn.click());
    const textarea = node.querySelector<HTMLTextAreaElement>("textarea")!;
    const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    await act(async () => {
      setValue.call(textarea, "Core utility pack");
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const saveBtn = [...node.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("curationNote.saveButton"),
    )!;
    await act(async () => saveBtn.click());

    expect(mocks.invoke).toHaveBeenCalledWith("set_curation_note", {
      scope: "pack",
      targetKey: "repo:github.com/acme/tools",
      note: "Core utility pack",
    });
    expect(onNoteSaved).toHaveBeenCalledWith("repo:github.com/acme/tools", "Core utility pack");
  });

  it("disables Select Dormant when pack has only deployed and undeployed-in-preset skills", () => {
    const inPresetOnly = makeSkill("s-preset-only", {
      deployments: [],
      in_any_preset: true,
    });
    const node = mount(
      <PackGroupHeader
        packKey="repo:github.com/acme/tools"
        packLabel="acme/tools"
        packKind="repo"
        skills={[inPresetOnly]}
        packNote="Existing note"
        expanded={true}
        collapsible={false}
        onToggleExpand={vi.fn()}
        onSelectPack={vi.fn()}
        onSelectDormant={vi.fn()}
        onDeployPack={vi.fn()}
      />,
    );

    const dormantBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="pack-select-dormant-btn"]',
    )!;
    expect(dormantBtn.disabled).toBe(true);
    expect(node.textContent).toContain("Existing note");
  });
});
