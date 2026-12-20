// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { DeploymentTargetRecord } from "../lib/targetSyncApi";
import { onOpenSyncInbox } from "../components/sync-inbox/inboxEvents";
import { notifyPresetBindingsChanged } from "../lib/presetStatus";
import { WorkspaceView } from "./WorkspaceView";
import { CODING_WORKSPACE_CONFIG, LOBSTER_WORKSPACE_CONFIG } from "./workspaceConfigs";

const { invoke, toast, refreshManagedSkills, mockAppState } = vi.hoisted(() => {
  const refreshManagedSkills = vi.fn(async () => {});
  const mockAppState = {
    tools: [
      {
        key: "hermes",
        display_name: "Hermes Agent",
        installed: true,
        skills_dir: "C:\\Users\\me\\AppData\\Local\\hermes\\skills",
        enabled: true,
        is_custom: false,
        has_path_override: false,
        project_relative_skills_dir: ".hermes/skills",
        has_project_path_override: false,
        category: "lobster" as "lobster" | "coding",
        icon: null,
      },
      {
        key: "codex",
        display_name: "Codex",
        installed: true,
        skills_dir: "C:\\Users\\me\\.codex\\skills",
        enabled: true,
        is_custom: false,
        has_path_override: false,
        project_relative_skills_dir: ".codex/skills",
        has_project_path_override: false,
        category: "coding" as "lobster" | "coding",
        icon: null,
      },
    ],
    managedSkills: [] as Array<Record<string, unknown>>,
    presets: [] as Array<Record<string, unknown>>,
    refreshManagedSkills,
    refreshTools: vi.fn(async () => {}),
  };
  return {
    invoke: vi.fn(),
    toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn(), info: vi.fn() },
    refreshManagedSkills,
    mockAppState,
  };
});

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => ({
  useApp: () => mockAppState,
  useOptionalApp: () => mockAppState,
}));
vi.mock("react-i18next", () => {
  const t = (key: string, opts?: Record<string, unknown>) =>
    typeof opts?.defaultValue === "string"
      ? opts.defaultValue.replace(/\{\{(\w+)\}\}/g, (_, k) => String(opts[k] ?? ""))
      : key;
  return { useTranslation: () => ({ t }) };
});

