import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  compareEffectiveSkillPaths,
  evaluateAllEffectiveLoadSurfaces,
  evaluateEffectiveLoadSurface,
  forgetDeploymentDbOnlyForEffectiveLoad,
  listEffectiveLoadSurfaces,
  loadSurfaceReadsetOverrides,
  parseSurfaceReadsetOverrides,
  previewEffectiveLoadDelta,
  reconcileGlobalPointersForEffectiveLoad,
  relinkSkillToTargetForEffectiveLoad,
  relinkTrackedDeploymentForEffectiveLoad,
  removeBrokenLinkForEffectiveLoad,
  resetSurfaceReadsetOverride,
  resolveInitialSurfaceId,
  saveSurfaceReadsetOverrides,
  scanTargetForEffectiveLoad,
  SURFACE_READSET_OVERRIDES_SETTING_KEY,
  undeploySkillFromTargetForEffectiveLoad,
  type AgentSurfaceSpec,
} from "./effectiveLoadApi";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

const SAMPLE_SURFACES: AgentSurfaceSpec[] = [
  {
    surface_id: "antigravity_cli",
    display_name: "Antigravity CLI",
    primary_agent_key: "antigravity",
    instance_target_id: null,
    read_roots: [
      {
        label: "Gemini Global",
        root: { kind: "global_agent_dir", agent_key: "gemini_cli", recursive: false },
        is_vendor_tier: false,
        target_id: "global:gemini_cli",
      },
      {
        label: "Antigravity Global",
        root: { kind: "global_agent_dir", agent_key: "antigravity", recursive: false },
        is_vendor_tier: false,
        target_id: "global:antigravity",
      },
      {
        label: "Shared (~/.agents/skills)",
        root: { kind: "shared_user_dir" },
        is_vendor_tier: false,
        target_id: "shared:user_agents",
      },
    ],
    collision_policy: "first_wins_by_name",
    prompt_format: "name_desc_path",
    honors_disable_model_invocation: false,
    token_budget: { ceiling_tokens: 20000, shared_budget_note: "Shared" },
    hidden: false,
    is_builtin: true,
  },
  {
    surface_id: "codex",
    display_name: "Codex CLI",
    primary_agent_key: "codex",
    instance_target_id: null,
    read_roots: [
      {
        label: "Codex Global",
        root: { kind: "global_agent_dir", agent_key: "codex", recursive: true },
        is_vendor_tier: false,
        target_id: "global:codex",
      },
    ],
    collision_policy: "loads_all_duplicates",
    prompt_format: "compact_name_path",
    honors_disable_model_invocation: true,
    token_budget: null,
    hidden: false,
    is_builtin: true,
  },
  {
    surface_id: "hermes",
    display_name: "Hermes (Default)",
    primary_agent_key: "hermes",
    instance_target_id: null,
    read_roots: [
      {
        label: "Hermes Global",
        root: { kind: "global_agent_dir", agent_key: "hermes", recursive: true },
        is_vendor_tier: false,
        target_id: "global:hermes",
      },
    ],
    collision_policy: "first_wins_by_name",
    prompt_format: "name_desc_path",
    honors_disable_model_invocation: false,
    token_budget: null,
    hidden: false,
    is_builtin: true,
  },
  {
    surface_id: "hermes:profile:acumatica-dev",
    display_name: "Hermes · acumatica-dev",
    primary_agent_key: "hermes",
    instance_target_id: "instance:hermes:profile:acumatica-dev",
    read_roots: [
      {
        label: "Hermes · acumatica-dev",
        root: {
          kind: "instance_target_dir",
          target_id: "instance:hermes:profile:acumatica-dev",
          recursive: true,
        },
        is_vendor_tier: false,
        target_id: "instance:hermes:profile:acumatica-dev",
      },
    ],
    collision_policy: "first_wins_by_name",
    prompt_format: "name_desc_path",
    honors_disable_model_invocation: false,
    token_budget: null,
    hidden: false,
    is_builtin: false,
  },
];

