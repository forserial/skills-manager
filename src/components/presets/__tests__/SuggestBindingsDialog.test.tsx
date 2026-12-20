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
  it("previews read-only suggestions and applies all via suggest_target_preset_bindings(apply: true)", async () => {
    const onClose = vi.fn();
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "suggest_target_preset_bindings") {
        return args?.apply
          ? { suggestions: SUGGESTIONS, applied_bindings: 2, applied_exclusions: 1 }
          : { suggestions: SUGGESTIONS, applied_bindings: 0, applied_exclusions: 0 };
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

    expect(invoke).toHaveBeenCalledWith("suggest_target_preset_bindings", {
      targetId: null,
      apply: true,
    });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("applies a user-selected subset via bind_preset_to_target and set_target_skill_exclusion", async () => {
    const onClose = vi.fn();
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "suggest_target_preset_bindings") {
        return { suggestions: SUGGESTIONS, applied_bindings: 0, applied_exclusions: 0 };
      }
      if (cmd === "bind_preset_to_target") return { binding: {} };
      if (cmd === "set_target_skill_exclusion") return { excluded: true };
      return null;
    });

    const view = mount(
      <SuggestBindingsDialog open={true} onClose={onClose} />
    );
    await flush();

    // Uncheck second row so only first suggestion is applied
    const secondCheckbox = view.querySelector<HTMLInputElement>(
      '[data-testid="suggestion-row-global:claude_code-p-work"] input[type="checkbox"]'
    )!;
    await act(async () => secondCheckbox.click());

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="suggest-apply-btn"]')!.click();
    });
    await flush();

    expect(invoke).toHaveBeenCalledWith("bind_preset_to_target", {
      targetId: "global:codex",
      presetId: "p-default",
      reconcileNow: false,
    });
    expect(invoke).toHaveBeenCalledWith("set_target_skill_exclusion", {
      targetId: "global:codex",
      skillId: "s-write",
      excluded: true,
      reason: null,
      reconcileNow: false,
    });
    expect(onClose).toHaveBeenCalledOnce();
  });
});
