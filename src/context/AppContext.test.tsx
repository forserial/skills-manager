// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { mount, cleanup } from "../test-utils/mount";
import type { ManagedSkill } from "../lib/tauri";
import { AppProvider, useApp } from "./AppContext";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listeners: new Map<string, () => void>(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, handler: () => void) => {
    mocks.listeners.set(event, handler);
    return () => {};
  },
}));
vi.mock("../i18n", () => ({ default: { t: (key: string) => key } }));

const gitSkill = {
  id: "alpha", name: "alpha", source_type: "git", update_status: "update_available",
  targets: [], preset_ids: [], tags: [],
} as unknown as ManagedSkill;

beforeEach(() => {
  vi.useFakeTimers();
  mocks.listeners.clear();
  mocks.invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "get_managed_skills") return [gitSkill];
    if (cmd === "check_app_update") return { has_update: false };
    if (cmd === "batch_update_skills") return { refreshed: 0, held_back: ["alpha"], failed: [] };
    if (cmd === "get_settings" || cmd === "get_active_preset") return null;
    // Slow like the real one (~200 ms), so `loading` actually renders as true
    // between refreshes instead of being batched away.
    if (cmd === "get_projects") await new Promise((resolve) => setTimeout(resolve, 200));
    return [];
  });
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const calls = (cmd: string) => mocks.invoke.mock.calls.filter(([c]) => c === cmd).length;

async function advance(ms: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

// Every file-change event re-runs refreshAppData, which flips `loading`. The
// startup check must not come back with it: in-flight-only guarding re-ran the
// whole check-and-update round back to back for as long as files kept moving.
it("runs the startup skill update round once, not again after each file change", async () => {
  mount(
    <AppProvider>
      <div />
    </AppProvider>
  );
  await advance(300); // initial refresh settles, `loading` goes false
  await advance(3500);
  expect(calls("check_all_skill_updates")).toBe(1);
  expect(calls("batch_update_skills")).toBe(0); // auto_update_apply is off here

  // The first round has finished; now let the watcher fire a few times.
  for (let i = 0; i < 3; i++) {
    act(() => mocks.listeners.get("app-files-changed")?.());
    await advance(600); // the listener's debounce: refresh starts, `loading` true
    await advance(300); // refresh done, `loading` false
    await advance(3500);
  }
  expect(calls("get_projects")).toBeGreaterThan(3); // the refreshes did happen
  expect(calls("check_all_skill_updates")).toBe(1);
});

it("preserves a persisted non-first viewedPresetId while initial get_presets is in flight and clears it only if deleted after load", async () => {
  localStorage.setItem("skills-manager.viewedPresetId", "preset-two");
  let resolvePresets!: (list: Array<Record<string, unknown>>) => void;
  mocks.invoke.mockImplementation((cmd: string) => {
    if (cmd === "get_presets") {
      return new Promise((resolve) => {
        resolvePresets = resolve;
      });
    }
    if (cmd === "check_app_update") return Promise.resolve({ has_update: false });
    if (cmd === "get_settings") return Promise.resolve(null);
    return Promise.resolve([]);
  });

  function Probe() {
    const { viewedPreset } = useApp();
    return (
      <div data-testid="viewed-probe">
        {`${viewedPreset?.id ?? "none"}:${viewedPreset?.name ?? "loading"}`}
      </div>
    );
  }

  const node = mount(
    <AppProvider>
      <Probe />
    </AppProvider>
  );
  await act(async () => {});

  // Before get_presets resolves, persisted viewedPresetId in localStorage must NOT be wiped
  expect(node.querySelector('[data-testid="viewed-probe"]')?.textContent).toBe("none:loading");
  expect(localStorage.getItem("skills-manager.viewedPresetId")).toBe("preset-two");

  // Once get_presets resolves containing preset-two, viewedPreset resolves to preset-two
  await act(async () => {
    resolvePresets([
      { id: "preset-one", name: "One", description: null, icon: null, sort_order: 0, skill_count: 0, created_at: 0, updated_at: 0 },
      { id: "preset-two", name: "Two", description: null, icon: null, sort_order: 1, skill_count: 0, created_at: 0, updated_at: 0 },
    ]);
  });
  expect(node.querySelector('[data-testid="viewed-probe"]')?.textContent).toBe("preset-two:Two");
  expect(localStorage.getItem("skills-manager.viewedPresetId")).toBe("preset-two");
  localStorage.removeItem("skills-manager.viewedPresetId");
});
