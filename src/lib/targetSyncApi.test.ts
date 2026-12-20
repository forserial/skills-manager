import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  adoptTargetEntry,
  auditLibrarySkillIdentity,
  batchDeployToTarget,
  batchUndeployFromTarget,
  bindDivergedInboxEntryAsCopy,
  canLinkInboxEntry,
  checkTargetDeployIdentity,
  classifyDeploymentSync,
  classifyTargetDeployments,
  convertCopyToSymlink,
  deploySkillToTarget,
  describeIncompleteScans,
  discoverHermesProfiles,
  discoverWslTargets,
  ensureSharedUserAgentsTarget,
  forgetDeploymentDbOnly,
  formatOwnerHintLabel,
  getProjectDetail,
  getTargetEntryOrDeploymentDiff,
  isWslUncPath,
  linkIdenticalForTarget,
  listDeploymentTargets,
  listInboxItems,
  listTargetDeployDescriptors,
  mergeWithTarget,
  pullFromTarget,
  pushToTarget,
  reconcileGlobalDeploymentPointers,
  registerAgentInstanceTarget,
  relinkTrackedDeployment,
  removeBrokenLinkEntry,
  removeRedundantProjectSkill,
  scanAllDeploymentTargets,
  scanDeploymentTarget,
  setDeploymentTargetEnabled,
  setInboxEntryDisposition,
  setTargetAutoLinkIdentical,
  summarizeScanBatch,
  undeploySkillFromTarget,
  type DeploymentTargetRecord,
  type InboxItemDto,
  type TargetScanSummaryDto,
} from "./targetSyncApi";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

beforeEach(() => {
  invoke.mockReset();
  invoke.mockResolvedValue({});
});

