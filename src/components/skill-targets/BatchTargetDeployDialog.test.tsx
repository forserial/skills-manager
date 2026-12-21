// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../../test-utils/mount";
import type { ManagedSkill } from "../../lib/tauri";
import type { DeploymentTargetRecord, TargetDeployDescriptorDto } from "../../lib/targetSyncApi";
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

function makeSkill(id: string, name: string, deployments?: ManagedSkill["deployments"]): ManagedSkill {
  return {
    id,
    name,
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
    central_path: `/lib/${name}`,
    enabled: true,
    created_at: 0,
    updated_at: 0,
    status: "ok",
    targets: [],
    deployments,
    preset_ids: [],
    tags: [],
    pack_key: "local:lib",
    pack_label: "lib",
    pack_kind: "local_folder",
    curation_note: null,
    in_any_preset: false,
  };
}

const SHARED_TARGET: DeploymentTargetRecord = {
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

const INSTANCE_ALPHA: DeploymentTargetRecord = {
  id: "instance:hermes:profile:alpha",
  kind: "agent_instance",
  agent_key: "hermes",
  instance_key: "profile:alpha",
  project_id: null,
  display_name: "Hermes (alpha)",
  skills_dir: "/home/.hermes/profiles/alpha/skills",
  disabled_dir: null,
  recursive_scan: true,
  sync_mode_override: null,
  auto_link_identical: false,
  discovery_source: "hermes_profile",
  enabled: true,
  hidden: false,
  created_at: 1,
  updated_at: 2,
};

const INSTANCE_BETA: DeploymentTargetRecord = {
  ...INSTANCE_ALPHA,
  id: "instance:hermes:profile:beta",
  instance_key: "profile:beta",
  display_name: "Hermes (beta)",
  skills_dir: "/home/.hermes/profiles/beta/skills",
};

const demoSkill = makeSkill("s-1", "handoff");

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("BatchTargetDeployDialog", () => {
  it("runs dry-run preflight before writing, lets Cancel avoid live writes, and writes on Deploy Anyway (CODEX-W8-W3-6)", async () => {
    invoke.mockImplementation(async (cmd: string, args?: { opts?: { dry_run?: boolean } }) => {
      if (cmd === "list_deployment_targets") return [];
      if (cmd === "list_target_deploy_descriptors") return [];
      if (cmd === "ensure_shared_user_agents_target") return SHARED_TARGET;
      if (cmd === "batch_deploy_to_target") {
        const dryRun = Boolean(args?.opts?.dry_run);
        return {
          ok: true,
          dry_run: dryRun,
          target_id: SHARED_TARGET.id,
          deployed: [
            {
              ok: true,
              dry_run: dryRun,
              changed: !dryRun,
              skill_id: "s-1",
              skill_name: "handoff",
              target_id: SHARED_TARGET.id,
              target_display_name: SHARED_TARGET.display_name,
              target_kind: "shared_dir",
              relative_path: "handoff",
              target_path: "/home/.agents/skills/handoff",
              mode: "symlink",
              identity_warnings: [
                {
                  frontmatter_name: "handoff",
                  normalized_key: "handoff",
                  target_id: SHARED_TARGET.id,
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

    const deployBtn = dialog.querySelector<HTMLButtonElement>(
      '[data-testid="batch-target-submit-btn"]'
    )!;
    await act(async () => {
      deployBtn.click();
    });

    // Only dry-run ran; zero live writes happened yet!
    const batchCalls = () => invoke.mock.calls.filter(([cmd]) => cmd === "batch_deploy_to_target");
    expect(batchCalls()).toHaveLength(1);
    expect(batchCalls()[0][1]).toEqual({
      skillIds: ["s-1"],
      targetId: "shared:user_agents",
      opts: { dry_run: true },
    });
    expect(onDeployed).not.toHaveBeenCalled();

    const banner = dialog.querySelector<HTMLElement>('[data-testid="identity-collision-banner"]')!;
    expect(banner.textContent).toContain("handoff-2");

    // Cancel produces zero live calls
    const cancelBtn = [...banner.querySelectorAll("button")].find(
      (b) => b.textContent?.trim() === "common.cancel"
    )!;
    await act(async () => {
      cancelBtn.click();
    });
    expect(batchCalls()).toHaveLength(1);
    expect(onDeployed).not.toHaveBeenCalled();
    expect(dialog.querySelector('[data-testid="identity-collision-banner"]')).toBeNull();

    // Retry and explicitly confirm Deploy Anyway -> executes live write
    await act(async () => {
      deployBtn.click();
    });
    const proceedBtn = [
      ...dialog.querySelector('[data-testid="identity-collision-banner"]')!.querySelectorAll("button"),
    ].find((b) => b.textContent?.includes("Deploy Anyway"))!;
    await act(async () => {
      proceedBtn.click();
    });

    expect(batchCalls().at(-1)?.[1]).toEqual({
      skillIds: ["s-1"],
      targetId: "shared:user_agents",
      opts: { dry_run: false },
    });
    expect(onDeployed).toHaveBeenCalledTimes(1);
  });

  it("pauses on two colliding skills within one batch, discloses failed preflight with Retry, and clears banners on target switch (CODEX-W8-W3-6)", async () => {
    const skillA = makeSkill("s-a", "review-v1");
    const skillB = makeSkill("s-b", "review-v2");
    let preflightAttempt = 0;

    invoke.mockImplementation(async (cmd: string, args?: { opts?: { dry_run?: boolean } }) => {
      if (cmd === "list_deployment_targets") return [SHARED_TARGET, INSTANCE_ALPHA];
      if (cmd === "list_target_deploy_descriptors") return [];
      if (cmd === "batch_deploy_to_target" && args?.opts?.dry_run) {
        preflightAttempt += 1;
        if (preflightAttempt === 1) {
          throw new Error("Target preflight timed out");
        }
        return {
          ok: true,
          dry_run: true,
          target_id: SHARED_TARGET.id,
          deployed: [
            {
              ok: true,
              dry_run: true,
              changed: false,
              skill_id: "s-a",
              skill_name: "review-v1",
              target_id: SHARED_TARGET.id,
              target_display_name: SHARED_TARGET.display_name,
              target_kind: "shared_dir",
              relative_path: "review-v1",
              target_path: "/home/.agents/skills/review-v1",
              mode: "symlink",
              identity_warnings: [],
            },
            {
              ok: true,
              dry_run: true,
              changed: false,
              skill_id: "s-b",
              skill_name: "review-v2",
              target_id: SHARED_TARGET.id,
              target_display_name: SHARED_TARGET.display_name,
              target_kind: "shared_dir",
              relative_path: "review-v2",
              target_path: "/home/.agents/skills/review-v2",
              mode: "symlink",
              identity_warnings: [
                {
                  frontmatter_name: "code-review",
                  normalized_key: "code-review",
                  target_id: SHARED_TARGET.id,
                  candidate_skill_id: "s-b",
                  candidate_relative_path: "review-v2",
                  colliding_relative_path: "review-v1",
                  colliding_path: "/home/.agents/skills/review-v1",
                  colliding_skill_id: "s-a",
                  colliding_source: "tracked_deployment",
                  message: "Collides with review-v1 in the same batch",
                },
              ],
            },
          ],
          failed: [],
        };
      }
      return {};
    });

    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[skillA, skillB]}
        onClose={vi.fn()}
        onDeployed={vi.fn()}
      />
    );
    await act(async () => {});

    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
    const deployBtn = dialog.querySelector<HTMLButtonElement>(
      '[data-testid="batch-target-submit-btn"]'
    )!;

    // 1. Dry-run preflight rejects -> inline error with Retry, zero live calls
    await act(async () => {
      deployBtn.click();
    });
    const preflightErr = dialog.querySelector<HTMLElement>('[data-testid="batch-preflight-error"]')!;
    expect(preflightErr.textContent).toContain("Target preflight timed out");
    expect(
      invoke.mock.calls.filter(
        ([cmd, args]) => cmd === "batch_deploy_to_target" && !args?.opts?.dry_run
      )
    ).toHaveLength(0);

    // 2. Retry preflight -> catches within-batch collision between skillA and skillB
    const retryBtn = [...preflightErr.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Retry")
    )!;
    await act(async () => {
      retryBtn.click();
    });
    expect(dialog.querySelector('[data-testid="identity-collision-banner"]')?.textContent).toContain(
      "Collides with review-v1 in the same batch"
    );

    // 3. Switching selected target immediately clears the old preview banner
    const alphaOption = dialog.querySelector<HTMLButtonElement>(
      `[data-testid="batch-target-option-${INSTANCE_ALPHA.id}"]`
    )!;
    await act(async () => {
      alphaOption.click();
    });
    expect(dialog.querySelector('[data-testid="identity-collision-banner"]')).toBeNull();
  });

  it("clears stale targets on reopen, disables submit while loading or failed, and never fires with a hidden target (CODEX-W8-W3-8)", async () => {
    let listCallCount = 0;
    let resolveDeferredList!: (value: DeploymentTargetRecord[]) => void;

    invoke.mockImplementation((cmd: string) => {
      if (cmd === "list_target_deploy_descriptors") return Promise.resolve([]);
      if (cmd === "list_deployment_targets") {
        listCallCount += 1;
        if (listCallCount === 1) return Promise.resolve([INSTANCE_ALPHA, INSTANCE_BETA]);
        if (listCallCount === 2) {
          return new Promise<DeploymentTargetRecord[]>((resolve) => {
            resolveDeferredList = resolve;
          });
        }
        if (listCallCount === 3) {
          return Promise.reject(new Error("Target registry locked"));
        }
        return Promise.resolve([INSTANCE_BETA]);
      }
      return Promise.resolve({});
    });

    const onClose = vi.fn();
    const onDeployed = vi.fn();
    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[demoSkill]}
        onClose={onClose}
        onDeployed={onDeployed}
      />
    );
    await act(async () => {});

    // First open loads INSTANCE_ALPHA as selected
    const submit1 = document.body.querySelector<HTMLButtonElement>(
      '[data-testid="batch-target-submit-btn"]'
    )!;
    expect(submit1.disabled).toBe(false);

    // Close and reopen while target list reload is deferred (INSTANCE_ALPHA was hidden)
    mount(
      <BatchTargetDeployDialog
        open={false}
        skills={[demoSkill]}
        onClose={onClose}
        onDeployed={onDeployed}
      />
    );
    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[demoSkill]}
        onClose={onClose}
        onDeployed={onDeployed}
      />
    );
    await act(async () => {});

    // Submit MUST be disabled while reloading; clicking cannot fire stale INSTANCE_ALPHA ID
    const submitDeferred = document.body.querySelector<HTMLButtonElement>(
      '[data-testid="batch-target-submit-btn"]'
    )!;
    expect(submitDeferred.disabled).toBe(true);
    await act(async () => {
      submitDeferred.click();
    });
    expect(invoke.mock.calls.filter(([cmd]) => cmd === "batch_deploy_to_target")).toHaveLength(0);

    // Resolve deferred reload without INSTANCE_ALPHA -> only INSTANCE_BETA is present
    await act(async () => {
      resolveDeferredList([INSTANCE_BETA]);
    });
    expect(
      document.body.querySelector(`[data-testid="batch-target-option-${INSTANCE_ALPHA.id}"]`)
    ).toBeNull();
    expect(
      document.body.querySelector(`[data-testid="batch-target-option-${INSTANCE_BETA.id}"]`)
    ).not.toBeNull();

    // Close and reopen with a rejected list load -> inline error + Retry, submit disabled
    mount(
      <BatchTargetDeployDialog
        open={false}
        skills={[demoSkill]}
        onClose={onClose}
        onDeployed={onDeployed}
      />
    );
    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[demoSkill]}
        onClose={onClose}
        onDeployed={onDeployed}
      />
    );
    await act(async () => {});

    const loadError = document.body.querySelector<HTMLElement>(
      '[data-testid="batch-targets-load-error"]'
    )!;
    expect(loadError.textContent).toContain("Target registry locked");
    expect(
      document.body.querySelector<HTMLButtonElement>('[data-testid="batch-target-submit-btn"]')!
        .disabled
    ).toBe(true);

    // Retry succeeds and re-enables submit for INSTANCE_BETA
    const retryBtn = [...loadError.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Retry")
    )!;
    await act(async () => {
      retryBtn.click();
    });
    expect(
      document.body.querySelector<HTMLButtonElement>('[data-testid="batch-target-submit-btn"]')!
        .disabled
    ).toBe(false);
    expect(invoke.mock.calls.filter(([cmd]) => cmd === "batch_deploy_to_target")).toHaveLength(0);
  });

  it("supports batch Undeploy mode with mixed outcomes, protects foreign/edited copies, and leaves sibling instances untouched (CODEX-W8-W3-10)", async () => {
    const skillDeployed = makeSkill("s-1", "alpha-skill", [
      {
        id: "dep-a-1",
        target_id: INSTANCE_ALPHA.id,
        target_kind: "agent_instance",
        agent_key: "hermes",
        instance_key: "profile:alpha",
        display_name: "Hermes (alpha)",
        project_id: null,
        project_name: null,
        relative_path: "alpha-skill",
        target_path: "/home/.hermes/profiles/alpha/skills/alpha-skill",
        mode: "copy",
        enabled: true,
        status: "ok",
        synced_at: 1,
      },
      {
        id: "dep-b-1",
        target_id: INSTANCE_BETA.id,
        target_kind: "agent_instance",
        agent_key: "hermes",
        instance_key: "profile:beta",
        display_name: "Hermes (beta)",
        project_id: null,
        project_name: null,
        relative_path: "alpha-skill",
        target_path: "/home/.hermes/profiles/beta/skills/alpha-skill",
        mode: "copy",
        enabled: true,
        status: "ok",
        synced_at: 1,
      },
    ]);
    const skillNotDeployed = makeSkill("s-2", "beta-only-skill", [
      {
        id: "dep-b-2",
        target_id: INSTANCE_BETA.id,
        target_kind: "agent_instance",
        agent_key: "hermes",
        instance_key: "profile:beta",
        display_name: "Hermes (beta)",
        project_id: null,
        project_name: null,
        relative_path: "beta-only-skill",
        target_path: "/home/.hermes/profiles/beta/skills/beta-only-skill",
        mode: "copy",
        enabled: true,
        status: "ok",
        synced_at: 1,
      },
    ]);
    const skillProtected = makeSkill("s-3", "edited-skill", [
      {
        id: "dep-a-3",
        target_id: INSTANCE_ALPHA.id,
        target_kind: "agent_instance",
        agent_key: "hermes",
        instance_key: "profile:alpha",
        display_name: "Hermes (alpha)",
        project_id: null,
        project_name: null,
        relative_path: "edited-skill",
        target_path: "/home/.hermes/profiles/alpha/skills/edited-skill",
        mode: "copy",
        enabled: true,
        status: "ok",
        synced_at: 1,
      },
    ]);

    invoke.mockImplementation(async (cmd: string, args?: { skillId?: string }) => {
      if (cmd === "list_deployment_targets") return [INSTANCE_ALPHA, INSTANCE_BETA];
      if (cmd === "list_target_deploy_descriptors") return [];
      if (cmd === "undeploy_skill_from_target") {
        if (args?.skillId === "s-1") {
          return {
            ok: true,
            dry_run: false,
            changed: true,
            removed_from_disk: true,
            removed_db_record: true,
            skill_id: "s-1",
            skill_name: "alpha-skill",
            target_id: INSTANCE_ALPHA.id,
            target_display_name: INSTANCE_ALPHA.display_name,
            target_kind: "agent_instance",
            deployment_id: "dep-a-1",
          };
        }
        throw {
          kind: "target_conflict",
          message: "Unpushed local copy edits on Hermes (alpha)",
        };
      }
      return {};
    });

    const onDeployed = vi.fn();
    mount(
      <BatchTargetDeployDialog
        open={true}
        initialMode="undeploy"
        skills={[skillDeployed, skillNotDeployed, skillProtected]}
        onClose={vi.fn()}
        onDeployed={onDeployed}
      />
    );
    await act(async () => {});

    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
    expect(
      dialog.querySelector(`[data-testid="batch-target-deployed-count-${INSTANCE_ALPHA.id}"]`)
        ?.textContent
    ).toContain("2/3 deployed");

    const submitBtn = dialog.querySelector<HTMLButtonElement>(
      '[data-testid="batch-target-submit-btn"]'
    )!;
    expect(submitBtn.textContent).toContain("Undeploy (3)");

    await act(async () => {
      submitBtn.click();
    });

    const undeployCalls = invoke.mock.calls.filter(([cmd]) => cmd === "undeploy_skill_from_target");
    expect(undeployCalls).toEqual([
      [
        "undeploy_skill_from_target",
        {
          skillId: "s-1",
          targetId: INSTANCE_ALPHA.id,
          discardUnpushedCopyEdits: false,
          dryRun: false,
        },
      ],
      [
        "undeploy_skill_from_target",
        {
          skillId: "s-3",
          targetId: INSTANCE_ALPHA.id,
          discardUnpushedCopyEdits: false,
          dryRun: false,
        },
      ],
    ]);
    // Sibling INSTANCE_BETA is completely untouched
    expect(undeployCalls.some(([, args]) => args.targetId === INSTANCE_BETA.id)).toBe(false);
    expect(onDeployed).toHaveBeenCalledTimes(1);

    const outcome = dialog.querySelector<HTMLElement>('[data-testid="batch-undeploy-outcome"]')!;
    expect(outcome.textContent).toContain("1 removed, 1 not deployed, 1 protected/failed");
    expect(outcome.textContent).toContain("alpha-skill");
    expect(outcome.textContent).toContain("beta-only-skill");
    expect(outcome.textContent).toContain("Unpushed local copy edits on Hermes (alpha)");
  });

  it("renders authoritative mode badges and non-waking Offline reachability from descriptors (CODEX-W8-W3-15)", async () => {
    const localCodexInstance: DeploymentTargetRecord = {
      ...INSTANCE_ALPHA,
      id: "instance:codex:profile:work",
      agent_key: "codex",
      instance_key: "profile:work",
      display_name: "Codex (work)",
      skills_dir: "/home/.codex-work/skills",
      sync_mode_override: null,
    };
    const stoppedWslTarget: DeploymentTargetRecord = {
      ...INSTANCE_ALPHA,
      id: "instance:hermes:wsl:debian",
      instance_key: "wsl:debian",
      display_name: "Hermes (debian)",
      skills_dir: "\\\\wsl.localhost\\debian\\home\\me\\.hermes\\skills",
      sync_mode_override: null,
    };
    const descriptors: TargetDeployDescriptorDto[] = [
      {
        target_id: SHARED_TARGET.id,
        effective_sync_mode: "copy",
        mode_source: "global_setting",
        is_wsl: false,
        reachability: "online",
      },
      {
        target_id: localCodexInstance.id,
        effective_sync_mode: "symlink",
        mode_source: "global_setting",
        is_wsl: false,
        reachability: "online",
      },
      {
        target_id: stoppedWslTarget.id,
        effective_sync_mode: "copy",
        mode_source: "wsl_copy_only",
        is_wsl: true,
        reachability: "offline",
        reachability_reason: "WSL distro debian is stopped",
      },
    ];

    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_deployment_targets") {
        return [SHARED_TARGET, localCodexInstance, stoppedWslTarget];
      }
      if (cmd === "list_target_deploy_descriptors") return descriptors;
      return {};
    });

    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[demoSkill]}
        onClose={vi.fn()}
        onDeployed={vi.fn()}
      />
    );
    await act(async () => {});

    const sharedOpt = document.body.querySelector<HTMLElement>(
      `[data-testid="batch-target-option-${SHARED_TARGET.id}"]`
    )!;
    expect(sharedOpt.querySelector('[data-testid="target-mode-badge"]')?.textContent).toBe("copy");

    const codexOpt = document.body.querySelector<HTMLElement>(
      `[data-testid="batch-target-option-${localCodexInstance.id}"]`
    )!;
    expect(codexOpt.querySelector('[data-testid="target-mode-badge"]')?.textContent).toBe(
      "symlink"
    );

    const wslOpt = document.body.querySelector<HTMLElement>(
      `[data-testid="batch-target-option-${stoppedWslTarget.id}"]`
    )!;
    expect(wslOpt.querySelector('[data-testid="target-mode-badge"]')?.textContent).toBe("copy");
    expect(wslOpt.textContent).toContain("WSL");
    const reachBadge = wslOpt.querySelector<HTMLElement>('[data-testid="target-reachability-badge"]')!;
    expect(reachBadge.textContent).toBe("Offline");
    expect(reachBadge.getAttribute("data-reachability")).toBe("offline");
  });

  it("stops after dry_run:true on structured preflight failures (0 valid vs mixed subset) and requires explicit Deploy Valid Subset or Cancel (CODEX-W8-W3-6)", async () => {
    const skillOk = makeSkill("s-ok", "valid-skill");
    const skillBad = makeSkill("s-bad", "blocked-skill");

    // Case A: deployed=[] + 1 failed -> stops after dry_run:true, zero live calls, no Deploy Valid Subset button
    invoke.mockImplementation(async (cmd: string, args?: { skillIds?: string[]; opts?: { dry_run?: boolean } }) => {
      if (cmd === "list_deployment_targets") return [SHARED_TARGET];
      if (cmd === "list_target_deploy_descriptors") return [];
      if (cmd === "batch_deploy_to_target" && args?.opts?.dry_run) {
        return {
          ok: false,
          dry_run: true,
          target_id: SHARED_TARGET.id,
          deployed: [],
          failed: [{ skill_id: "s-bad", message: "Protected by .bundled_manifest" }],
        };
      }
      return {};
    });

    const onDeployedA = vi.fn();
    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[skillBad]}
        onClose={vi.fn()}
        onDeployed={onDeployedA}
      />
    );
    await act(async () => {});

    const dialogA = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
    await act(async () => {
      dialogA.querySelector<HTMLButtonElement>('[data-testid="batch-target-submit-btn"]')!.click();
    });

    const liveCallsA = invoke.mock.calls.filter(
      ([cmd, args]) => cmd === "batch_deploy_to_target" && !args?.opts?.dry_run
    );
    expect(liveCallsA).toHaveLength(0);
    expect(onDeployedA).not.toHaveBeenCalled();

    const failBannerA = dialogA.querySelector<HTMLElement>('[data-testid="batch-preflight-failure"]')!;
    expect(failBannerA.textContent).toContain("blocked-skill");
    expect(failBannerA.textContent).toContain("Protected by .bundled_manifest");
    expect(failBannerA.querySelector('[data-testid="batch-preflight-deploy-subset-btn"]')).toBeNull();

    cleanup();
    vi.clearAllMocks();

    // Case B: mixed batch (1 valid + 1 failed) -> pauses after dry_run:true; Cancel = 0 live calls;
    // explicit Deploy Valid Subset (1) deploys ONLY the valid skill ID with dry_run:false.
    invoke.mockImplementation(async (cmd: string, args?: { skillIds?: string[]; opts?: { dry_run?: boolean } }) => {
      if (cmd === "list_deployment_targets") return [SHARED_TARGET];
      if (cmd === "list_target_deploy_descriptors") return [];
      if (cmd === "batch_deploy_to_target") {
        if (args?.opts?.dry_run) {
          return {
            ok: false,
            dry_run: true,
            target_id: SHARED_TARGET.id,
            deployed: [
              {
                ok: true,
                dry_run: true,
                changed: false,
                skill_id: "s-ok",
                skill_name: "valid-skill",
                target_id: SHARED_TARGET.id,
                target_display_name: SHARED_TARGET.display_name,
                target_kind: "shared_dir",
                relative_path: "valid-skill",
                target_path: "/home/.agents/skills/valid-skill",
                mode: "symlink",
                identity_warnings: [],
              },
            ],
            failed: [{ skill_id: "s-bad", message: "Foreign directory occupies slot" }],
          };
        }
        return {
          ok: true,
          dry_run: false,
          target_id: SHARED_TARGET.id,
          deployed: [
            {
              ok: true,
              dry_run: false,
              changed: true,
              skill_id: "s-ok",
              skill_name: "valid-skill",
              target_id: SHARED_TARGET.id,
              target_display_name: SHARED_TARGET.display_name,
              target_kind: "shared_dir",
              relative_path: "valid-skill",
              target_path: "/home/.agents/skills/valid-skill",
              mode: "symlink",
              identity_warnings: [],
            },
          ],
          failed: [],
        };
      }
      return {};
    });

    const onDeployedB = vi.fn();
    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[skillOk, skillBad]}
        onClose={vi.fn()}
        onDeployed={onDeployedB}
      />
    );
    await act(async () => {});

    const dialogB = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
    const submitB = dialogB.querySelector<HTMLButtonElement>('[data-testid="batch-target-submit-btn"]')!;
    await act(async () => {
      submitB.click();
    });

    // Stopped after dry_run:true; zero live writes
    expect(
      invoke.mock.calls.filter(([cmd, args]) => cmd === "batch_deploy_to_target" && !args?.opts?.dry_run)
    ).toHaveLength(0);

    // Cancel clears banner with zero live calls
    await act(async () => {
      dialogB.querySelector<HTMLButtonElement>('[data-testid="batch-preflight-cancel-btn"]')!.click();
    });
    expect(dialogB.querySelector('[data-testid="batch-preflight-failure"]')).toBeNull();
    expect(
      invoke.mock.calls.filter(([cmd, args]) => cmd === "batch_deploy_to_target" && !args?.opts?.dry_run)
    ).toHaveLength(0);

    // Re-run and click Deploy Valid Subset (1) -> sends ONLY ["s-ok"] with dry_run:false
    await act(async () => {
      submitB.click();
    });
    const subsetBtn = dialogB.querySelector<HTMLButtonElement>(
      '[data-testid="batch-preflight-deploy-subset-btn"]'
    )!;
    expect(subsetBtn.textContent).toContain("Deploy Valid Subset (1)");
    await act(async () => {
      subsetBtn.click();
    });

    const liveCallsB = invoke.mock.calls.filter(
      ([cmd, args]) => cmd === "batch_deploy_to_target" && !args?.opts?.dry_run
    );
    expect(liveCallsB).toHaveLength(1);
    expect(liveCallsB[0][1]).toEqual({
      skillIds: ["s-ok"],
      targetId: SHARED_TARGET.id,
      opts: { dry_run: false },
    });
    expect(onDeployedB).toHaveBeenCalledTimes(1);
  });

  it("enforces mutual exclusion between Enable Shared and Submit and never deadlocks working/Close/Escape across mid-flight resets (MAJOR regression)", async () => {
    let resolveEnableShared!: (value: DeploymentTargetRecord) => void;
    let resolveDryRun!: (value: unknown) => void;

    invoke.mockImplementation((cmd: string) => {
      if (cmd === "list_deployment_targets") return Promise.resolve([INSTANCE_ALPHA]);
      if (cmd === "list_target_deploy_descriptors") return Promise.resolve([]);
      if (cmd === "ensure_shared_user_agents_target") {
        return new Promise<DeploymentTargetRecord>((res) => {
          resolveEnableShared = res;
        });
      }
      if (cmd === "batch_deploy_to_target") {
        return new Promise((res) => {
          resolveDryRun = res;
        });
      }
      return Promise.resolve({});
    });

    const onClose = vi.fn();
    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[demoSkill]}
        onClose={onClose}
        onDeployed={vi.fn()}
      />
    );
    await act(async () => {});

    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"]')!;
    const enableSharedBtn = [...dialog.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("Enable Shared (~/.agents/skills) Target")
    )!;
    const submitBtn = dialog.querySelector<HTMLButtonElement>('[data-testid="batch-target-submit-btn"]')!;
    const deployTab = dialog.querySelector<HTMLButtonElement>('[data-testid="batch-mode-deploy"]')!;
    const undeployTab = dialog.querySelector<HTMLButtonElement>('[data-testid="batch-mode-undeploy"]')!;
    const alphaOption = dialog.querySelector<HTMLButtonElement>(
      `[data-testid="batch-target-option-${INSTANCE_ALPHA.id}"]`
    )!;
    const closeBtn = [...dialog.querySelectorAll("button")].find(
      (b) => b.textContent?.trim() === "common.close"
    )!;

    // 1. Start Enable Shared -> Submit, tabs, target radios, and Close are ALL mutually excluded.
    await act(async () => {
      enableSharedBtn.click();
    });
    expect(submitBtn.disabled).toBe(true);
    expect(deployTab.disabled).toBe(true);
    expect(undeployTab.disabled).toBe(true);
    expect(alphaOption.disabled).toBe(true);
    expect(closeBtn.disabled).toBe(true);

    // Resolve Enable Shared -> controls unlock cleanly.
    await act(async () => {
      resolveEnableShared(SHARED_TARGET);
    });
    await act(async () => {});
    expect(submitBtn.disabled).toBe(false);
    expect(closeBtn.disabled).toBe(false);

    // 2. Start Submit dry-run, then force a skill-prop change mid-flight (bumping actionEpochRef
    //    via clearActionFeedback), then resolve the dry-run -> working MUST STILL release so
    //    both Close button and Escape work cleanly!
    await act(async () => {
      submitBtn.click();
    });
    expect(submitBtn.disabled).toBe(true);
    expect(closeBtn.disabled).toBe(true);

    const skillUpdated = makeSkill("s-2", "another-skill");
    mount(
      <BatchTargetDeployDialog
        open={true}
        skills={[skillUpdated]}
        onClose={onClose}
        onDeployed={vi.fn()}
      />
    );
    await act(async () => {
      resolveDryRun({
        ok: true,
        dry_run: true,
        target_id: SHARED_TARGET.id,
        deployed: [],
        failed: [],
      });
    });
    await act(async () => {});

    expect(closeBtn.disabled).toBe(false);
    expect(submitBtn.disabled).toBe(false);

    // Escape closes cleanly
    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", cancelable: true }));
    });
    expect(onClose).toHaveBeenCalledTimes(1);

    // Close button also closes cleanly
    await act(async () => {
      closeBtn.click();
    });
    expect(onClose).toHaveBeenCalledTimes(2);
  });
});
