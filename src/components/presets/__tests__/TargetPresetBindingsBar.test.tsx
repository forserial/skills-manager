// @vitest-environment jsdom
import React, { act } from "react";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../../../test-utils/mount";
import type { ManagedSkill, Preset } from "../../../lib/tauri";
import type { TargetPresetDriftReport } from "../../../lib/presetBindingsApi";
import { TargetPresetBindingsBar } from "../TargetPresetBindingsBar";

const { invoke, toast, refreshPresets, refreshManagedSkills } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn(), info: vi.fn() },
  refreshPresets: vi.fn(async () => {}),
  refreshManagedSkills: vi.fn(async () => {}),
}));

const MOCK_PRESETS: Preset[] = [
  {
    id: "p-core",
    name: "Core",
    description: null,
    icon: null,
    sort_order: 0,
    skill_count: 2,
    direct_skill_count: 2,
    effective_skill_count: 2,
    created_at: 0,
    updated_at: 0,
  },
  {
    id: "p-work",
    name: "Work",
    description: null,
    icon: null,
    sort_order: 1,
    skill_count: 1,
    direct_skill_count: 1,
    effective_skill_count: 3,
    included_preset_ids: ["p-core"],
    created_at: 0,
    updated_at: 0,
  },
];

const MOCK_SKILLS: ManagedSkill[] = [];

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../../../context/AppContext", () => ({
  useOptionalApp: () => ({
    presets: MOCK_PRESETS,
    managedSkills: MOCK_SKILLS,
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

function LocationEcho() {
  const loc = useLocation();
  return <div data-testid="location-echo">{`${loc.pathname}${loc.search}`}</div>;
}

const DRIFT_REPORT: TargetPresetDriftReport = {
  target_id: "global:codex",
  target_display_name: "Codex Global",
  target_kind: "global_agent",
  target_enabled: true,
  reachability: "online",
  reachability_reason: null,
  bound_presets: [{ id: "p-core", name: "Core", icon: null }],
  desired_count: 2,
  in_sync_count: 1,
  missing_count: 1,
  blocked_disabled_count: 1,
  blocked_foreign_count: 0,
  excluded_present_count: 1,
  excluded_absent_count: 0,
  ad_hoc_extra_count: 1,
  is_drifted: true,
  items: [
    {
      skill_id: "s-ok",
      skill_name: "skill-ok",
      status: "in_sync",
    },
    {
      skill_id: "s-missing",
      skill_name: "skill-missing",
      status: "missing",
      supplied_by: [[{ id: "p-core", name: "Core" }]],
    },
    {
      skill_id: "s-excl",
      skill_name: "skill-excl",
      status: "excluded_present",
      exclusion_reason: "manual skip",
    },
    {
      skill_id: "s-blocked",
      skill_name: "skill-blocked",
      status: "blocked_disabled",
    },
    {
      skill_id: "s-extra",
      skill_name: "skill-extra",
      status: "ad_hoc_extra",
    },
  ],
};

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

describe("TargetPresetBindingsBar", () => {
  it("renders 7-state badges, expands drift/extras drawer, and performs bind, sync, exclude, unexclude, and adopt", async () => {
    let currentReport = DRIFT_REPORT;
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_target_preset_drift") return currentReport;
      if (cmd === "bind_preset_to_target") {
        return { binding: { target_id: "global:codex", preset_id: "p-work", created_at: 1, updated_at: 1 } };
      }
      if (cmd === "reconcile_target_presets") {
        return {
          ok: true,
          dry_run: false,
          target_id: "global:codex",
          target_display_name: "Codex Global",
          status: "reconciled",
          deployed: [{ skill_id: "s-missing", skill_name: "skill-missing", action: "deploy" }],
          undeployed: [],
          pruned: [],
          blocked: [],
          failed: [],
        };
      }
      if (cmd === "set_target_skill_exclusion") {
        return { target_id: "global:codex", skill_id: "s-excl", excluded: false };
      }
      if (cmd === "add_skill_to_preset") return undefined;
      return null;
    });

    const view = mount(
      <MemoryRouter initialEntries={["/global-workspace/codex"]}>
        <Routes>
          <Route
            path="*"
            element={
              <>
                <TargetPresetBindingsBar targetId="global:codex" />
                <LocationEcho />
              </>
            }
          />
        </Routes>
      </MemoryRouter>
    );
    await flush();

    expect(view.querySelector('[data-testid="bound-preset-pill-p-core"]')?.textContent).toContain("Core");
    expect(view.querySelector('[data-testid="drift-badge-missing"]')?.textContent).toContain("1 missing");
    expect(view.querySelector('[data-testid="drift-badge-excluded-present"]')?.textContent).toContain("1 excluded deployed");
    expect(view.querySelector('[data-testid="drift-badge-blocked"]')?.textContent).toContain("1 blocked");
    expect(view.querySelector('[data-testid="drift-badge-ad-hoc"]')?.textContent).toContain("+1 ad-hoc");

    // Additive Sync preserves ad-hoc extras (`pruneExtras: false`).
    const syncBtn = view.querySelector<HTMLButtonElement>('[data-testid="sync-presets-btn-global:codex"]')!;
    await act(async () => syncBtn.click());
    await flush();
    expect(invoke).toHaveBeenCalledWith("reconcile_target_presets", {
      targetId: "global:codex",
      pruneExtras: false,
      allowDiscardCopyEdits: false,
      dryRun: false,
    });

    // Bind unbound preset with inherited count hint.
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="bind-preset-picker-btn-global:codex"]')!.click();
    });
    expect(view.textContent).toContain("3 (+2 inherited)");
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="bind-only-p-work"]')!.click();
    });
    await flush();
    expect(invoke).toHaveBeenCalledWith("bind_preset_to_target", {
      targetId: "global:codex",
      presetId: "p-work",
      reconcileNow: false,
    });

    // Open drawer and exercise Unexclude, Exclude on blocked, Adopt ad-hoc extra.
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="toggle-drift-drawer-global:codex"]')!.click();
    });
    expect(view.textContent).toContain("via Core");

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="unexclude-skill-s-excl"]')!.click();
    });
    await flush();
    expect(invoke).toHaveBeenCalledWith("set_target_skill_exclusion", {
      targetId: "global:codex",
      skillId: "s-excl",
      excluded: false,
      reason: null,
      reconcileNow: true,
    });

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="exclude-blocked-skill-s-blocked"]')!.click();
    });
    await flush();
    expect(invoke).toHaveBeenCalledWith("set_target_skill_exclusion", {
      targetId: "global:codex",
      skillId: "s-blocked",
      excluded: true,
      reason: null,
      reconcileNow: false,
    });

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="adopt-extra-skill-s-extra"]')!.click();
    });
    await flush();
    expect(invoke).toHaveBeenCalledWith("add_skill_to_preset", {
      skillId: "s-extra",
      presetId: "p-core",
    });

    // Effective Load deep link navigates to /effective-load?target=...
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="bindings-effective-load-btn-global:codex"]')!.click();
    });
    expect(view.querySelector('[data-testid="location-echo"]')?.textContent).toBe(
      "/effective-load?target=global%3Acodex"
    );

    // Clean in-sync with excluded_absent shows "(E excluded)"
    currentReport = {
      ...DRIFT_REPORT,
      in_sync_count: 2,
      desired_count: 2,
      missing_count: 0,
      blocked_disabled_count: 0,
      excluded_present_count: 0,
      excluded_absent_count: 1,
      ad_hoc_extra_count: 0,
      is_drifted: false,
      items: [],
    };
    await act(async () => {
      window.dispatchEvent(new CustomEvent("skills-manager:preset-bindings-changed"));
    });
    await flush();
    expect(view.querySelector('[data-testid="drift-badge-in-sync"]')?.textContent).toContain(
      "2/2 in sync (1 excluded)"
    );
  });

  it("handles smart unbind copy-edit block with retry allowDiscardCopyEdits and offline disable", async () => {
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_target_preset_drift") return DRIFT_REPORT;
      if (cmd === "unbind_preset_from_target") {
        if (!args?.allowDiscardCopyEdits) {
          return {
            ok: false,
            dry_run: false,
            target_id: "global:codex",
            preset_id: "p-core",
            keep_deployed: false,
            was_bound: true,
            status: "partial",
            binding_retained: true,
            undeployed_skill_ids: [],
            preserved_shared_skill_ids: [],
            blocked: [
              {
                skill_id: "s-ok",
                skill_name: "skill-ok",
                action: "blocked_conflict",
                message: "Unpushed copy edits detected",
                discardable_copy_edits: true,
              },
            ],
            failed: [],
          };
        }
        return {
          ok: true,
          dry_run: false,
          target_id: "global:codex",
          preset_id: "p-core",
          keep_deployed: false,
          was_bound: true,
          status: "ok",
          binding_retained: false,
          undeployed_skill_ids: ["s-ok"],
          preserved_shared_skill_ids: [],
          blocked: [],
          failed: [],
        };
      }
      return null;
    });

    const view = mount(
      <MemoryRouter>
        <TargetPresetBindingsBar targetId="global:codex" />
      </MemoryRouter>
    );
    await flush();

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="unbind-preset-trigger-p-core"]')!.click();
    });
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="unbind-smart-btn"]')!.click();
    });
    await flush();

    expect(view.querySelector('[data-testid="unbind-blocked-warning"]')?.textContent).toContain(
      "Unpushed copy edits detected"
    );

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="unbind-retry-discard-btn"]')!.click();
    });
    await flush();

    expect(invoke).toHaveBeenCalledWith("unbind_preset_from_target", {
      targetId: "global:codex",
      presetId: "p-core",
      keepDeployed: false,
      allowDiscardCopyEdits: true,
      dryRun: false,
    });
    expect(view.querySelector('[data-testid="unbind-blocked-warning"]')).toBeNull();
  });

  it("shows Offline badge and disables Sync without waking offline targets", async () => {
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_target_preset_drift") {
        return {
          ...DRIFT_REPORT,
          target_id: "instance:hermes:wsl:ubuntu",
          reachability: "offline",
          reachability_reason: "WSL distro is stopped",
        };
      }
      return null;
    });

    const view = mount(
      <MemoryRouter>
        <TargetPresetBindingsBar targetId="instance:hermes:wsl:ubuntu" compact />
      </MemoryRouter>
    );
    await flush();

    expect(view.querySelector('[data-testid="drift-badge-offline"]')?.textContent).toContain("Offline");
    const syncBtn = view.querySelector<HTMLButtonElement>(
      '[data-testid="sync-presets-btn-instance:hermes:wsl:ubuntu"]'
    )!;
    expect(syncBtn.disabled).toBe(true);
  });

  it("clears state on targetId switch, drops delayed responses from target A, and validates adoptPresetChoice against target B", async () => {
    let resolveTargetA!: (value: TargetPresetDriftReport) => void;
    const reportA: TargetPresetDriftReport = {
      ...DRIFT_REPORT,
      target_id: "global:target-a",
      target_display_name: "Target A",
      bound_presets: [
        { id: "p-core", name: "Core", icon: null },
        { id: "p-work", name: "Work", icon: null },
      ],
      items: [{ skill_id: "s-extra", skill_name: "skill-extra", status: "ad_hoc_extra" }],
      ad_hoc_extra_count: 1,
      missing_count: 0,
      blocked_disabled_count: 0,
      excluded_present_count: 0,
    };
    const reportB: TargetPresetDriftReport = {
      ...DRIFT_REPORT,
      target_id: "global:target-b",
      target_display_name: "Target B",
      bound_presets: [{ id: "p-core", name: "Core", icon: null }],
      items: [{ skill_id: "s-extra", skill_name: "skill-extra", status: "ad_hoc_extra" }],
      ad_hoc_extra_count: 1,
      missing_count: 0,
      blocked_disabled_count: 0,
      excluded_present_count: 0,
    };

    let targetAFetchCount = 0;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_target_preset_drift") {
        if (args?.targetId === "global:target-a") {
          targetAFetchCount += 1;
          if (targetAFetchCount === 1) return Promise.resolve(reportA);
          return new Promise<TargetPresetDriftReport>((resolve) => {
            resolveTargetA = resolve;
          });
        }
        if (args?.targetId === "global:target-b") return Promise.resolve(reportB);
      }
      if (cmd === "add_skill_to_preset") return Promise.resolve(null);
      return Promise.resolve(null);
    });

    function Harness() {
      const [tid, setTid] = React.useState("global:target-a");
      return (
        <MemoryRouter>
          <button
            type="button"
            data-testid="harness-switch-target-b"
            onClick={() => setTid("global:target-b")}
          >
            switch
          </button>
          <TargetPresetBindingsBar targetId={tid} />
        </MemoryRouter>
      );
    }

    const view = mount(<Harness />);
    await flush();

    // Select p-work in Target A's adopt dropdown and trigger a slow refresh on A
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="toggle-drift-drawer-global:target-a"]')!.click();
    });
    const selectA = view.querySelector<HTMLSelectElement>("select")!;
    await act(async () => {
      selectA.value = "p-work";
      selectA.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {
      window.dispatchEvent(new CustomEvent("skills-manager:preset-bindings-changed"));
    });

    // Switch to Target B before A's delayed refresh settles
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="harness-switch-target-b"]')!.click();
    });
    await flush();

    // Now resolve stale Target A response — it must be ignored
    await act(async () => {
      resolveTargetA(reportA);
    });
    await flush();

    expect(view.querySelector('[data-testid="bound-preset-pill-p-work"]')).toBeNull();
    expect(view.querySelector('[data-testid="drift-extras-drawer-global:target-b"]')).toBeNull();

    // Open Target B drawer and adopt — must use p-core (bound on B), never stale p-work from A
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="toggle-drift-drawer-global:target-b"]')!.click();
    });
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="adopt-extra-skill-s-extra"]')!.click();
    });
    await flush();
    expect(invoke).toHaveBeenCalledWith("add_skill_to_preset", {
      skillId: "s-extra",
      presetId: "p-core",
    });
  });

  it("renders themed error strip with Retry on drift load failure and dismisses bind picker on Escape and outside click", async () => {
    let failOnce = true;
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_target_preset_drift") {
        if (failOnce) {
          failOnce = false;
          throw new Error("sqlite busy");
        }
        return DRIFT_REPORT;
      }
      return null;
    });

    const view = mount(
      <MemoryRouter>
        <TargetPresetBindingsBar targetId="global:codex" />
      </MemoryRouter>
    );
    await flush();

    const errBar = view.querySelector('[data-testid="target-bindings-error-global:codex"]');
    expect(errBar).not.toBeNull();
    expect(errBar!.textContent).toContain("sqlite busy");

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="target-bindings-retry-global:codex"]')!.click();
    });
    await flush();

    expect(view.querySelector('[data-testid="target-preset-bindings-bar-global:codex"]')).not.toBeNull();

    // Open picker and close via Escape
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="bind-preset-picker-btn-global:codex"]')!.click();
    });
    expect(view.querySelector('[data-testid="bind-preset-popover-global:codex"]')).not.toBeNull();
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(view.querySelector('[data-testid="bind-preset-popover-global:codex"]')).toBeNull();

    // Open picker again and close via outside mousedown
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="bind-preset-picker-btn-global:codex"]')!.click();
    });
    expect(view.querySelector('[data-testid="bind-preset-popover-global:codex"]')).not.toBeNull();
    await act(async () => {
      document.body.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
    });
    expect(view.querySelector('[data-testid="bind-preset-popover-global:codex"]')).toBeNull();

    // Drawer blocked_disabled item uses accurate per-target copy ("Disabled on this target")
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="toggle-drift-drawer-global:codex"]')!.click();
    });
    expect(view.textContent).toContain("Disabled on this target");
    expect(view.textContent).not.toContain("Disabled in library");
  });

  it("surfaces warning toasts and reasons on ok:false sync, partial bind+sync, and non-conflict unbind error", async () => {
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_target_preset_drift") return DRIFT_REPORT;
      if (cmd === "reconcile_target_presets") {
        return {
          ok: false,
          dry_run: false,
          target_id: "global:codex",
          target_display_name: "Codex Global",
          status: "target_offline",
          status_reason: "Target directory is unreachable",
          deployed: [],
          undeployed: [],
          pruned: [],
          blocked: [],
          failed: [],
        };
      }
      if (cmd === "bind_preset_to_target") {
        return {
          binding: { target_id: "global:codex", preset_id: "p-work", created_at: 1, updated_at: 1 },
          reconcile: {
            ok: false,
            dry_run: false,
            target_id: "global:codex",
            target_display_name: "Codex Global",
            status: "target_disabled",
            status_reason: "Target was paused",
            deployed: [],
            undeployed: [],
            pruned: [],
            blocked: [],
            failed: [],
          },
        };
      }
      if (cmd === "unbind_preset_from_target") {
        return {
          ok: false,
          dry_run: false,
          target_id: "global:codex",
          preset_id: "p-core",
          keep_deployed: false,
          was_bound: true,
          status: "error",
          status_reason: "Permission denied deleting file",
          binding_retained: true,
          undeployed_skill_ids: ["s-ok"],
          undeployed_paths: ["/p/s-ok"],
          preserved_shared_skill_ids: ["s-shared"],
          blocked: [],
          failed: [
            {
              skill_id: "s-locked",
              skill_name: "skill-locked",
              action: "undeploy",
              message: "EACCES",
            },
          ],
        };
      }
      return null;
    });

    const view = mount(
      <MemoryRouter>
        <TargetPresetBindingsBar targetId="global:codex" />
      </MemoryRouter>
    );
    await flush();

    // 1. Sync returning ok: false (target_offline) warns and never toasts success
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="sync-presets-btn-global:codex"]')!.click();
    });
    await flush();
    expect(toast.success).not.toHaveBeenCalled();
    expect(toast.warning).toHaveBeenCalledWith(
      expect.stringContaining("Target directory is unreachable")
    );
    expect(view.querySelector('[data-testid="sync-status-reason"]')?.textContent).toContain(
      "Target directory is unreachable"
    );

    // 2. Bind & Sync where policy saved but reconcile failed warns instead of claiming synced
    toast.warning.mockClear();
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="bind-preset-picker-btn-global:codex"]')!.click();
    });
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="bind-and-sync-p-work"]')!.click();
    });
    await flush();
    expect(toast.success).not.toHaveBeenCalled();
    expect(toast.warning).toHaveBeenCalledWith(expect.stringContaining("Target was paused"));

    // 3. Unbind failing with I/O error renders failed items, partial summary, and safe retry (NOT discard copy edits)
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="unbind-preset-trigger-p-core"]')!.click();
    });
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="unbind-smart-btn"]')!.click();
    });
    await flush();

    expect(view.querySelector('[data-testid="unbind-blocked-warning"]')?.textContent).toContain(
      "Removal could not complete"
    );
    expect(view.querySelector('[data-testid="unbind-partial-summary"]')?.textContent).toContain(
      "Already removed: 1"
    );
    expect(view.querySelector('[data-testid="unbind-blocked-warning"]')?.textContent).toContain(
      "skill-locked"
    );
    expect(view.querySelector('[data-testid="unbind-retry-discard-btn"]')).toBeNull();
    expect(view.querySelector('[data-testid="unbind-retry-safe-btn"]')).not.toBeNull();
  });

  it("skips per-target drift fetches when driven via externalReport batched mode", async () => {
    const onRequestRefresh = vi.fn();
    const view = mount(
      <MemoryRouter>
        <TargetPresetBindingsBar
          targetId="global:codex"
          externalReport={DRIFT_REPORT}
          externalLoading={false}
          externalError={null}
          onRequestRefresh={onRequestRefresh}
        />
      </MemoryRouter>
    );
    await flush();

    expect(invoke).not.toHaveBeenCalledWith("get_target_preset_drift", expect.anything());
    expect(view.querySelector('[data-testid="bound-preset-pill-p-core"]')?.textContent).toContain("Core");
  });

  it("hides Retry & Discard Copy Edits when blocked_conflict is an external-owner slot conflict (CODEX-W9-W3-3)", async () => {
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_target_preset_drift") return DRIFT_REPORT;
      if (cmd === "unbind_preset_from_target") {
        return {
          ok: false,
          dry_run: false,
          target_id: "global:codex",
          preset_id: "p-core",
          keep_deployed: false,
          was_bound: true,
          status: "partial",
          status_reason: "Binding retained because one or more exclusive placements could not be removed",
          binding_retained: true,
          undeployed_skill_ids: [],
          undeployed_paths: [],
          preserved_shared_skill_ids: [],
          blocked: [
            {
              skill_id: "s-ext",
              skill_name: "skill-ext",
              action: "blocked_conflict",
              message: "Slot is marked ExternalOwned on sibling target",
              discardable_copy_edits: false,
            },
          ],
          failed: [],
        };
      }
      return null;
    });

    const view = mount(
      <MemoryRouter>
        <TargetPresetBindingsBar targetId="global:codex" />
      </MemoryRouter>
    );
    await flush();

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="unbind-preset-trigger-p-core"]')!.click();
    });
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="unbind-smart-btn"]')!.click();
    });
    await flush();

    const warning = view.querySelector('[data-testid="unbind-blocked-warning"]');
    expect(warning?.textContent).toContain("protected or externally owned slot");
    expect(warning?.textContent).not.toContain("protect local edits");
    expect(view.querySelector('[data-testid="unbind-retry-discard-btn"]')).toBeNull();
    expect(view.querySelector('[data-testid="unbind-retry-safe-btn"]')).not.toBeNull();
    expect(view.querySelector('[data-testid="unbind-policy-only-btn"]')).not.toBeNull();
  });
});