describe("targetSyncApi IPC wrappers", () => {
  it("invokes all 7 two-way target sync commands with exact camelCase arguments", async () => {
    await classifyDeploymentSync("dep-1");
    expect(invoke).toHaveBeenLastCalledWith("classify_deployment_sync", {
      deploymentId: "dep-1",
    });

    await classifyTargetDeployments("target-1");
    expect(invoke).toHaveBeenLastCalledWith("classify_target_deployments", {
      targetId: "target-1",
    });

    await pullFromTarget("dep-1", { force: true, dryRun: false });
    expect(invoke).toHaveBeenLastCalledWith("pull_from_target", {
      deploymentId: "dep-1",
      force: true,
      dryRun: false,
    });

    await pushToTarget("dep-2");
    expect(invoke).toHaveBeenLastCalledWith("push_to_target", {
      deploymentId: "dep-2",
      force: false,
      dryRun: false,
    });

    await mergeWithTarget("dep-3", {
      resolutions: [
        { path: "SKILL.md", strategy: "keep_target" },
        { path: "notes.md", strategy: "keep_library" },
      ],
      expectedWitness: "witness-abc",
      dryRun: false,
    });
    expect(invoke).toHaveBeenLastCalledWith("merge_with_target", {
      deploymentId: "dep-3",
      resolutions: [
        { path: "SKILL.md", strategy: "keep_target" },
        { path: "notes.md", strategy: "keep_library" },
      ],
      expectedWitness: "witness-abc",
      dryRun: false,
    });

    await getTargetEntryOrDeploymentDiff({ deploymentId: "dep-3" });
    expect(invoke).toHaveBeenLastCalledWith("get_target_entry_or_deployment_diff", {
      deploymentId: "dep-3",
      inboxEntryId: null,
    });

    await bindDivergedInboxEntryAsCopy("entry-div-1");
    expect(invoke).toHaveBeenLastCalledWith("bind_diverged_inbox_entry_as_copy", {
      entryId: "entry-div-1",
    });

    await removeRedundantProjectSkill("proj-1", "handoff", "freehand", false);
    expect(invoke).toHaveBeenLastCalledWith("remove_redundant_project_skill", {
      projectId: "proj-1",
      skillRelativePath: "handoff",
      agent: "freehand",
      allowDiscardEdits: false,
    });

    await convertCopyToSymlink("dep-4", { dryRun: true });
    expect(invoke).toHaveBeenLastCalledWith("convert_copy_to_symlink", {
      deploymentId: "dep-4",
      dryRun: true,
    });

    await linkIdenticalForTarget("instance:hermes:profile:cadence");
    expect(invoke).toHaveBeenLastCalledWith("link_identical_for_target", {
      targetId: "instance:hermes:profile:cadence",
      dryRun: false,
    });
  });

  it("invokes all 10 target discovery, scan, inbox, adopt, and profile toggle commands", async () => {
    await discoverHermesProfiles();
    expect(invoke).toHaveBeenLastCalledWith("discover_hermes_profiles");

    await registerAgentInstanceTarget({
      agentKey: "hermes",
      instanceKey: "wsl:openclaw",
      displayName: "Hermes (openclaw)",
      skillsDir: "\\\\wsl.localhost\\openclaw\\home\\openclaw\\.hermes\\skills",
      recursiveScan: true,
      syncModeOverride: "copy",
    });
    expect(invoke).toHaveBeenLastCalledWith("register_agent_instance_target", {
      agentKey: "hermes",
      instanceKey: "wsl:openclaw",
      displayName: "Hermes (openclaw)",
      skillsDir: "\\\\wsl.localhost\\openclaw\\home\\openclaw\\.hermes\\skills",
      recursiveScan: true,
      syncModeOverride: "copy",
    });

    await listDeploymentTargets({ kind: "agent_instance", includeHidden: true });
    expect(invoke).toHaveBeenLastCalledWith("list_deployment_targets", {
      kind: "agent_instance",
      includeHidden: true,
    });

    await scanDeploymentTarget("target-1");
    expect(invoke).toHaveBeenLastCalledWith("scan_deployment_target", {
      targetId: "target-1",
    });

    await scanAllDeploymentTargets({ includeHidden: true });
    expect(invoke).toHaveBeenLastCalledWith("scan_all_deployment_targets", {
      includeHidden: true,
    });

    await listInboxItems({
      targetId: "target-1",
      includeBundled: true,
      includeIgnored: false,
    });
    expect(invoke).toHaveBeenLastCalledWith("list_inbox_items", {
      targetId: "target-1",
      includeBundled: true,
      includeIgnored: false,
    });

    await setInboxEntryDisposition("entry-1", "external_owned");
    expect(invoke).toHaveBeenLastCalledWith("set_inbox_entry_disposition", {
      entryId: "entry-1",
      disposition: "external_owned",
    });

    await adoptTargetEntry("entry-2", {
      nameOverride: "smart-home-stack",
      preferLink: true,
      dryRun: false,
    });
    expect(invoke).toHaveBeenLastCalledWith("adopt_target_entry", {
      entryId: "entry-2",
      nameOverride: "smart-home-stack",
      preferLink: true,
      dryRun: false,
    });

    await setTargetAutoLinkIdentical("target-1", true);
    expect(invoke).toHaveBeenLastCalledWith("set_target_auto_link_identical", {
      targetId: "target-1",
      enabled: true,
    });

    await setDeploymentTargetEnabled("target-1", false);
    expect(invoke).toHaveBeenLastCalledWith("set_deployment_target_enabled", {
      targetId: "target-1",
      enabled: false,
    });

    await getProjectDetail("proj-1");
    expect(invoke).toHaveBeenLastCalledWith("get_project_detail", {
      projectId: "proj-1",
    });
  });

  it("invokes all Wave 2 target deploy, shared dir, WSL discovery, reconcile, broken-link, forget, and identity commands", async () => {
    await deploySkillToTarget("skill-1", "shared:user_agents", {
      modeOverride: "copy",
      categoryRelDir: "ops",
      forceOverwriteDiverged: true,
      dryRun: true,
    });
    expect(invoke).toHaveBeenLastCalledWith("deploy_skill_to_target", {
      skillId: "skill-1",
      targetId: "shared:user_agents",
      modeOverride: "copy",
      categoryRelDir: "ops",
      forceOverwriteDiverged: true,
      dryRun: true,
    });

    await undeploySkillFromTarget("skill-1", "shared:user_agents", {
      discardUnpushedCopyEdits: true,
      dryRun: false,
    });
    expect(invoke).toHaveBeenLastCalledWith("undeploy_skill_from_target", {
      skillId: "skill-1",
      targetId: "shared:user_agents",
      discardUnpushedCopyEdits: true,
      dryRun: false,
    });

    await batchDeployToTarget(["skill-1", "skill-2"], "instance:hermes:profile:cadence", {
      dry_run: true,
    });
    expect(invoke).toHaveBeenLastCalledWith("batch_deploy_to_target", {
      skillIds: ["skill-1", "skill-2"],
      targetId: "instance:hermes:profile:cadence",
      opts: { dry_run: true },
    });

    await ensureSharedUserAgentsTarget();
    expect(invoke).toHaveBeenLastCalledWith("ensure_shared_user_agents_target");

    await discoverWslTargets({ dryRun: true });
    expect(invoke).toHaveBeenLastCalledWith("discover_wsl_targets", { dryRun: true });

    await reconcileGlobalDeploymentPointers({ targetId: "global:claude_code", dryRun: false });
    expect(invoke).toHaveBeenLastCalledWith("reconcile_global_deployment_pointers", {
      targetId: "global:claude_code",
      dryRun: false,
    });

    await removeBrokenLinkEntry("entry-broken-1", { dryRun: false });
    expect(invoke).toHaveBeenLastCalledWith("remove_broken_link_entry", {
      entryId: "entry-broken-1",
      dryRun: false,
    });

    invoke.mockResolvedValueOnce({ removed: true });
    const forgetResult = await forgetDeploymentDbOnly("dep-foreign-1");
    expect(forgetResult).toBeUndefined();
    expect(invoke).toHaveBeenLastCalledWith("forget_deployment_db_only", {
      deploymentId: "dep-foreign-1",
      markExternalOwned: true,
      requireMissingOnDisk: false,
    });

    await forgetDeploymentDbOnly("dep-missing-1", false, { requireMissingOnDisk: true });
    expect(invoke).toHaveBeenLastCalledWith("forget_deployment_db_only", {
      deploymentId: "dep-missing-1",
      markExternalOwned: false,
      requireMissingOnDisk: true,
    });

    await relinkTrackedDeployment({
      deploymentId: "dep-foreign-2",
      expectedLinkTarget: "/home/.agents/skills/orca-cli",
      expectBrokenLink: false,
    });
    expect(invoke).toHaveBeenLastCalledWith("relink_tracked_deployment", {
      deploymentId: "dep-foreign-2",
      expectedLinkTarget: "/home/.agents/skills/orca-cli",
      expectBrokenLink: false,
    });

    await relinkTrackedDeployment({ deploymentId: "dep-broken-1" });
    expect(invoke).toHaveBeenLastCalledWith("relink_tracked_deployment", {
      deploymentId: "dep-broken-1",
      expectedLinkTarget: null,
      expectBrokenLink: null,
    });

    await listTargetDeployDescriptors();
    expect(invoke).toHaveBeenLastCalledWith("list_target_deploy_descriptors");

    await auditLibrarySkillIdentity();
    expect(invoke).toHaveBeenLastCalledWith("audit_library_skill_identity");

    await checkTargetDeployIdentity("skill-2", "shared:user_agents", "handoff-2");
    expect(invoke).toHaveBeenLastCalledWith("check_target_deploy_identity", {
      skillId: "skill-2",
      targetId: "shared:user_agents",
      destRelPath: "handoff-2",
    });
  });

  it("batchUndeployFromTarget reports mixed undeployed, not_deployed, and protected failures without discarding edits", async () => {
    invoke.mockImplementation(async (cmd: string, args?: { skillId?: string }) => {
      if (cmd !== "undeploy_skill_from_target") return {};
      if (args?.skillId === "s-ok") {
        return {
          ok: true,
          dry_run: false,
          changed: true,
          removed_from_disk: true,
          removed_db_record: true,
          skill_id: "s-ok",
          skill_name: "ok-skill",
          target_id: "instance:hermes:profile:alpha",
          target_display_name: "Hermes (alpha)",
          target_kind: "agent_instance",
          deployment_id: "dep-1",
        };
      }
      if (args?.skillId === "s-missing") {
        return {
          ok: true,
          dry_run: false,
          changed: false,
          removed_from_disk: false,
          removed_db_record: false,
          skill_id: "s-missing",
          skill_name: "missing-skill",
          target_id: "instance:hermes:profile:alpha",
          target_display_name: "Hermes (alpha)",
          target_kind: "agent_instance",
        };
      }
      throw {
        kind: "target_conflict",
        message: "Target copy has unpushed local edits",
      };
    });

    const outcome = await batchUndeployFromTarget(
      ["s-ok", "s-not-deployed", "s-missing", "s-protected"],
      "instance:hermes:profile:alpha",
      { deployedSkillIds: new Set(["s-ok", "s-missing", "s-protected"]) }
    );

    expect(outcome.ok).toBe(false);
    expect(outcome.undeployed.map((u) => u.skill_id)).toEqual(["s-ok"]);
    expect(outcome.skipped.map((s) => s.skill_id)).toEqual(["s-not-deployed", "s-missing"]);
    expect(outcome.failed).toEqual([
      {
        skill_id: "s-protected",
        error_kind: "target_conflict",
        message: "Target copy has unpushed local edits",
      },
    ]);
    // Preserves discardUnpushedCopyEdits: false and skips s-not-deployed cleanly.
    expect(invoke).toHaveBeenCalledTimes(3);
    expect(invoke).toHaveBeenCalledWith("undeploy_skill_from_target", {
      skillId: "s-ok",
      targetId: "instance:hermes:profile:alpha",
      discardUnpushedCopyEdits: false,
      dryRun: false,
    });
  });
});

