// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../../test-utils/mount";
import type { ManagedSkill } from "../../lib/tauri";
import { BatchTargetDeployDialog } from "./BatchTargetDeployDialog";

const { invoke, toast } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn(), info: vi.fn() },
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../../context/AppContext", () => ({
  useOptionalApp: () => ({ tools: [] }),
}));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) =>
      typeof opts?.defaultValue === "string"
        ? opts.defaultValue.replace(/\{\{(\w+)\}\}/g, (_, k) => String(opts[k] ?? ""))
        : key,
  }),
}));

const demoSkill: ManagedSkill = {
  id: "s-1",
  name: "handoff",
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
  central_path: "/lib/handoff",
  enabled: true,
  created_at: 0,
  updated_at: 0,
  status: "ok",
  targets: [],
  preset_ids: [],
  tags: [],
};

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("BatchTargetDeployDialog", () => {
  it("enables shared target on demand and batch-deploys selected skills with identity warning feedback", async () => {
    const sharedTarget = {
      id: "shared:user_agents",
      kind: "shared_dir",
      agent_key: "agents_shared",
      instance_key: null,
      project_id: null,
      display_name: "Shared (~/.agents/skills)",
      skills_dir: "/home/.agents/skills",
      disabled_dir: null,
      recursive_scan: false,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "builtin_shared",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };

    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_deployment_targets") return [];
      if (cmd === "ensure_shared_user_agents_target") return sharedTarget;
      if (cmd === "batch_deploy_to_target") {
        return {
          ok: true,
          dry_run: false,
          target_id: sharedTarget.id,
          deployed: [
            {
              ok: true,
              dry_run: false,
              changed: true,
              skill_id: "s-1",
              skill_name: "handoff",
              target_id: sharedTarget.id,
              target_display_name: sharedTarget.display_name,
              target_kind: "shared_dir",
              relative_path: "handoff",
              target_path: "/home/.agents/skills/handoff",
              mode: "symlink",
              identity_warnings: [
                {
                  frontmatter_name: "handoff",
                  normalized_key: "handoff",
                  target_id: sharedTarget.id,
                  candidate_skill_id: "s-1",
                  candidate_relative_path: "handoff",
                  colliding_relative_path: "handoff-2",
                  colliding_path: "/home/.agents/skills/handoff-2",
                  colliding_source: "tracked_deployment",
                  message: "Frontmatter collision with handoff-2",
                },
              ],
            },
          ],
          failed: [],
        };
      }
      return {};
    });

    const onDeployed = vi.fn();
    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[demoSkill]}
        onClose={vi.fn()}
        onDeployed={onDeployed}
      />
    );
    await act(async () => {});

    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
    const enableBtn = [...dialog.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Enable Shared (~/.agents/skills) Target")
    )!;
    await act(async () => {
      enableBtn.click();
    });
    expect(invoke).toHaveBeenCalledWith("ensure_shared_user_agents_target");

    const deployBtn = [...dialog.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Deploy (1)")
    )!;
    await act(async () => {
      deployBtn.click();
    });
    expect(invoke).toHaveBeenCalledWith("batch_deploy_to_target", {
      skillIds: ["s-1"],
      targetId: "shared:user_agents",
      opts: null,
    });
    expect(onDeployed).toHaveBeenCalledTimes(1);
    expect(dialog.querySelector('[data-testid="identity-collision-banner"]')?.textContent).toContain(
      "handoff-2"
    );
  });
});