describe("effectiveLoadApi IPC wrappers", () => {
  beforeEach(() => {
    invoke.mockReset();
    invoke.mockResolvedValue(null);
  });

  it("calls list_effective_load_surfaces with includeHidden flag", async () => {
    await listEffectiveLoadSurfaces();
    expect(invoke).toHaveBeenCalledWith("list_effective_load_surfaces", {
      includeHidden: false,
    });

    await listEffectiveLoadSurfaces(true);
    expect(invoke).toHaveBeenCalledWith("list_effective_load_surfaces", {
      includeHidden: true,
    });
  });

  it("calls evaluate_effective_load_surface with exact camelCase args and defaults", async () => {
    await evaluateEffectiveLoadSurface({ surfaceId: "antigravity_cli" });
    expect(invoke).toHaveBeenCalledWith("evaluate_effective_load_surface", {
      surfaceId: "antigravity_cli",
      projectId: null,
      includeVendorTiers: true,
    });

    await evaluateEffectiveLoadSurface({
      surfaceId: "codex",
      projectId: "proj-1",
      includeVendorTiers: false,
    });
    expect(invoke).toHaveBeenCalledWith("evaluate_effective_load_surface", {
      surfaceId: "codex",
      projectId: "proj-1",
      includeVendorTiers: false,
    });
  });

  it("calls evaluate_all_effective_load_surfaces with optional params", async () => {
    await evaluateAllEffectiveLoadSurfaces();
    expect(invoke).toHaveBeenCalledWith("evaluate_all_effective_load_surfaces", {
      projectId: null,
      includeVendorTiers: true,
    });

    await evaluateAllEffectiveLoadSurfaces({
      projectId: "proj-2",
      includeVendorTiers: false,
    });
    expect(invoke).toHaveBeenCalledWith("evaluate_all_effective_load_surfaces", {
      projectId: "proj-2",
      includeVendorTiers: false,
    });
  });

  it("calls preview_effective_load_delta with simulation delta payload", async () => {
    const delta = {
      additions: [
        {
          target_id: "shared:user_agents",
          slug: "demo-skill",
          frontmatter_name: "demo-skill",
          description_len: 42,
        },
      ],
      removals: [{ target_id: "global:codex", slug_or_skill_id: "old-skill" }],
    };

    await previewEffectiveLoadDelta({
      surfaceId: "codex",
      projectId: "proj-1",
      includeVendorTiers: true,
      delta,
    });

    expect(invoke).toHaveBeenCalledWith("preview_effective_load_delta", {
      surfaceId: "codex",
      projectId: "proj-1",
      includeVendorTiers: true,
      delta,
    });
  });

  it("reads, saves, and resets surface read-set overrides", async () => {
    invoke.mockResolvedValueOnce(
      JSON.stringify({ antigravity_ide: { hidden: true, ceiling_tokens_override: 15000 } })
    );
    const loaded = await loadSurfaceReadsetOverrides();
    expect(invoke).toHaveBeenCalledWith("get_settings", {
      key: SURFACE_READSET_OVERRIDES_SETTING_KEY,
    });
    expect(loaded).toEqual({
      antigravity_ide: { hidden: true, ceiling_tokens_override: 15000 },
    });

    invoke.mockResolvedValueOnce(null);
    expect(await loadSurfaceReadsetOverrides()).toEqual({});

    invoke.mockResolvedValueOnce("");
    expect(await loadSurfaceReadsetOverrides()).toEqual({});

    invoke.mockResolvedValueOnce("not-valid-json{");
    await expect(loadSurfaceReadsetOverrides()).rejects.toThrow(
      /malformed JSON/i
    );

    expect(() => parseSurfaceReadsetOverrides("[]")).toThrow(/JSON object/i);
    expect(() => parseSurfaceReadsetOverrides('"hello"')).toThrow(/JSON object/i);

    const overrides = { antigravity_ide: { hidden: true } };
    await saveSurfaceReadsetOverrides(overrides);
    expect(invoke).toHaveBeenCalledWith("save_surface_readset_overrides", {
      overrides,
    });

    await resetSurfaceReadsetOverride("antigravity_ide");
    expect(invoke).toHaveBeenCalledWith("reset_surface_readset_override", {
      surfaceId: "antigravity_ide",
    });

    await resetSurfaceReadsetOverride();
    expect(invoke).toHaveBeenCalledWith("reset_surface_readset_override", {
      surfaceId: null,
    });
  });

  it("calls self-contained remediation commands with exact Rust-matching payloads", async () => {
    await undeploySkillFromTargetForEffectiveLoad("sk-1", "global:codex");
    expect(invoke).toHaveBeenCalledWith("undeploy_skill_from_target", {
      skillId: "sk-1",
      targetId: "global:codex",
      discardUnpushedCopyEdits: false,
      dryRun: false,
    });

    await undeploySkillFromTargetForEffectiveLoad("sk-1", "global:codex", {
      dryRun: true,
      discardUnpushedCopyEdits: true,
    });
    expect(invoke).toHaveBeenCalledWith("undeploy_skill_from_target", {
      skillId: "sk-1",
      targetId: "global:codex",
      discardUnpushedCopyEdits: true,
      dryRun: true,
    });

    await relinkTrackedDeploymentForEffectiveLoad("dep-99", {
      expectedLinkTarget: "/foreign/orca-cli",
      expectBrokenLink: false,
    });
    expect(invoke).toHaveBeenCalledWith("relink_tracked_deployment", {
      deploymentId: "dep-99",
      expectedLinkTarget: "/foreign/orca-cli",
      expectBrokenLink: false,
    });

    await compareEffectiveSkillPaths("/win/skill", "/lose/skill");
    expect(invoke).toHaveBeenCalledWith("compare_effective_skill_paths", {
      leftPath: "/win/skill",
      rightPath: "/lose/skill",
    });

    await relinkSkillToTargetForEffectiveLoad("sk-2", "global:claude_code");
    expect(invoke).toHaveBeenCalledWith("deploy_skill_to_target", {
      skillId: "sk-2",
      targetId: "global:claude_code",
      modeOverride: null,
      categoryRelDir: null,
      forceOverwriteDiverged: false,
      dryRun: false,
    });

    await forgetDeploymentDbOnlyForEffectiveLoad("dep-99");
    expect(invoke).toHaveBeenCalledWith("forget_deployment_db_only", {
      deploymentId: "dep-99",
      markExternalOwned: true,
      requireMissingOnDisk: false,
    });

    await forgetDeploymentDbOnlyForEffectiveLoad("dep-99", {
      markExternalOwned: false,
      requireMissingOnDisk: true,
    });
    expect(invoke).toHaveBeenCalledWith("forget_deployment_db_only", {
      deploymentId: "dep-99",
      markExternalOwned: false,
      requireMissingOnDisk: true,
    });

    await removeBrokenLinkForEffectiveLoad("entry-42");
    expect(invoke).toHaveBeenCalledWith("remove_broken_link_entry", {
      entryId: "entry-42",
      dryRun: false,
    });

    await scanTargetForEffectiveLoad("global:claude_code");
    expect(invoke).toHaveBeenCalledWith("scan_deployment_target", {
      targetId: "global:claude_code",
    });

    await reconcileGlobalPointersForEffectiveLoad();
    expect(invoke).toHaveBeenCalledWith("reconcile_global_deployment_pointers", {
      targetId: null,
      dryRun: false,
    });
  });
});