const CADENCE_PROFILE: DeploymentTargetRecord = {
  id: "instance:hermes:profile:cadence",
  kind: "agent_instance",
  agent_key: "hermes",
  instance_key: "profile:cadence",
  project_id: null,
  display_name: "Hermes (Cadence)",
  skills_dir: "C:\\Users\\me\\AppData\\Local\\hermes\\profiles\\cadence\\skills",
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

const HIDDEN_PROFILE: DeploymentTargetRecord = {
  ...CADENCE_PROFILE,
  id: "instance:hermes:profile:local-worker",
  instance_key: "profile:local-worker",
  display_name: "Hermes (Local Worker)",
  skills_dir: "C:\\Users\\me\\AppData\\Local\\hermes\\profiles\\local-worker\\skills",
  hidden: true,
};

function findButton(root: ParentNode, text: string): HTMLButtonElement {
  const match = Array.from(root.querySelectorAll("button")).find((btn) =>
    btn.textContent?.includes(text)
  );
  if (!match) throw new Error(`Button "${text}" not found in ${root.textContent}`);
  return match;
}

beforeEach(() => {
  vi.clearAllMocks();
  mockAppState.managedSkills = [];
  mockAppState.presets = [];
});

afterEach(() => {
  cleanup();
});

describe("WorkspaceView Hermes profiles & agent instances", () => {
  it("lists profiles, links identical copies, toggles auto-link & enable, and opens filtered inbox", async () => {
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_global_local_skills") return [];
      if (cmd === "list_deployment_targets") {
        return args?.includeHidden ? [CADENCE_PROFILE, HIDDEN_PROFILE] : [CADENCE_PROFILE];
      }
      if (cmd === "link_identical_for_target") {
        return {
          ok: true,
          dry_run: false,
          linked: [
            {
              target_id: CADENCE_PROFILE.id,
              target_display_name: CADENCE_PROFILE.display_name,
              relative_path: "grill-me",
              target_path: "C:\\...\\grill-me",
            },
          ],
          skipped_bundled_or_hub: [
            {
              target_id: CADENCE_PROFILE.id,
              target_display_name: CADENCE_PROFILE.display_name,
              relative_path: "hermes-agent",
              target_path: "C:\\...\\hermes-agent",
            },
          ],
          skipped_diverged: [],
          skipped_unsupported_target: [],
          failed: [],
        };
      }
      if (cmd === "set_target_auto_link_identical") {
        return { ...CADENCE_PROFILE, auto_link_identical: Boolean(args?.enabled) };
      }
      if (cmd === "set_deployment_target_enabled") {
        return { ...CADENCE_PROFILE, enabled: Boolean(args?.enabled) };
      }
      if (cmd === "discover_hermes_profiles") {
        return [CADENCE_PROFILE];
      }
      if (cmd === "scan_all_deployment_targets") {
        return [
          {
            target_id: CADENCE_PROFILE.id,
            display_name: CADENCE_PROFILE.display_name,
            kind: "agent_instance",
            agent_key: "hermes",
            complete: true,
            skipped_offline: false,
            tracked_deployments: 10,
            reconciled_symlinks: 0,
            agent_authored_count: 1,
            vendor_bundled_count: 11,
            vendor_bundled_edited_count: 0,
            library_match_count: 13,
            library_diverged_count: 38,
            third_party_count: 0,
            pruned_entries: 0,
          },
        ];
      }
      return {};
    });

    const onInboxOpen = vi.fn();
    const unsub = onOpenSyncInbox(onInboxOpen);

    const node = mount(
      <MemoryRouter initialEntries={["/lobster-workspace"]}>
        <Routes>
          <Route
            path="/lobster-workspace"
            element={<WorkspaceView config={LOBSTER_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    const card = node.querySelector<HTMLElement>(
      `[data-instance-target="${CADENCE_PROFILE.id}"]`
    )!;
    expect(card).not.toBeNull();
    expect(card.textContent).toContain("Hermes (Cadence)");
    expect(node.querySelector(`[data-instance-target="${HIDDEN_PROFILE.id}"]`)).toBeNull();

    // 1-click Link Identical Copies
    await act(async () => {
      findButton(card, "Link Identical Copies").click();
    });
    expect(invoke).toHaveBeenCalledWith("link_identical_for_target", {
      targetId: CADENCE_PROFILE.id,
      dryRun: false,
    });
    expect(refreshManagedSkills).toHaveBeenCalled();
    expect(toast.success).toHaveBeenCalledWith(
      expect.stringContaining("Linked 1 identical copy(ies)")
    );

    // Per-profile Auto-link identical skills toggle
    const autoLinkSwitch = card.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Auto-link identical skills"]'
    )!;
    await act(async () => {
      autoLinkSwitch.click();
    });
    expect(invoke).toHaveBeenCalledWith("set_target_auto_link_identical", {
      targetId: CADENCE_PROFILE.id,
      enabled: true,
    });

    // Open Inbox pre-filtered to this profile target
    await act(async () => {
      findButton(card, "Open Inbox").click();
    });
    expect(onInboxOpen).toHaveBeenCalledWith({ targetId: CADENCE_PROFILE.id });

    // Discover Hermes Profiles & Scan
    await act(async () => {
      findButton(node, "Discover Hermes Profiles & Scan").click();
    });
    expect(invoke).toHaveBeenCalledWith("discover_hermes_profiles");
    expect(invoke).toHaveBeenCalledWith("scan_all_deployment_targets", {
      includeHidden: false,
    });

    // Toggle Show hidden profiles
    const showHiddenCheckbox = node.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    await act(async () => {
      showHiddenCheckbox.click();
    });
    expect(
      node.querySelector(`[data-instance-target="${HIDDEN_PROFILE.id}"]`)
    ).not.toBeNull();

    // Open Add Instance / WSL Path dialog and register a WSL target
    await act(async () => {
      findButton(node, "Add Instance / WSL Path").click();
    });
    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
    expect(dialog).not.toBeNull();
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    const instanceInput = dialog.querySelector<HTMLInputElement>("#instance-name")!;
    const dirInput = dialog.querySelector<HTMLInputElement>("#instance-skills-dir")!;
    const displayInput = dialog.querySelector<HTMLInputElement>("#instance-display-name")!;
    await act(async () => {
      setter.call(instanceInput, "wsl:openclaw");
      instanceInput.dispatchEvent(new Event("input", { bubbles: true }));
      setter.call(dirInput, "\\\\wsl.localhost\\openclaw\\home\\openclaw\\.hermes\\skills");
      dirInput.dispatchEvent(new Event("input", { bubbles: true }));
      setter.call(displayInput, "Hermes (openclaw)");
      displayInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      findButton(dialog, "Add Instance").click();
    });
    expect(invoke).toHaveBeenCalledWith("register_agent_instance_target", {
      agentKey: "hermes",
      instanceKey: "wsl:openclaw",
      displayName: "Hermes (openclaw)",
      skillsDir: "\\\\wsl.localhost\\openclaw\\home\\openclaw\\.hermes\\skills",
      recursiveScan: true,
      syncModeOverride: "copy",
    });

    unsub();
  }, 15_000);

  it("ignores stale out-of-order showHidden responses, reports incomplete/stale scans truthfully, refreshes managedSkills on pause, and detects all WSL UNC spellings", async () => {
    const listResolvers: Array<{ includeHidden: boolean; resolve: (rows: DeploymentTargetRecord[]) => void }> = [];

    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_global_local_skills") return Promise.resolve([]);
      if (cmd === "list_deployment_targets") {
        return new Promise<DeploymentTargetRecord[]>((resolve) => {
          listResolvers.push({ includeHidden: Boolean(args?.includeHidden), resolve });
        });
      }
      if (cmd === "set_deployment_target_enabled") {
        return Promise.resolve({ ...CADENCE_PROFILE, enabled: Boolean(args?.enabled) });
      }
      if (cmd === "scan_deployment_target") {
        return Promise.resolve({
          target_id: CADENCE_PROFILE.id,
          display_name: CADENCE_PROFILE.display_name,
          kind: "agent_instance",
          agent_key: "hermes",
          complete: false,
          skipped_offline: false,
          skip_reason: "stale_scan_epoch",
          tracked_deployments: 0,
          reconciled_symlinks: 0,
          agent_authored_count: 0,
          vendor_bundled_count: 0,
          vendor_bundled_edited_count: 0,
          library_match_count: 0,
          library_diverged_count: 0,
          third_party_count: 0,
          pruned_entries: 0,
        });
      }
      if (cmd === "register_agent_instance_target") {
        return Promise.resolve({ ...CADENCE_PROFILE, id: "instance:hermes:wsl:ubuntu" });
      }
      return Promise.resolve({});
    });

    const node = mount(
      <MemoryRouter initialEntries={["/lobster-workspace"]}>
        <Routes>
          <Route
            path="/lobster-workspace"
            element={<WorkspaceView config={LOBSTER_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    // Resolve initial load (includeHidden: false).
    await act(async () => {
      listResolvers[0].resolve([CADENCE_PROFILE]);
    });
    expect(node.querySelector(`[data-instance-target="${CADENCE_PROFILE.id}"]`)).not.toBeNull();

    // Rapidly toggle Show Hidden ON (slow request #1) then OFF (fast request #2).
    const showHiddenCheckbox = node.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    await act(async () => {
      showHiddenCheckbox.click();
    });
    await act(async () => {
      showHiddenCheckbox.click();
    });

    const slowHiddenReq = listResolvers.find((r) => r.includeHidden)!;
    const fastVisibleReq = listResolvers[listResolvers.length - 1];
    expect(fastVisibleReq.includeHidden).toBe(false);

    // Resolve fastVisibleReq FIRST, then slowHiddenReq SECOND.
    await act(async () => {
      fastVisibleReq.resolve([CADENCE_PROFILE]);
    });
    await act(async () => {
      slowHiddenReq.resolve([CADENCE_PROFILE, HIDDEN_PROFILE]);
    });
    // Hidden profile must NOT appear after Show Hidden was turned off!
    expect(node.querySelector(`[data-instance-target="${HIDDEN_PROFILE.id}"]`)).toBeNull();

    // Pause target -> must call refreshManagedSkills() (AGY-W3-3).
    refreshManagedSkills.mockClear();
    const card = node.querySelector<HTMLElement>(`[data-instance-target="${CADENCE_PROFILE.id}"]`)!;
    const pauseSwitch = card.querySelector<HTMLButtonElement>('button[role="switch"][aria-label="Pause target"]')!;
    await act(async () => {
      pauseSwitch.click();
    });
    expect(refreshManagedSkills).toHaveBeenCalledTimes(1);

    // Enable again to test incomplete/stale scan reporting (CODEX-W3-14).
    const enableSwitch = card.querySelector<HTMLButtonElement>('button[role="switch"][aria-label="Enable target"]')!;
    await act(async () => {
      enableSwitch.click();
    });
    await act(async () => {
      findButton(card, "Scan").click();
    });
    expect(toast.warning).toHaveBeenCalledWith(
      expect.stringContaining("Scan incomplete for Hermes (Cadence)")
    );
    expect(toast.success).not.toHaveBeenCalledWith(expect.stringContaining("Scanned Hermes (Cadence)"));

    // Forward-slash / verbatim WSL UNC path in AddInstanceDialog forces copy mode (CODEX-W3-9).
    await act(async () => {
      findButton(node, "Add Instance / WSL Path").click();
    });
    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    const instanceInput = dialog.querySelector<HTMLInputElement>("#instance-name")!;
    const dirInput = dialog.querySelector<HTMLInputElement>("#instance-skills-dir")!;
    await act(async () => {
      setter.call(instanceInput, "wsl:ubuntu");
      instanceInput.dispatchEvent(new Event("input", { bubbles: true }));
      setter.call(dirInput, "//?/UNC/wsl$/Ubuntu/home/me/.hermes/skills");
      dirInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(dialog.querySelector<HTMLSelectElement>("#instance-sync-mode")!.disabled).toBe(true);
    await act(async () => {
      findButton(dialog, "Add Instance").click();
    });
    expect(invoke).toHaveBeenCalledWith("register_agent_instance_target", {
      agentKey: "hermes",
      instanceKey: "wsl:ubuntu",
      displayName: "hermes (wsl:ubuntu)",
      skillsDir: "//?/UNC/wsl$/Ubuntu/home/me/.hermes/skills",
      recursiveScan: true,
      syncModeOverride: "copy",
    });
  });

  it("supports opt-in non-waking WSL discovery, deep-links into /effective-load, and filters cached hidden rows when Show Hidden reload rejects (sm-3lz)", async () => {
    const wslTarget: DeploymentTargetRecord = {
      ...CADENCE_PROFILE,
      id: "instance:hermes:wsl:openclaw:openclaw",
      instance_key: "wsl:openclaw:openclaw",
      display_name: "Hermes (openclaw)",
      skills_dir: "\\\\wsl.localhost\\openclaw\\home\\openclaw\\.hermes\\skills",
      discovery_source: "wsl_probe",
    };

    let listCallCount = 0;
    let rejectNextVisibleOnly = false;
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_global_local_skills") return [];
      if (cmd === "list_deployment_targets") {
        listCallCount += 1;
        if (!args?.includeHidden && rejectNextVisibleOnly) {
          throw new Error("temporary db busy");
        }
        return args?.includeHidden ? [CADENCE_PROFILE, HIDDEN_PROFILE] : [CADENCE_PROFILE];
      }
      if (cmd === "discover_wsl_targets") {
        return {
          dry_run: false,
          running_distros: ["openclaw"],
          skipped_infra_distros: ["docker-desktop"],
          discovered: [
            {
              target: wslTarget,
              distro: "openclaw",
              linux_user: "openclaw",
              profile_name: null,
              status: "created",
            },
          ],
          skipped_existing: [
            {
              distro: "openclaw",
              linux_user: "openclaw",
              agent_key: "freehand",
              skills_dir: "\\\\wsl.localhost\\openclaw\\home\\openclaw\\.freehand\\skills",
              reason: "already registered",
              existing_target_id: "global:freehand",
            },
          ],
        };
      }
      return {};
    });

    const node = mount(
      <MemoryRouter initialEntries={["/lobster-workspace/hermes"]}>
        <Routes>
          <Route
            path="/lobster-workspace/:agentKey"
            element={<WorkspaceView config={LOBSTER_WORKSPACE_CONFIG} />}
          />
          <Route
            path="/effective-load"
            element={
              <div data-testid="effective-load-route">
                Effective Load Route
              </div>
            }
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    // Opt-in invariant: discover_wsl_targets MUST NOT run automatically on mount!
    expect(invoke).not.toHaveBeenCalledWith("discover_wsl_targets", expect.anything());
    expect(listCallCount).toBeGreaterThan(0);

    // Click opt-in Scan Running WSL Distros -> invokes discover_wsl_targets and renders feedback
    const wslBtn = node.querySelector<HTMLButtonElement>('[data-testid="scan-running-wsl-btn"]')!;
    await act(async () => {
      wslBtn.click();
    });
    expect(invoke).toHaveBeenCalledWith("discover_wsl_targets", { dryRun: false });

    const feedback = node.querySelector<HTMLElement>('[data-testid="wsl-discovery-feedback"]')!;
    expect(feedback).not.toBeNull();
    expect(feedback.textContent).toContain("openclaw");
    expect(feedback.textContent).toContain("docker-desktop");
    expect(feedback.textContent).toContain("stopped distributions were never woken");

    // sm-3lz #1: Show Hidden ON -> loads HIDDEN_PROFILE -> Show Hidden OFF with failing reload
    // must still strip HIDDEN_PROFILE from the rendered list.
    const showHiddenCheckbox = node.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    await act(async () => {
      showHiddenCheckbox.click();
    });
    expect(node.querySelector(`[data-instance-target="${HIDDEN_PROFILE.id}"]`)).not.toBeNull();

    rejectNextVisibleOnly = true;
    await act(async () => {
      showHiddenCheckbox.click();
    });
    expect(node.querySelector(`[data-instance-target="${HIDDEN_PROFILE.id}"]`)).toBeNull();

    // Per-instance Effective Load deep-link navigates to /effective-load?target=...
    const instanceEffectiveBtn = node.querySelector<HTMLButtonElement>(
      `[data-testid="instance-effective-load-${CADENCE_PROFILE.id}"]`
    )!;
    await act(async () => {
      instanceEffectiveBtn.click();
    });
    expect(node.querySelector('[data-testid="effective-load-route"]')).not.toBeNull();
  });

  it("deep-links WorkspaceView header Inspect Effective Load button to /effective-load?agent=<agentKey>", async () => {
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_global_local_skills") return [];
      if (cmd === "list_deployment_targets") return [CADENCE_PROFILE];
      return {};
    });

    const node = mount(
      <MemoryRouter initialEntries={["/lobster-workspace/hermes"]}>
        <Routes>
          <Route
            path="/lobster-workspace/:agentKey"
            element={<WorkspaceView config={LOBSTER_WORKSPACE_CONFIG} />}
          />
          <Route
            path="/effective-load"
            element={<div data-testid="effective-load-landing">Effective Load</div>}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    const headerBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="workspace-effective-load-btn"]'
    )!;
    expect(headerBtn).not.toBeNull();
    await act(async () => {
      headerBtn.click();
    });
    expect(node.querySelector('[data-testid="effective-load-landing"]')).not.toBeNull();
  });

  it("refreshes managedSkills even if unmounted while pause mutation is in flight and includes reason breakdown on incomplete batch scans (sm-3lz)", async () => {
    let resolveToggle!: (value: DeploymentTargetRecord) => void;
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "get_global_local_skills") return Promise.resolve([]);
      if (cmd === "list_deployment_targets") return Promise.resolve([CADENCE_PROFILE]);
      if (cmd === "discover_hermes_profiles") return Promise.resolve([CADENCE_PROFILE]);
      if (cmd === "scan_all_deployment_targets") {
        return Promise.resolve([
          {
            target_id: CADENCE_PROFILE.id,
            display_name: CADENCE_PROFILE.display_name,
            kind: "agent_instance",
            agent_key: "hermes",
            complete: false,
            skipped_offline: false,
            skip_reason: "stale_scan_epoch",
            tracked_deployments: 0,
            reconciled_symlinks: 0,
            agent_authored_count: 0,
            vendor_bundled_count: 0,
            vendor_bundled_edited_count: 0,
            library_match_count: 0,
            library_diverged_count: 0,
            third_party_count: 0,
            pruned_entries: 0,
          },
        ]);
      }
      if (cmd === "set_deployment_target_enabled") {
        return new Promise<DeploymentTargetRecord>((resolve) => {
          resolveToggle = resolve;
        });
      }
      return Promise.resolve({});
    });

    const node = mount(
      <MemoryRouter initialEntries={["/lobster-workspace"]}>
        <Routes>
          <Route
            path="/lobster-workspace"
            element={<WorkspaceView config={LOBSTER_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    // Incomplete batch scan toast includes reason breakdown (`superseded`) + target display name
    await act(async () => {
      findButton(node, "Discover Hermes Profiles & Scan").click();
    });
    expect(toast.warning).toHaveBeenCalledWith(
      expect.stringContaining("1 superseded: Hermes (Cadence)")
    );

    // Start pause mutation, then unmount BEFORE it settles -> refreshManagedSkills must still run!
    refreshManagedSkills.mockClear();
    const card = node.querySelector<HTMLElement>(`[data-instance-target="${CADENCE_PROFILE.id}"]`)!;
    const pauseSwitch = card.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Pause target"]'
    )!;
    await act(async () => {
      pauseSwitch.click();
    });
    cleanup();

    await act(async () => {
      resolveToggle({ ...CADENCE_PROFILE, enabled: false });
    });
    expect(refreshManagedSkills).toHaveBeenCalledTimes(1);
  });

  it("renders Suggest Bindings button and shared:user_agents TargetPresetBindingsBar in overview mode", async () => {
    const sharedTarget: DeploymentTargetRecord = {
      ...CADENCE_PROFILE,
      id: "shared:user_agents",
      kind: "shared_dir",
      agent_key: "shared",
      instance_key: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "C:\\Users\\me\\.agents\\skills",
    };
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_deployment_targets") {
        return args?.kind === "agent_instance" ? [] : [sharedTarget];
      }
      if (cmd === "get_global_local_skills") return [];
      if (cmd === "get_target_preset_drift" && args?.targetId === "shared:user_agents") {
        return {
          target_id: "shared:user_agents",
          target_display_name: "Shared (~/.agents/skills)",
          target_kind: "shared_dir",
          target_enabled: true,
          reachability: "online",
          bound_presets: [{ id: "p-core", name: "Core" }],
          desired_count: 1,
          in_sync_count: 1,
          missing_count: 0,
          blocked_disabled_count: 0,
          blocked_foreign_count: 0,
          excluded_present_count: 0,
          excluded_absent_count: 0,
          ad_hoc_extra_count: 0,
          is_drifted: false,
          items: [],
        };
      }
      if (cmd === "suggest_target_preset_bindings") {
        return { suggestions: [], applied_bindings: 0, applied_exclusions: 0 };
      }
      return null;
    });

    const node = mount(
      <MemoryRouter initialEntries={["/lobster-workspace"]}>
        <Routes>
          <Route
            path="/lobster-workspace"
            element={<WorkspaceView config={LOBSTER_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(
      node.querySelector('[data-testid="target-preset-bindings-bar-shared:user_agents"]')
    ).not.toBeNull();
    const suggestBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="workspace-suggest-bindings-btn"]'
    )!;
    expect(suggestBtn).not.toBeNull();
    await act(async () => suggestBtn.click());
    await act(async () => {
      await Promise.resolve();
    });
    expect(node.querySelector('[data-testid="suggest-bindings-dialog"]')).not.toBeNull();
  });

  it("keeps passive Global Workspace overview read-only when shared:user_agents is absent, enables it on opt-in click, omits PresetBar on single-agent detail, and protects bound skills in overview PresetBar", async () => {
    const sharedTarget: DeploymentTargetRecord = {
      ...CADENCE_PROFILE,
      id: "shared:user_agents",
      kind: "shared_dir",
      agent_key: "shared",
      instance_key: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "C:\\Users\\me\\.agents\\skills",
    };

    mockAppState.presets = [
      {
        id: "p-core",
        name: "Core",
        description: null,
        icon: null,
        sort_order: 0,
        skill_count: 1,
        direct_skill_count: 1,
        effective_skill_count: 1,
        created_at: 0,
        updated_at: 0,
      },
    ];
    mockAppState.managedSkills = [
      {
        id: "s-bound",
        name: "bound-skill",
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
        central_path: "/skills/bound-skill",
        enabled: true,
        created_at: 0,
        updated_at: 0,
        status: "ok",
        targets: [{ id: "t1", tool: "codex", target_path: "/p", mode: "symlink", status: "ok", synced_at: null }],
        preset_ids: ["p-core"],
        tags: [],
      },
    ];

    let sharedRegistered = false;
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_deployment_targets") {
        if (args?.kind === "agent_instance") return [];
        return sharedRegistered ? [sharedTarget] : [];
      }
      if (cmd === "ensure_shared_user_agents_target") {
        sharedRegistered = true;
        return sharedTarget;
      }
      if (cmd === "get_all_target_preset_drifts") {
        return [
          {
            target_id: "global:codex",
            target_display_name: "Codex",
            target_kind: "global_agent",
            target_enabled: true,
            reachability: "online",
            bound_presets: [{ id: "p-core", name: "Core" }],
            desired_count: 1,
            in_sync_count: 1,
            missing_count: 0,
            blocked_disabled_count: 0,
            blocked_foreign_count: 0,
            excluded_present_count: 0,
            excluded_absent_count: 0,
            ad_hoc_extra_count: 0,
            is_drifted: false,
            items: [{ skill_id: "s-bound", skill_name: "bound-skill", status: "in_sync" }],
          },
        ];
      }
      if (cmd === "get_target_preset_drift") {
        return {
          target_id: String(args?.targetId ?? ""),
          target_display_name: String(args?.targetId ?? ""),
          target_kind: "shared_dir",
          target_enabled: true,
          reachability: "online",
          bound_presets: [],
          desired_count: 0,
          in_sync_count: 0,
          missing_count: 0,
          blocked_disabled_count: 0,
          blocked_foreign_count: 0,
          excluded_present_count: 0,
          excluded_absent_count: 0,
          ad_hoc_extra_count: 0,
          is_drifted: false,
          items: [],
        };
      }
      if (cmd === "get_global_local_skills") return [];
      return null;
    });

    // 1. Overview passive mount: never auto-registers shared:user_agents; renders opt-in CTA
    const overview = mount(
      <MemoryRouter initialEntries={["/global-workspace"]}>
        <Routes>
          <Route
            path="/global-workspace"
            element={<WorkspaceView config={CODING_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(invoke).not.toHaveBeenCalledWith("ensure_shared_user_agents_target", expect.anything());
    const enableBtn = overview.querySelector<HTMLButtonElement>(
      '[data-testid="enable-shared-target-btn"]'
    )!;
    expect(enableBtn).not.toBeNull();

    // Clicking legacy PresetBar active pill on overview must NOT unsync skills protected by bound target preset
    const corePill = findButton(overview, "Core");
    await act(async () => {
      corePill.click();
    });
    expect(invoke).not.toHaveBeenCalledWith("unsync_skill_from_tool", expect.anything());
    expect(toast.info).toHaveBeenCalled();

    // Clicking opt-in Enable Shared Target registers shared:user_agents and mounts its bar
    await act(async () => {
      enableBtn.click();
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(invoke).toHaveBeenCalledWith("ensure_shared_user_agents_target");
    expect(
      overview.querySelector('[data-testid="target-preset-bindings-bar-shared:user_agents"]')
    ).not.toBeNull();

    cleanup();

    // 2. Single-agent detail view renders TargetPresetBindingsBar as sole preset control (no redundant PresetBar)
    const detail = mount(
      <MemoryRouter initialEntries={["/global-workspace/codex"]}>
        <Routes>
          <Route
            path="/global-workspace/:agentKey"
            element={<WorkspaceView config={CODING_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(
      detail.querySelector('[data-testid="target-preset-bindings-bar-global:codex"]')
    ).not.toBeNull();
    expect(detail.textContent).not.toContain("sidebar.presets");
  });

  it("fails closed on overview PresetBar deactivation when bound preset drifts are pending or rejected (CODEX-W9-W3-9)", async () => {
    mockAppState.presets = [
      {
        id: "p-a",
        name: "Preset A",
        description: null,
        icon: null,
        sort_order: 0,
        skill_count: 1,
        direct_skill_count: 1,
        effective_skill_count: 1,
        created_at: 0,
        updated_at: 0,
      },
      {
        id: "p-b",
        name: "Preset B",
        description: null,
        icon: null,
        sort_order: 1,
        skill_count: 1,
        direct_skill_count: 1,
        effective_skill_count: 1,
        created_at: 0,
        updated_at: 0,
      },
    ];
    mockAppState.managedSkills = [
      {
        id: "s-shared",
        name: "shared-skill",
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
        central_path: "/skills/shared-skill",
        enabled: true,
        created_at: 0,
        updated_at: 0,
        status: "ok",
        targets: [
          { id: "t1", tool: "codex", target_path: "/p", mode: "symlink", status: "ok", synced_at: null },
        ],
        preset_ids: ["p-a", "p-b"],
        tags: [],
      },
    ];

    // Case (a): get_all_target_preset_drifts is still pending when user clicks Preset A deactivate
    let resolveDrifts!: (reports: unknown[]) => void;
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "list_deployment_targets") return Promise.resolve([]);
      if (cmd === "get_global_local_skills") return Promise.resolve([]);
      if (cmd === "get_all_target_preset_drifts") {
        return new Promise((resolve) => {
          resolveDrifts = resolve;
        });
      }
      return Promise.resolve(null);
    });

    const pendingView = mount(
      <MemoryRouter initialEntries={["/global-workspace"]}>
        <Routes>
          <Route
            path="/global-workspace"
            element={<WorkspaceView config={CODING_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    // Click Preset A while drifts are still in flight -> must NOT remove before drifts resolve
    await act(async () => {
      findButton(pendingView, "Preset A").click();
    });
    expect(invoke).not.toHaveBeenCalledWith("unsync_skill_from_tool", expect.anything());

    // Now resolve drifts showing Preset B is bound to global:codex supplying s-shared
    await act(async () => {
      resolveDrifts([
        {
          target_id: "global:codex",
          target_display_name: "Codex",
          target_kind: "global_agent",
          target_enabled: true,
          reachability: "online",
          bound_presets: [{ id: "p-b", name: "Preset B" }],
          desired_count: 1,
          in_sync_count: 1,
          missing_count: 0,
          blocked_disabled_count: 0,
          blocked_foreign_count: 0,
          excluded_present_count: 0,
          excluded_absent_count: 0,
          ad_hoc_extra_count: 0,
          is_drifted: false,
          items: [{ skill_id: "s-shared", skill_name: "shared-skill", status: "in_sync" }],
        },
      ]);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(invoke).not.toHaveBeenCalledWith("unsync_skill_from_tool", expect.anything());
    expect(toast.info).toHaveBeenCalled();
    cleanup();

    // Case (b): get_all_target_preset_drifts rejects -> must fail closed with error toast & 0 removals
    invoke.mockReset();
    toast.error.mockClear();
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_deployment_targets") return [];
      if (cmd === "get_global_local_skills") return [];
      if (cmd === "get_all_target_preset_drifts") throw new Error("sqlite locked");
      return null;
    });

    const rejectedView = mount(
      <MemoryRouter initialEntries={["/global-workspace"]}>
        <Routes>
          <Route
            path="/global-workspace"
            element={<WorkspaceView config={CODING_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    await act(async () => {
      findButton(rejectedView, "Preset A").click();
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(invoke).not.toHaveBeenCalledWith("unsync_skill_from_tool", expect.anything());
    expect(toast.error).toHaveBeenCalledWith(
      expect.stringContaining("Could not verify bound target presets")
    );
  });

  it("ignores superseded drift generations when preset-bindings-changed fires mid-preflight in both resolution orders (CODEX-W9-W3-9)", async () => {
    mockAppState.presets = [
      {
        id: "p-a",
        name: "Preset A",
        description: null,
        icon: null,
        sort_order: 0,
        skill_count: 1,
        direct_skill_count: 1,
        effective_skill_count: 1,
        created_at: 0,
        updated_at: 0,
      },
      {
        id: "p-b",
        name: "Preset B",
        description: null,
        icon: null,
        sort_order: 1,
        skill_count: 1,
        direct_skill_count: 1,
        effective_skill_count: 1,
        created_at: 0,
        updated_at: 0,
      },
    ];
    mockAppState.managedSkills = [
      {
        id: "s-shared",
        name: "shared-skill",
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
        central_path: "/skills/shared-skill",
        enabled: true,
        created_at: 0,
        updated_at: 0,
        status: "ok",
        targets: [
          { id: "t1", tool: "codex", target_path: "/p", mode: "symlink", status: "ok", synced_at: null },
        ],
        preset_ids: ["p-a", "p-b"],
        tags: [],
      },
    ];

    const boundPresetBReport = [
      {
        target_id: "global:codex",
        target_display_name: "Codex",
        target_kind: "global_agent",
        target_enabled: true,
        reachability: "online",
        bound_presets: [{ id: "p-b", name: "Preset B" }],
        desired_count: 1,
        in_sync_count: 1,
        missing_count: 0,
        blocked_disabled_count: 0,
        blocked_foreign_count: 0,
        excluded_present_count: 0,
        excluded_absent_count: 0,
        ad_hoc_extra_count: 0,
        is_drifted: false,
        items: [{ skill_id: "s-shared", skill_name: "shared-skill", status: "in_sync" }],
      },
    ];

    // Schedule 1: Call #1 (empty) pending -> click Deactivate -> notifyPresetBindingsChanged() starts Call #2 ->
    // Call #2 resolves FIRST with Preset B bound -> Call #1 resolves SECOND with empty snapshot -> 0 removals.
    const resolvers1: Array<{
      resolve: (val: unknown[]) => void;
      reject: (err: Error) => void;
    }> = [];
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "list_deployment_targets") return Promise.resolve([]);
      if (cmd === "get_global_local_skills") return Promise.resolve([]);
      if (cmd === "get_all_target_preset_drifts") {
        return new Promise((resolve, reject) => {
          resolvers1.push({ resolve, reject });
        });
      }
      return Promise.resolve(null);
    });

    const view1 = mount(
      <MemoryRouter initialEntries={["/global-workspace"]}>
        <Routes>
          <Route
            path="/global-workspace"
            element={<WorkspaceView config={CODING_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});
    expect(resolvers1).toHaveLength(1);

    await act(async () => {
      findButton(view1, "Preset A").click();
    });
    await act(async () => {
      notifyPresetBindingsChanged();
    });
    expect(resolvers1).toHaveLength(2);

    await act(async () => {
      resolvers1[1].resolve(boundPresetBReport);
      await Promise.resolve();
      await Promise.resolve();
    });
    await act(async () => {
      resolvers1[0].resolve([]);
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(invoke).not.toHaveBeenCalledWith("unsync_skill_from_tool", expect.anything());
    expect(toast.info).toHaveBeenCalled();
    cleanup();

    // Schedule 2a: Call #1 (empty) resolves FIRST while Call #2 is STILL pending ->
    // must NOT remove on stale Call #1; waits for Call #2 (Preset B bound) -> 0 removals.
    invoke.mockReset();
    toast.info.mockClear();
    const resolvers2: Array<{
      resolve: (val: unknown[]) => void;
      reject: (err: Error) => void;
    }> = [];
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "list_deployment_targets") return Promise.resolve([]);
      if (cmd === "get_global_local_skills") return Promise.resolve([]);
      if (cmd === "get_all_target_preset_drifts") {
        return new Promise((resolve, reject) => {
          resolvers2.push({ resolve, reject });
        });
      }
      return Promise.resolve(null);
    });

    const view2 = mount(
      <MemoryRouter initialEntries={["/global-workspace"]}>
        <Routes>
          <Route
            path="/global-workspace"
            element={<WorkspaceView config={CODING_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});
    expect(resolvers2).toHaveLength(1);

    await act(async () => {
      findButton(view2, "Preset A").click();
    });
    await act(async () => {
      notifyPresetBindingsChanged();
    });
    expect(resolvers2).toHaveLength(2);

    // Resolve stale Call #1 (empty) FIRST while Call #2 is still pending
    await act(async () => {
      resolvers2[0].resolve([]);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(invoke).not.toHaveBeenCalledWith("unsync_skill_from_tool", expect.anything());

    // Now resolve Call #2 with Preset B bound -> still 0 removals
    await act(async () => {
      resolvers2[1].resolve(boundPresetBReport);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(invoke).not.toHaveBeenCalledWith("unsync_skill_from_tool", expect.anything());
    expect(toast.info).toHaveBeenCalled();
    cleanup();

    // Schedule 2b: Call #1 (empty) resolves FIRST while Call #2 is pending -> Call #2 rejects ->
    // fails closed with error toast and 0 removals.
    invoke.mockReset();
    toast.error.mockClear();
    const resolvers3: Array<{
      resolve: (val: unknown[]) => void;
      reject: (err: Error) => void;
    }> = [];
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "list_deployment_targets") return Promise.resolve([]);
      if (cmd === "get_global_local_skills") return Promise.resolve([]);
      if (cmd === "get_all_target_preset_drifts") {
        return new Promise((resolve, reject) => {
          resolvers3.push({ resolve, reject });
        });
      }
      return Promise.resolve(null);
    });

    const view3 = mount(
      <MemoryRouter initialEntries={["/global-workspace"]}>
        <Routes>
          <Route
            path="/global-workspace"
            element={<WorkspaceView config={CODING_WORKSPACE_CONFIG} />}
          />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});
    await act(async () => {
      findButton(view3, "Preset A").click();
    });
    await act(async () => {
      notifyPresetBindingsChanged();
    });
    expect(resolvers3).toHaveLength(2);

    await act(async () => {
      resolvers3[0].resolve([]);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(invoke).not.toHaveBeenCalledWith("unsync_skill_from_tool", expect.anything());

    await act(async () => {
      resolvers3[1].reject(new Error("sqlite busy"));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(invoke).not.toHaveBeenCalledWith("unsync_skill_from_tool", expect.anything());
    expect(toast.error).toHaveBeenCalledWith(
      expect.stringContaining("Could not verify bound target presets")
    );
  });
});
