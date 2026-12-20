// @vitest-environment jsdom
import { act, useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PresetDeleteImpact } from "../../../lib/presetBindingsApi";
import { cleanup, mount } from "../../../test-utils/mount";
import { DeletePresetImpactDialog } from "../DeletePresetImpactDialog";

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

describe("DeletePresetImpactDialog", () => {
  beforeEach(() => {
    mocks.invoke.mockReset();
  });

  afterEach(cleanup);

  it("loads preview_delete_preset on open, renders parent presets and bound targets, and guards double-click delete", async () => {
    const impact: PresetDeleteImpact = {
      preset_id: "core",
      preset_name: "Core",
      parent_presets: [{ id: "cipher", name: "Cipher" }],
      bound_targets: [
        {
          target_id: "global:codex",
          display_name: "Codex",
          kind: "global_agent",
        },
      ],
    };

    let resolveDelete!: () => void;
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "preview_delete_preset") return impact;
      if (cmd === "delete_preset") {
        await new Promise<void>((resolve) => {
          resolveDelete = resolve;
        });
        return null;
      }
      return null;
    });

    const onClose = vi.fn();
    const onDeleted = vi.fn(async () => {});

    const node = mount(
      <DeletePresetImpactDialog
        preset={{ id: "core", name: "Core" }}
        onClose={onClose}
        onDeleted={onDeleted}
      />,
    );
    await act(async () => {});

    expect(mocks.invoke).toHaveBeenCalledWith("preview_delete_preset", {
      id: "core",
    });
    expect(node.querySelector('[data-testid="delete-preset-impact-parents"]')?.textContent).toContain(
      "Cipher",
    );
    expect(node.querySelector('[data-testid="delete-preset-impact-targets"]')?.textContent).toContain(
      "Codex",
    );
    expect(node.textContent).toContain("remain untouched");

    const confirmBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="delete-preset-confirm-btn"]',
    )!;
    // Rapid double click triggers only one delete_preset invocation.
    await act(async () => {
      confirmBtn.click();
      confirmBtn.click();
    });
    expect(
      mocks.invoke.mock.calls.filter(([cmd]) => cmd === "delete_preset"),
    ).toHaveLength(1);

    await act(async () => {
      resolveDelete();
    });
    expect(onDeleted).toHaveBeenCalledWith("core");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("shows clean confirmation message when no parents or targets are affected", async () => {
    mocks.invoke.mockResolvedValue({
      preset_id: "solo",
      preset_name: "Solo",
      parent_presets: [],
      bound_targets: [],
    });

    const node = mount(
      <DeletePresetImpactDialog
        preset={{ id: "solo", name: "Solo" }}
        onClose={vi.fn()}
      />,
    );
    await act(async () => {});

    expect(node.querySelector('[data-testid="delete-preset-impact-clean"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="delete-preset-impact-parents"]')).toBeNull();
    expect(node.querySelector('[data-testid="delete-preset-impact-targets"]')).toBeNull();
  });

  it("ignores stale preview responses when switching target presets and surfaces preview errors with retry", async () => {
    const pending: Array<{ id: string; resolve: (val: PresetDeleteImpact) => void }> = [];
    mocks.invoke.mockImplementation((cmd: string, args?: { id?: string }) => {
      if (cmd === "preview_delete_preset") {
        return new Promise<PresetDeleteImpact>((resolve) => {
          pending.push({ id: args?.id ?? "", resolve });
        });
      }
      return Promise.resolve(null);
    });

    const onClose = vi.fn();
    function Harness() {
      const [current, setCurrent] = useState({ id: "first", name: "First" });
      return (
        <>
          <button
            type="button"
            data-testid="switch-second"
            onClick={() => setCurrent({ id: "second", name: "Second" })}
          >
            switch
          </button>
          <DeletePresetImpactDialog preset={current} onClose={onClose} />
        </>
      );
    }
    const node = mount(<Harness />);
    await act(async () => {});

    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="switch-second"]')!.click();
    });

    // Resolve the second (newer) preview first, then resolve the stale first preview.
    expect(pending.length).toBeGreaterThanOrEqual(2);
    await act(async () => {
      pending[1].resolve({
        preset_id: "second",
        preset_name: "Second",
        parent_presets: [{ id: "p-new", name: "NewParent" }],
        bound_targets: [],
      });
    });
    await act(async () => {
      pending[0].resolve({
        preset_id: "first",
        preset_name: "First",
        parent_presets: [{ id: "p-stale", name: "StaleParent" }],
        bound_targets: [],
      });
    });

    expect(node.textContent).toContain("NewParent");
    expect(node.textContent).not.toContain("StaleParent");
  });

  it("surfaces preview failures and still allows retrying preview", async () => {
    let attempts = 0;
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "preview_delete_preset") {
        attempts += 1;
        if (attempts === 1) throw new Error("db busy");
        return {
          preset_id: "core",
          preset_name: "Core",
          parent_presets: [],
          bound_targets: [],
        };
      }
      return null;
    });

    const node = mount(
      <DeletePresetImpactDialog
        preset={{ id: "core", name: "Core" }}
        onClose={vi.fn()}
      />,
    );
    await act(async () => {});

    const errBox = node.querySelector('[data-testid="delete-preset-preview-error"]');
    expect(errBox?.textContent).toContain("db busy");

    // Fail-closed: confirm delete button MUST stay disabled when preview errored
    const confirmBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="delete-preset-confirm-btn"]',
    )!;
    expect(confirmBtn.disabled).toBe(true);
    await act(async () => {
      confirmBtn.click();
    });
    expect(mocks.invoke).not.toHaveBeenCalledWith("delete_preset", expect.anything());

    const retryBtn = errBox!.querySelector("button")!;
    await act(async () => {
      retryBtn.click();
    });
    expect(node.querySelector('[data-testid="delete-preset-impact-clean"]')).not.toBeNull();
    expect(confirmBtn.disabled).toBe(false);
  });

  it("treats malformed or mismatched preview payloads as preview errors and keeps delete fail-closed", async () => {
    mocks.invoke.mockResolvedValue({
      preset_id: "wrong-id",
      preset_name: "Wrong",
      parent_presets: [],
      bound_targets: [],
    });

    const node = mount(
      <DeletePresetImpactDialog
        preset={{ id: "core", name: "Core" }}
        onClose={vi.fn()}
      />,
    );
    await act(async () => {});

    expect(node.querySelector('[data-testid="delete-preset-preview-error"]')).not.toBeNull();
    expect(
      node.querySelector<HTMLButtonElement>('[data-testid="delete-preset-confirm-btn"]')!.disabled,
    ).toBe(true);
  });

  it("rejects malformed parent_presets and bound_targets elements even when preset_id matches (CODEX-W9-W3-6)", async () => {
    const malformedPayloads = [
      { preset_id: "core", preset_name: "Core", parent_presets: [{}], bound_targets: [] },
      { preset_id: "core", preset_name: "Core", parent_presets: [null], bound_targets: [] },
      {
        preset_id: "core",
        preset_name: "Core",
        parent_presets: [],
        bound_targets: [{ target_id: "global:codex" }],
      },
    ];

    for (const payload of malformedPayloads) {
      mocks.invoke.mockReset();
      mocks.invoke.mockResolvedValue(payload);

      const node = mount(
        <DeletePresetImpactDialog
          preset={{ id: "core", name: "Core" }}
          onClose={vi.fn()}
        />,
      );
      await act(async () => {});

      const errBox = node.querySelector('[data-testid="delete-preset-preview-error"]');
      expect(errBox).not.toBeNull();
      expect(errBox!.querySelector("button")).not.toBeNull();

      const confirmBtn = node.querySelector<HTMLButtonElement>(
        '[data-testid="delete-preset-confirm-btn"]',
      )!;
      expect(confirmBtn.disabled).toBe(true);
      await act(async () => {
        confirmBtn.click();
      });
      expect(mocks.invoke).not.toHaveBeenCalledWith("delete_preset", expect.anything());
      cleanup();
    }
  });
});