describe("resolveInitialSurfaceId deep-link precedence", () => {
  it("resolves ?surface exact and case-insensitive matches first", () => {
    expect(
      resolveInitialSurfaceId(SAMPLE_SURFACES, {
        surface: "codex",
        agent: "antigravity",
      })
    ).toBe("codex");

    expect(
      resolveInitialSurfaceId(SAMPLE_SURFACES, { surface: "ANTIGRAVITY_CLI" })
    ).toBe("antigravity_cli");
  });

  it("resolves ?target matching instance_target_id before read roots", () => {
    expect(
      resolveInitialSurfaceId(SAMPLE_SURFACES, {
        target: "instance:hermes:profile:acumatica-dev",
      })
    ).toBe("hermes:profile:acumatica-dev");

    expect(
      resolveInitialSurfaceId(SAMPLE_SURFACES, { target: "global:codex" })
    ).toBe("codex");
  });

  it("resolves ?agent preferring built-in non-instance surface", () => {
    expect(
      resolveInitialSurfaceId(SAMPLE_SURFACES, { agent: "antigravity" })
    ).toBe("antigravity_cli");
    expect(
      resolveInitialSurfaceId(SAMPLE_SURFACES, { agent: "hermes" })
    ).toBe("hermes");
  });

  it("falls back to first visible surface or null when empty", () => {
    expect(resolveInitialSurfaceId(SAMPLE_SURFACES, {})).toBe("antigravity_cli");
    expect(resolveInitialSurfaceId([], { surface: "codex" })).toBeNull();
  });
});
