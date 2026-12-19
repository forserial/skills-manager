// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { DeploymentTargetRecord } from "../lib/targetSyncApi";
import { onOpenSyncInbox } from "../components/sync-inbox/inboxEvents";
import { WorkspaceView } from "./WorkspaceView";
import { LOBSTER_WORKSPACE_CONFIG } from "./workspaceConfigs";

const { invoke, toast, refreshManagedSkills } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn(), info: vi.fn() },
  refreshManagedSkills: vi.fn(async () => {}),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => {
  const appState = {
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
        category: "lobster",
        icon: null,
      },
    ],
    managedSkills: [],
    presets: [],
    refreshManagedSkills,
    refreshTools: vi.fn(async () => {}),
  };
  return { useApp: () => appState, useOptionalApp: () => appState };
});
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
  });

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
});
