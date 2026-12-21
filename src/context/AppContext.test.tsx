// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { mount, cleanup } from "../test-utils/mount";
import type { ManagedSkill } from "../lib/tauri";
import { dispatchCurationNotesChanged } from "../lib/curationApi";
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

it("loads hermesUsageSignals asynchronously without blocking initial paint and degrades cleanly to {} on error", async () => {
  let resolveUsage!: (value: Record<string, unknown>) => void;
  mocks.invoke.mockImplementation((cmd: string) => {
    if (cmd === "get_managed_skills") return Promise.resolve([gitSkill]);
    if (cmd === "get_hermes_usage_signals") {
      return new Promise((resolve) => {
        resolveUsage = resolve;
      });
    }
    if (cmd === "check_app_update") return Promise.resolve({ has_update: false });
    if (cmd === "get_settings" || cmd === "get_active_preset") return Promise.resolve(null);
    return Promise.resolve([]);
  });

  function Probe() {
    const { loading, managedSkills, hermesUsageSignals, refreshHermesUsageSignals } = useApp();
    return (
      <div>
        <span data-testid="loading">{String(loading)}</span>
        <span data-testid="skills">{managedSkills.length}</span>
        <span data-testid="uses">{hermesUsageSignals.alpha?.use_count ?? 0}</span>
        <button type="button" data-testid="reload-usage" onClick={() => void refreshHermesUsageSignals()}>
          reload
        </button>
      </div>
    );
  }

  const node = mount(
    <AppProvider>
      <Probe />
    </AppProvider>
  );
  await act(async () => {});

  // Initial managed skills finished loading while Hermes usage signals are still pending.
  expect(node.querySelector('[data-testid="loading"]')?.textContent).toBe("false");
  expect(node.querySelector('[data-testid="skills"]')?.textContent).toBe("1");
  expect(node.querySelector('[data-testid="uses"]')?.textContent).toBe("0");

  await act(async () => {
    resolveUsage({
      alpha: {
        use_count: 7,
        view_count: 12,
        last_used_at: "2026-12-20T00:00:00Z",
        last_used_at_ms: 1766188800000,
        profile_count: 2,
        sources: ["default", "work"],
      },
    });
  });
  expect(node.querySelector('[data-testid="uses"]')?.textContent).toBe("7");

  // Failure on refresh degrades gracefully to `{}` without crashing.
  const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
  mocks.invoke.mockImplementation((cmd: string) => {
    if (cmd === "get_hermes_usage_signals") return Promise.reject(new Error("offline"));
    return Promise.resolve([]);
  });
  await act(async () => {
    node.querySelector<HTMLButtonElement>('[data-testid="reload-usage"]')!.click();
  });
  expect(node.querySelector('[data-testid="uses"]')?.textContent).toBe("0");
  errSpy.mockRestore();
});

it("refreshes managedSkills on skill-scoped curation note changes and ignores pack/preset events", async () => {
  mocks.invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "get_managed_skills") return [{ ...gitSkill, curation_note: "backend note" }];
    if (cmd === "get_hermes_usage_signals") return {};
    if (cmd === "check_app_update") return { has_update: false };
    if (cmd === "get_settings" || cmd === "get_active_preset") return null;
    return [];
  });

  function Probe() {
    const { managedSkills } = useApp();
    return <span data-testid="note">{managedSkills[0]?.curation_note ?? ""}</span>;
  }

  const node = mount(
    <AppProvider>
      <Probe />
    </AppProvider>
  );
  await act(async () => {});

  const before = calls("get_managed_skills");

  await act(async () => {
    dispatchCurationNotesChanged({ scope: "pack", targetKey: "repo:github.com/a/b", note: "pack" });
    dispatchCurationNotesChanged({ scope: "preset", targetKey: "preset-1", note: "preset" });
  });
  expect(calls("get_managed_skills")).toBe(before);

  await act(async () => {
    dispatchCurationNotesChanged({ scope: "skill", targetKey: "alpha", note: "updated note" });
  });
  expect(calls("get_managed_skills")).toBe(before + 1);
  expect(node.querySelector('[data-testid="note"]')?.textContent).toBe("backend note");
});

