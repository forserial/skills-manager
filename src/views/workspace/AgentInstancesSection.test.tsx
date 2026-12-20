// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../../test-utils/mount";
import type { DeploymentTargetRecord } from "../../lib/targetSyncApi";
import type { TargetPresetDriftReport } from "../../lib/presetBindingsApi";
import { AgentInstancesSection } from "./AgentInstancesSection";

const { invoke, toast } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn(), info: vi.fn() },
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../../context/AppContext", () => ({
  useOptionalApp: () => ({
    presets: [
      {
        id: "p-core",
        name: "Core",
        description: null,
        icon: null,
        sort_order: 0,
        skill_count: 2,
        created_at: 0,
        updated_at: 0,
      },
    ],
    managedSkills: [],
    refreshPresets: vi.fn(async () => {}),
    refreshManagedSkills: vi.fn(async () => {}),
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

const PROFILE_TARGET: DeploymentTargetRecord = {
  id: "instance:hermes:profile:work",
  kind: "agent_instance",
  agent_key: "hermes",
  instance_key: "profile:work",
  project_id: null,
  display_name: "Hermes (work)",
  skills_dir: "C:\\Users\\me\\.hermes\\profiles\\work\\skills",
  disabled_dir: null,
  recursive_scan: true,
  sync_mode_override: "copy",
  auto_link_identical: false,
  discovery_source: "hermes_profile",
  enabled: true,
  hidden: false,
  created_at: 1,
  updated_at: 2,
};

const WSL_OFFLINE_TARGET: DeploymentTargetRecord = {
  id: "instance:hermes:wsl:ubuntu",
  kind: "agent_instance",
  agent_key: "hermes",
  instance_key: "wsl:ubuntu",
  project_id: null,
  display_name: "Hermes WSL (ubuntu)",
  skills_dir: "\\\\wsl.localhost\\ubuntu\\home\\dev\\.hermes\\skills",
  disabled_dir: null,
  recursive_scan: true,
  sync_mode_override: "copy",
  auto_link_identical: false,
  discovery_source: "wsl",
  enabled: true,
  hidden: false,
  created_at: 1,
  updated_at: 2,
};

function makeDrift(target: DeploymentTargetRecord, offline: boolean): TargetPresetDriftReport {
  return {
    target_id: target.id,
    target_display_name: target.display_name,
    target_kind: "agent_instance",
    target_enabled: target.enabled,
    reachability: offline ? "offline" : "online",
    reachability_reason: offline ? "WSL distro stopped" : null,
    bound_presets: [{ id: "p-core", name: "Core" }],
    desired_count: 2,
    in_sync_count: 1,
    missing_count: 1,
    blocked_disabled_count: 0,
    blocked_foreign_count: 0,
    excluded_present_count: 0,
    excluded_absent_count: 0,
    ad_hoc_extra_count: 0,
    is_drifted: true,
    items: [{ skill_id: "s1", skill_name: "s1", status: "missing" }],
  };
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("AgentInstancesSection compact TargetPresetBindingsBar integration", () => {
  it("batches preset drift via a single get_all_target_preset_drifts call, renders compact bars, keeps offline WSL non-waking, and disables Sync when paused", async () => {
    let profileEnabled = true;
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_deployment_targets") {
        return [{ ...PROFILE_TARGET, enabled: profileEnabled }, WSL_OFFLINE_TARGET];
      }
      if (cmd === "get_all_target_preset_drifts") {
        return [
          makeDrift({ ...PROFILE_TARGET, enabled: profileEnabled }, false),
          makeDrift(WSL_OFFLINE_TARGET, true),
        ];
      }
      if (cmd === "set_deployment_target_enabled") {
        profileEnabled = Boolean(args?.enabled);
        return { ...PROFILE_TARGET, enabled: profileEnabled };
      }
      return null;
    });

    const node = mount(
      <MemoryRouter>
        <AgentInstancesSection agentKeyFilter="hermes" />
      </MemoryRouter>
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Single batched get_all_target_preset_drifts call; 0 per-card get_target_preset_drift calls (CODEX-W9-W3-18)
    expect(
      invoke.mock.calls.filter(([cmd]) => cmd === "get_all_target_preset_drifts")
    ).toHaveLength(1);
    expect(
      invoke.mock.calls.filter(([cmd]) => cmd === "get_target_preset_drift")
    ).toHaveLength(0);

    const profileBar = node.querySelector(
      `[data-testid="target-preset-bindings-bar-${PROFILE_TARGET.id}"]`
    );
    expect(profileBar).not.toBeNull();
    expect(
      profileBar!.querySelector<HTMLButtonElement>(
        `[data-testid="sync-presets-btn-${PROFILE_TARGET.id}"]`
      )!.disabled
    ).toBe(false);

    const wslBar = node.querySelector(
      `[data-testid="target-preset-bindings-bar-${WSL_OFFLINE_TARGET.id}"]`
    );
    expect(wslBar).not.toBeNull();
    expect(wslBar!.querySelector('[data-testid="drift-badge-offline"]')).not.toBeNull();
    expect(
      wslBar!.querySelector<HTMLButtonElement>(
        `[data-testid="sync-presets-btn-${WSL_OFFLINE_TARGET.id}"]`
      )!.disabled
    ).toBe(true);

    // Pausing an active instance emits preset-bindings-changed and disables Sync (AGY-W9-W3-4)
    const profileCard = node.querySelector<HTMLElement>(
      `[data-instance-target="${PROFILE_TARGET.id}"]`
    )!;
    const pauseSwitch = profileCard.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Pause target"]'
    )!;
    await act(async () => {
      pauseSwitch.click();
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(
      invoke.mock.calls.filter(([cmd]) => cmd === "get_all_target_preset_drifts").length
    ).toBeGreaterThanOrEqual(2);
    expect(
      invoke.mock.calls.filter(([cmd]) => cmd === "get_target_preset_drift")
    ).toHaveLength(0);
    expect(
      node.querySelector<HTMLButtonElement>(
        `[data-testid="sync-presets-btn-${PROFILE_TARGET.id}"]`
      )!.disabled
    ).toBe(true);
  });

  it("queries displayed bound and unbound targets in one batch and keeps unbound offline WSL targets truthful with Bind & Sync disabled (CODEX-W9-W3-18)", async () => {
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_deployment_targets") {
        return [PROFILE_TARGET, WSL_OFFLINE_TARGET];
      }
      if (cmd === "get_all_target_preset_drifts") {
        // Only when explicit targetIds are passed does the backend include unbound WSL targets!
        const ids = Array.isArray(args?.targetIds) ? (args.targetIds as string[]) : null;
        if (!ids) {
          return [makeDrift(PROFILE_TARGET, false)];
        }
        return [
          makeDrift(PROFILE_TARGET, false),
          {
            target_id: WSL_OFFLINE_TARGET.id,
            target_display_name: WSL_OFFLINE_TARGET.display_name,
            target_kind: "agent_instance",
            target_enabled: true,
            reachability: "offline_wsl",
            reachability_reason: "WSL distro ubuntu is stopped",
            bound_presets: [],
            desired_count: 0,
            in_sync_count: 0,
            missing_count: 0,
            blocked_disabled_count: 0,
            blocked_foreign_count: 0,
            excluded_present_count: 0,
            excluded_absent_count: 0,
            ad_hoc_extra_count: 2,
            is_drifted: false,
            items: [
              { skill_id: "s-a", skill_name: "skill-a", status: "ad_hoc_extra" },
              { skill_id: "s-b", skill_name: "skill-b", status: "ad_hoc_extra" },
            ],
          } satisfies TargetPresetDriftReport,
        ];
      }
      return null;
    });

    const node = mount(
      <MemoryRouter>
        <AgentInstancesSection agentKeyFilter="hermes" />
      </MemoryRouter>
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Exactly 1 batched drift call carrying displayed targetIds; 0 per-card drift calls
    const batchCalls = invoke.mock.calls.filter(([cmd]) => cmd === "get_all_target_preset_drifts");
    expect(batchCalls).toHaveLength(1);
    expect(batchCalls[0][1]).toEqual({
      targetIds: [PROFILE_TARGET.id, WSL_OFFLINE_TARGET.id],
    });
    expect(
      invoke.mock.calls.filter(([cmd]) => cmd === "get_target_preset_drift")
    ).toHaveLength(0);

    // Unbound offline WSL card shows Offline badge and +2 ad-hoc badge
    const wslBar = node.querySelector(
      `[data-testid="target-preset-bindings-bar-${WSL_OFFLINE_TARGET.id}"]`
    )!;
    expect(wslBar).not.toBeNull();
    expect(wslBar.querySelector('[data-testid="drift-badge-offline"]')?.textContent).toContain("Offline");
    expect(wslBar.querySelector('[data-testid="drift-badge-ad-hoc"]')?.textContent).toContain("+2 ad-hoc");

    // Bind & Sync Now is disabled while policy-only Bind Only remains available
    await act(async () => {
      wslBar
        .querySelector<HTMLButtonElement>(
          `[data-testid="bind-preset-picker-btn-${WSL_OFFLINE_TARGET.id}"]`
        )!
        .click();
    });
    expect(
      wslBar.querySelector<HTMLButtonElement>('[data-testid="bind-and-sync-p-core"]')!.disabled
    ).toBe(true);
    expect(
      wslBar.querySelector<HTMLButtonElement>('[data-testid="bind-only-p-core"]')!.disabled
    ).toBe(false);
  });
});