describe("canLinkInboxEntry and isWslUncPath policy helpers", () => {
  const baseItem: InboxItemDto = {
    id: "entry-1",
    target_id: "global:hermes",
    target_kind: "global_agent",
    target_display_name: "Hermes Agent",
    agent_key: "hermes",
    instance_key: null,
    relative_path: "taught/smart-home-stack",
    found_path: "C:\\Users\\me\\AppData\\Local\\hermes\\skills\\taught\\smart-home-stack",
    frontmatter_name: "smart-home-stack",
    fingerprint: "abc",
    ownership_class: "agent_authored",
    matched_skill_id: null,
    matched_skill_name: null,
    user_disposition: "inbox",
    first_seen_at: 1,
    last_seen_at: 2,
    provenance: null,
  };

  const symlinkTarget: DeploymentTargetRecord = {
    id: "global:hermes",
    kind: "global_agent",
    agent_key: "hermes",
    instance_key: null,
    project_id: null,
    display_name: "Hermes Agent",
    skills_dir: "C:\\Users\\me\\AppData\\Local\\hermes\\skills",
    disabled_dir: null,
    recursive_scan: true,
    sync_mode_override: null,
    auto_link_identical: false,
    discovery_source: "builtin",
    enabled: true,
    hidden: false,
    created_at: 1,
    updated_at: 2,
  };

  it("allows linking agent_authored skills on symlink-capable local targets", () => {
    expect(canLinkInboxEntry(baseItem, symlinkTarget)).toBe(true);
  });

  it("allows opt-in linking for local copy-default Windows Hermes profiles when backend can_link is true", () => {
    const copyDefaultProfile: DeploymentTargetRecord = {
      ...symlinkTarget,
      id: "instance:hermes:profile:cadence",
      kind: "agent_instance",
      instance_key: "profile:cadence",
      sync_mode_override: "copy",
    };
    expect(
      canLinkInboxEntry(
        { ...baseItem, can_link: true, default_binding_mode: "copy" },
        copyDefaultProfile
      )
    ).toBe(true);
    expect(canLinkInboxEntry(baseItem, copyDefaultProfile)).toBe(true);
  });

  it("respects authoritative can_link=false and forbids bundled, Hub, WSL UNC, and shared Antigravity targets", () => {
    expect(
      canLinkInboxEntry(
        {
          ...baseItem,
          can_link: false,
          cannot_link_reason: "Hub-installed skill (.hub/lock.json)",
        },
        symlinkTarget
      )
    ).toBe(false);
    expect(
      canLinkInboxEntry({ ...baseItem, ownership_class: "vendor_bundled_edited" }, symlinkTarget)
    ).toBe(false);
    expect(
      canLinkInboxEntry({ ...baseItem, ownership_class: "vendor_bundled" }, symlinkTarget)
    ).toBe(false);
    expect(
      canLinkInboxEntry({ ...baseItem, ownership_class: "third_party" }, symlinkTarget)
    ).toBe(false);
    expect(
      canLinkInboxEntry({ ...baseItem, ownership_class: "broken_link" }, symlinkTarget)
    ).toBe(false);
    expect(
      canLinkInboxEntry({
        ...baseItem,
        found_path: "//wsl.localhost/openclaw/home/openclaw/.hermes/skills/foo",
      })
    ).toBe(false);
    expect(
      canLinkInboxEntry({
        ...baseItem,
        target_kind: "project_dir",
        agent_key: "antigravity",
      })
    ).toBe(false);
    expect(
      canLinkInboxEntry({
        ...baseItem,
        target_kind: "project_dir",
        agent_key: "cline",
        instance_key: ".agents/skills",
      })
    ).toBe(false);

    // All WSL UNC spellings (backslash, forward-slash, verbatim, case-insensitive)
    expect(isWslUncPath("\\\\wsl.localhost\\openclaw\\home\\openclaw\\.hermes\\skills")).toBe(true);
    expect(isWslUncPath("\\\\wsl$\\Ubuntu\\home\\me\\.hermes\\skills")).toBe(true);
    expect(isWslUncPath("//wsl.localhost/openclaw/home/openclaw/.hermes/skills")).toBe(true);
    expect(isWslUncPath("//wsl$/Ubuntu/home/me/.hermes/skills")).toBe(true);
    expect(isWslUncPath("\\\\?\\UNC\\wsl.localhost\\openclaw\\home\\openclaw\\.hermes\\skills")).toBe(true);
    expect(isWslUncPath("\\\\?\\UNC\\wsl$\\Ubuntu\\home\\me\\.hermes\\skills")).toBe(true);
    expect(isWslUncPath("//?/UNC/wsl.localhost/openclaw/home/openclaw/.hermes/skills")).toBe(true);
    expect(isWslUncPath("//?/unc/WSL$/Ubuntu/home/me/.hermes/skills")).toBe(true);

    // Non-WSL paths
    expect(isWslUncPath("C:\\Users\\me\\.hermes\\skills")).toBe(false);
    expect(isWslUncPath("\\\\fileserver\\share\\wsl.localhost\\skills")).toBe(false);
    expect(isWslUncPath("\\\\wsl.localhost.evil\\share\\skills")).toBe(false);
  });

  it("partitions complete, incomplete/stale, and offline scan summaries separately", () => {
    const baseSummary: TargetScanSummaryDto = {
      target_id: "t1",
      display_name: "T1",
      kind: "agent_instance",
      agent_key: "hermes",
      complete: true,
      skipped_offline: false,
      tracked_deployments: 1,
      reconciled_symlinks: 0,
      agent_authored_count: 0,
      vendor_bundled_count: 0,
      vendor_bundled_edited_count: 0,
      library_match_count: 0,
      library_diverged_count: 0,
      third_party_count: 0,
      pruned_entries: 0,
    };
    expect(
      summarizeScanBatch([
        baseSummary,
        { ...baseSummary, target_id: "t2", complete: false, skip_reason: "stale_scan_epoch" },
        { ...baseSummary, target_id: "t3", complete: false, skipped_offline: true },
      ])
    ).toEqual({ completed: 1, incomplete: 1, offline: 1 });

    expect(
      describeIncompleteScans([
        baseSummary,
        {
          ...baseSummary,
          target_id: "t2",
          display_name: "Hermes (Cadence)",
          complete: false,
          skip_reason: "stale_scan_epoch",
        },
        {
          ...baseSummary,
          target_id: "t4",
          display_name: "Codex",
          complete: false,
          skip_reason: null,
        },
        { ...baseSummary, target_id: "t3", complete: false, skipped_offline: true },
      ])
    ).toEqual({
      staleCount: 1,
      partialCount: 1,
      otherCount: 0,
      targets: [
        { targetId: "t2", displayName: "Hermes (Cadence)", reason: "stale_scan_epoch" },
        { targetId: "t4", displayName: "Codex", reason: null },
      ],
    });
  });

  it("maps known owner_hint tokens to human labels and preserves unknown values", () => {
    const t = (_key: string, opts?: Record<string, unknown>) =>
      String(opts?.defaultValue ?? _key);
    expect(formatOwnerHintLabel("orca", t)).toBe("Orca");
    expect(formatOwnerHintLabel("hindsight", t)).toBe("Hindsight");
    expect(formatOwnerHintLabel("cua-driver", t)).toBe("CUA Driver");
    expect(formatOwnerHintLabel("hermes_hub", t)).toBe("Hermes Hub");
    expect(formatOwnerHintLabel("codex_system", t)).toBe("Codex System");
    expect(formatOwnerHintLabel("claude_synced", t)).toBe("Claude Synced");
    expect(formatOwnerHintLabel("dev_override", t)).toBe("Dev Override");
    expect(formatOwnerHintLabel("hermes_bundled", t)).toBe("Hermes Bundled");
    expect(formatOwnerHintLabel("broken_link", t)).toBe("Broken Link");
    expect(formatOwnerHintLabel("custom_vendor", t)).toBe("custom_vendor");
    expect(formatOwnerHintLabel(null, t)).toBeNull();
  });
});