it("never lets a delayed pre-save get_managed_skills response overwrite a newer skill curation note (CODEX-W10-W3-10)", async () => {
  const resolvers: Array<(skills: ManagedSkill[]) => void> = [];
  let fetchCount = 0;

  mocks.invoke.mockImplementation((cmd: string) => {
    if (cmd === "get_managed_skills") {
      fetchCount += 1;
      if (fetchCount === 1) {
        return Promise.resolve([{ ...gitSkill, curation_note: "Initial" }]);
      }
      return new Promise<ManagedSkill[]>((resolve) => {
        resolvers.push(resolve);
      });
    }
    if (cmd === "get_hermes_usage_signals") return Promise.resolve({});
    if (cmd === "check_app_update") return Promise.resolve({ has_update: false });
    if (cmd === "get_settings" || cmd === "get_active_preset") return Promise.resolve(null);
    return Promise.resolve([]);
  });

  function Probe() {
    const { managedSkills, refreshManagedSkills } = useApp();
    return (
      <div>
        <span data-testid="note">{managedSkills[0]?.curation_note ?? ""}</span>
        <button type="button" data-testid="trigger-refresh" onClick={() => void refreshManagedSkills()}>
          refresh
        </button>
      </div>
    );
  }

  const node = mount(
    <AppProvider>
      <Probe />
    </AppProvider>,
  );
  await act(async () => {});
  expect(node.querySelector('[data-testid="note"]')?.textContent).toBe("Initial");

  // Case 1: Slow pre-save fetch starts (resolvers[0]), then note is saved to "Saved New"
  // triggering post-save fetch (resolvers[1]). Pre-save fetch resolves FIRST -> must NOT regress!
  await act(async () => {
    node.querySelector<HTMLButtonElement>('[data-testid="trigger-refresh"]')!.click();
  });
  await act(async () => {
    dispatchCurationNotesChanged({ scope: "skill", targetKey: "alpha", note: "Saved New" });
  });
  expect(resolvers).toHaveLength(2);
  expect(node.querySelector('[data-testid="note"]')?.textContent).toBe("Saved New");

  await act(async () => {
    resolvers[0]([{ ...gitSkill, curation_note: "Old Pre-Save" }]);
  });
  expect(node.querySelector('[data-testid="note"]')?.textContent).toBe("Saved New");

  await act(async () => {
    resolvers[1]([{ ...gitSkill, curation_note: "Saved New" }]);
  });
  expect(node.querySelector('[data-testid="note"]')?.textContent).toBe("Saved New");

  // Case 2: Slow fetch starts (resolvers[2]), then note is saved to "Final Note" (resolvers[3]).
  // Post-save fetch resolves FIRST, then late pre-save fetch resolves -> late stale fetch is dropped!
  await act(async () => {
    node.querySelector<HTMLButtonElement>('[data-testid="trigger-refresh"]')!.click();
  });
  await act(async () => {
    dispatchCurationNotesChanged({ scope: "skill", targetKey: "alpha", note: "Final Note" });
  });
  expect(resolvers).toHaveLength(4);

  await act(async () => {
    resolvers[3]([{ ...gitSkill, curation_note: "Final Note" }]);
  });
  expect(node.querySelector('[data-testid="note"]')?.textContent).toBe("Final Note");

  await act(async () => {
    resolvers[2]([{ ...gitSkill, curation_note: "Very Stale" }]);
  });
  expect(node.querySelector('[data-testid="note"]')?.textContent).toBe("Final Note");
});

it("returns true from refreshManagedSkills on commit and false when get_managed_skills fails (CODEX-W10-W3-1)", async () => {
  let failReads = false;
  const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});

  mocks.invoke.mockImplementation((cmd: string) => {
    if (cmd === "get_managed_skills") {
      if (failReads) return Promise.reject(new Error("sqlite busy"));
      return Promise.resolve([gitSkill]);
    }
    if (cmd === "get_hermes_usage_signals") return Promise.resolve({});
    if (cmd === "check_app_update") return Promise.resolve({ has_update: false });
    if (cmd === "get_settings" || cmd === "get_active_preset") return Promise.resolve(null);
    return Promise.resolve([]);
  });

  const results: boolean[] = [];
  function Probe() {
    const { refreshManagedSkills, appError } = useApp();
    return (
      <div>
        <span data-testid="app-error">{appError ?? ""}</span>
        <button
          type="button"
          data-testid="run-refresh"
          onClick={() => {
            void refreshManagedSkills().then((committed) => {
              results.push(committed);
            });
          }}
        >
          refresh
        </button>
      </div>
    );
  }

  const node = mount(
    <AppProvider>
      <Probe />
    </AppProvider>,
  );
  await act(async () => {});

  await act(async () => {
    node.querySelector<HTMLButtonElement>('[data-testid="run-refresh"]')!.click();
  });
  expect(results).toEqual([true]);
  expect(node.querySelector('[data-testid="app-error"]')?.textContent).toBe("");

  failReads = true;
  await act(async () => {
    node.querySelector<HTMLButtonElement>('[data-testid="run-refresh"]')!.click();
  });
  expect(results).toEqual([true, false]);
  expect(node.querySelector('[data-testid="app-error"]')?.textContent).not.toBe("");
  errSpy.mockRestore();
});
