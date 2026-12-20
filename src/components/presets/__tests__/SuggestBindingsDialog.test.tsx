// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../../../test-utils/mount";
import { SuggestBindingsDialog } from "../SuggestBindingsDialog";

const { invoke, toast, refreshPresets, refreshManagedSkills } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn() },
  refreshPresets: vi.fn(async () => {}),
  refreshManagedSkills: vi.fn(async () => {}),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../../../context/AppContext", () => ({
  useOptionalApp: () => ({
    managedSkills: [{ id: "s-write", name: "writing-for-agents" }],
    refreshPresets,
    refreshManagedSkills,
  }),
}));
vi.mock("react-i18next", () => {
  const t = (key: string, opts?: Record<string, unknown>) => {
    const raw = typeof opts?.defaultValue === "string" ? opts.defaultValue : key;
    if (!opts) return raw;
    return raw.replace(/\{\{(\w+)\}\}/g, (_, k: string) => String(opts[k] ?? ""));
  };
  return { useTranslation: () => ({ t }) };
});

const SUGGESTIONS = [
  {
    target_id: "global:codex",
    target_display_name: "Codex Global",
    preset_id: "p-default",
    preset_name: "Default",
    matched_count: 9,
    effective_count: 10,
    missing_skill_ids: [],
    suggested_exclusions: ["s-write"],
    coverage_ratio: 0.9,
  },
  {
    target_id: "global:claude_code",
    target_display_name: "Claude Code",
    preset_id: "p-work",
    preset_name: "Work",
    matched_count: 4,
    effective_count: 5,
    missing_skill_ids: ["s-miss"],
    suggested_exclusions: [],
    coverage_ratio: 0.8,
  },
];

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

async function flush() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("SuggestBindingsDialog", () => {
  it("previews read-only suggestions and applies exact reviewed tuples via atomic apply_selected_target_binding_suggestions", async () => {
    const onClose = vi.fn();
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "suggest_target_preset_bindings") {
        return { suggestions: SUGGESTIONS, applied_bindings: 0, applied_exclusions: 0 };
      }
      if (cmd === "apply_selected_target_binding_suggestions") {
        return {
          ok: true,
          applied_targets: 2,
          failed_targets: 0,
          applied_bindings: 2,
          applied_exclusions: 1,
          results: [
            {
              target_id: "global:codex",
              ok: true,
              applied_preset_ids: ["p-default"],
              applied_excluded_skill_ids: ["s-write"],
              error: null,
            },
            {
              target_id: "global:claude_code",
              ok: true,
              applied_preset_ids: ["p-work"],
              applied_excluded_skill_ids: [],
              error: null,
            },
          ],
        };
      }
      return null;
    });

    const view = mount(
      <SuggestBindingsDialog open={true} onClose={onClose} />
    );
    await flush();

    expect(invoke).toHaveBeenCalledWith("suggest_target_preset_bindings", {
      targetId: null,
      apply: false,
    });
    expect(view.textContent).toContain("Codex Global");
    expect(view.textContent).toContain("90% (9/10)");
    expect(view.textContent).toContain("writing-for-agents");

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="suggest-apply-btn"]')!.click();
    });
    await flush();

    // Never invokes suggest_target_preset_bindings(apply: true) so unreviewed targets cannot be mutated
    expect(invoke).not.toHaveBeenCalledWith("suggest_target_preset_bindings", {
      targetId: null,
      apply: true,
    });
    expect(invoke).toHaveBeenCalledWith("apply_selected_target_binding_suggestions", {
      selections: [
        {
          target_id: "global:codex",
          preset_id: "p-default",
          excluded_skill_ids: ["s-write"],
        },
        {
          target_id: "global:claude_code",
          preset_id: "p-work",
          excluded_skill_ids: [],
        },
      ],
    });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("applies a user-selected subset atomically, guards double-click, and preserves failed targets on partial failure while refreshing applied targets", async () => {
    const onClose = vi.fn();
    const onApplied = vi.fn();
    let resolveApply!: (val: unknown) => void;
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "suggest_target_preset_bindings") {
        return Promise.resolve({
          suggestions: SUGGESTIONS,
          applied_bindings: 0,
          applied_exclusions: 0,
        });
      }
      if (cmd === "apply_selected_target_binding_suggestions") {
        return new Promise((resolve) => {
          resolveApply = resolve;
        });
      }
      return Promise.resolve(null);
    });

    const view = mount(
      <SuggestBindingsDialog open={true} onClose={onClose} onApplied={onApplied} />
    );
    await flush();

    // Rapid double-click on Apply must send only 1 IPC request
    const applyBtn = view.querySelector<HTMLButtonElement>('[data-testid="suggest-apply-btn"]')!;
    await act(async () => {
      applyBtn.click();
      applyBtn.click();
    });
    expect(
      invoke.mock.calls.filter(([cmd]) => cmd === "apply_selected_target_binding_suggestions")
    ).toHaveLength(1);

    // Resolve with partial failure: codex applied, claude_code rolled back
    await act(async () => {
      resolveApply({
        ok: false,
        applied_targets: 1,
        failed_targets: 1,
        applied_bindings: 1,
        applied_exclusions: 1,
        results: [
          {
            target_id: "global:codex",
            ok: true,
            applied_preset_ids: ["p-default"],
            applied_excluded_skill_ids: ["s-write"],
            error: null,
          },
          {
            target_id: "global:claude_code",
            ok: false,
            applied_preset_ids: [],
            applied_excluded_skill_ids: [],
            error: "target not found",
          },
        ],
      });
    });
    await flush();

    expect(onClose).not.toHaveBeenCalled();
    expect(refreshPresets).toHaveBeenCalled();
    expect(refreshManagedSkills).toHaveBeenCalled();
    expect(onApplied).toHaveBeenCalled();
    expect(toast.warning).toHaveBeenCalled();
    expect(view.querySelector('[data-testid="suggest-apply-failures"]')?.textContent).toContain(
      "target not found"
    );
    // Applied target was removed from list, failed target remains selectable for retry
    expect(
      view.querySelector('[data-testid="suggestion-row-global:codex-p-default"]')
    ).toBeNull();
    expect(
      view.querySelector('[data-testid="suggestion-row-global:claude_code-p-work"]')
    ).not.toBeNull();
  });
});
