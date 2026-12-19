import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  adoptTargetEntry,
  bindDivergedInboxEntryAsCopy,
  canLinkInboxEntry,
  classifyDeploymentSync,
  classifyTargetDeployments,
  convertCopyToSymlink,
  discoverHermesProfiles,
  getProjectDetail,
  getTargetEntryOrDeploymentDiff,
  isWslUncPath,
  linkIdenticalForTarget,
  listDeploymentTargets,
  listInboxItems,
  mergeWithTarget,
  pullFromTarget,
  pushToTarget,
  registerAgentInstanceTarget,
  removeRedundantProjectSkill,
  scanAllDeploymentTargets,
  scanDeploymentTarget,
  setDeploymentTargetEnabled,
  setInboxEntryDisposition,
  setTargetAutoLinkIdentical,
  summarizeScanBatch,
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
  });
});
