import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  addPresetInclude,
  applySelectedTargetBindingSuggestions,
  bindPresetToTarget,
  extractCorePreset,
  getAllTargetPresetDrifts,
  getPresetComposition,
  getPresetDirectSkillCount,
  getPresetEffectiveSkillCount,
  getPresetInheritedSkillCount,
  getTargetPresetDrift,
  isTargetPresetDriftClean,
  listTargetPresetBindings,
  listTargetSkillExclusions,
  previewDeletePreset,
  previewExtractCorePreset,
  previewTargetPresetReconcile,
  reconcileAllTargetPresets,
  reconcileTargetPresets,
  removePresetInclude,
  setPresetIncludes,
  setTargetSkillExclusion,
  suggestTargetPresetBindings,
  summarizeTargetPresetDrift,
  unbindPresetFromTarget,
  type TargetPresetDriftReport,
} from "../presetBindingsApi";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

function makeDriftReport(
  overrides: Partial<TargetPresetDriftReport> = {},
): TargetPresetDriftReport {
  return {
    target_id: "global:codex",
    target_display_name: "Codex",
    target_kind: "global_agent",
    target_enabled: true,
    reachability: "online",
    bound_presets: [{ id: "preset-core", name: "Core" }],
    desired_count: 4,
    in_sync_count: 4,
    missing_count: 0,
    blocked_disabled_count: 0,
    blocked_foreign_count: 0,
    excluded_present_count: 0,
    excluded_absent_count: 0,
    ad_hoc_extra_count: 1,
    is_drifted: false,
    items: [],
    ...overrides,
  };
}

describe("presetBindingsApi IPC wrappers", () => {
  beforeEach(() => {
    invoke.mockReset();
    invoke.mockResolvedValue(null);
  });

  it("calls composable preset DAG wrappers with exact Rust Tauri command names and camelCase args", async () => {
    await getPresetComposition("preset-a");
    expect(invoke).toHaveBeenLastCalledWith("get_preset_composition", {
      presetId: "preset-a",
    });

    await setPresetIncludes("preset-a", ["preset-core", "preset-tools"]);
    expect(invoke).toHaveBeenLastCalledWith("set_preset_includes", {
      presetId: "preset-a",
      includedPresetIds: ["preset-core", "preset-tools"],
    });

    await addPresetInclude("preset-a", "preset-core");
    expect(invoke).toHaveBeenLastCalledWith("add_preset_include", {
      presetId: "preset-a",
      includedPresetId: "preset-core",
    });

    await removePresetInclude("preset-a", "preset-core");
    expect(invoke).toHaveBeenLastCalledWith("remove_preset_include", {
      presetId: "preset-a",
      includedPresetId: "preset-core",
    });

    await previewDeletePreset("preset-core");
    expect(invoke).toHaveBeenLastCalledWith("preview_delete_preset", {
      id: "preset-core",
    });
  });

  it("calls preview_extract_core_preset and extract_core_preset with default nulls and explicit options", async () => {
    await previewExtractCorePreset({
      newName: "Shared Core",
      sourcePresetIds: ["preset-a", "preset-b"],
    });
    expect(invoke).toHaveBeenLastCalledWith("preview_extract_core_preset", {
      newName: "Shared Core",
      description: null,
      icon: null,
      sourcePresetIds: ["preset-a", "preset-b"],
      minOverlap: null,
    });

    await extractCorePreset({
      newName: "Shared Core",
      description: "Common foundation",
      icon: "layers",
      sourcePresetIds: ["preset-a", "preset-b", "preset-c"],
      minOverlap: 2,
    });
    expect(invoke).toHaveBeenLastCalledWith("extract_core_preset", {
      newName: "Shared Core",
      description: "Common foundation",
      icon: "layers",
      sourcePresetIds: ["preset-a", "preset-b", "preset-c"],
      minOverlap: 2,
    });
  });

  it("calls list_target_preset_bindings and list_target_skill_exclusions with null defaults and filters", async () => {
    await listTargetPresetBindings();
    expect(invoke).toHaveBeenLastCalledWith("list_target_preset_bindings", {
      targetId: null,
      presetId: null,
    });

    await listTargetPresetBindings({
      targetId: "global:codex",
      presetId: "preset-core",
    });
    expect(invoke).toHaveBeenLastCalledWith("list_target_preset_bindings", {
      targetId: "global:codex",
      presetId: "preset-core",
    });

    await listTargetSkillExclusions();
    expect(invoke).toHaveBeenLastCalledWith("list_target_skill_exclusions", {
      targetId: null,
      skillId: null,
    });

    await listTargetSkillExclusions({
      targetId: "global:codex",
      skillId: "skill-1",
    });
    expect(invoke).toHaveBeenLastCalledWith("list_target_skill_exclusions", {
      targetId: "global:codex",
      skillId: "skill-1",
    });
  });

  it("calls bind_preset_to_target, unbind_preset_from_target, and set_target_skill_exclusion with exact defaults", async () => {
    await bindPresetToTarget({
      targetId: "global:codex",
      presetId: "preset-core",
    });
    expect(invoke).toHaveBeenLastCalledWith("bind_preset_to_target", {
      targetId: "global:codex",
      presetId: "preset-core",
      reconcileNow: false,
    });

    await bindPresetToTarget({
      targetId: "global:codex",
      presetId: "preset-core",
      reconcileNow: true,
    });
    expect(invoke).toHaveBeenLastCalledWith("bind_preset_to_target", {
      targetId: "global:codex",
      presetId: "preset-core",
      reconcileNow: true,
    });

    await unbindPresetFromTarget({
      targetId: "global:codex",
      presetId: "preset-core",
    });
    expect(invoke).toHaveBeenLastCalledWith("unbind_preset_from_target", {
      targetId: "global:codex",
      presetId: "preset-core",
      keepDeployed: null,
      allowDiscardCopyEdits: false,
      dryRun: false,
    });

    await unbindPresetFromTarget({
      targetId: "global:codex",
      presetId: "preset-core",
      keepDeployed: true,
      allowDiscardCopyEdits: true,
      dryRun: true,
    });
    expect(invoke).toHaveBeenLastCalledWith("unbind_preset_from_target", {
      targetId: "global:codex",
      presetId: "preset-core",
      keepDeployed: true,
      allowDiscardCopyEdits: true,
      dryRun: true,
    });

    await setTargetSkillExclusion({
      targetId: "global:codex",
      skillId: "skill-noisy",
      excluded: true,
    });
    expect(invoke).toHaveBeenLastCalledWith("set_target_skill_exclusion", {
      targetId: "global:codex",
      skillId: "skill-noisy",
      excluded: true,
      reason: null,
      reconcileNow: false,
    });

    await setTargetSkillExclusion({
      targetId: "global:codex",
      skillId: "skill-noisy",
      excluded: true,
      reason: "Too verbose for Codex",
      reconcileNow: true,
    });
    expect(invoke).toHaveBeenLastCalledWith("set_target_skill_exclusion", {
      targetId: "global:codex",
      skillId: "skill-noisy",
      excluded: true,
      reason: "Too verbose for Codex",
      reconcileNow: true,
    });
  });

  it("calls drift, reconcile preview, single/batch reconcile, and suggestion wrappers", async () => {
    await getTargetPresetDrift("global:codex");
    expect(invoke).toHaveBeenLastCalledWith("get_target_preset_drift", {
      targetId: "global:codex",
    });

    await getAllTargetPresetDrifts();
    expect(invoke).toHaveBeenLastCalledWith("get_all_target_preset_drifts", {
      targetIds: null,
    });

    await getAllTargetPresetDrifts(["global:codex", "instance:hermes:wsl:ubuntu"]);
    expect(invoke).toHaveBeenLastCalledWith("get_all_target_preset_drifts", {
      targetIds: ["global:codex", "instance:hermes:wsl:ubuntu"],
    });

    await previewTargetPresetReconcile({ targetId: "global:codex" });
    expect(invoke).toHaveBeenLastCalledWith("preview_target_preset_reconcile", {
      targetId: "global:codex",
      pruneExtras: false,
      includeSurfaceImpact: true,
    });

    await previewTargetPresetReconcile({
      targetId: "global:codex",
      pruneExtras: true,
      includeSurfaceImpact: false,
    });
    expect(invoke).toHaveBeenLastCalledWith("preview_target_preset_reconcile", {
      targetId: "global:codex",
      pruneExtras: true,
      includeSurfaceImpact: false,
    });

    await reconcileTargetPresets({ targetId: "global:codex" });
    expect(invoke).toHaveBeenLastCalledWith("reconcile_target_presets", {
      targetId: "global:codex",
      pruneExtras: false,
      allowDiscardCopyEdits: false,
      dryRun: false,
    });

    await reconcileTargetPresets({
      targetId: "global:codex",
      pruneExtras: true,
      allowDiscardCopyEdits: true,
      dryRun: true,
    });
    expect(invoke).toHaveBeenLastCalledWith("reconcile_target_presets", {
      targetId: "global:codex",
      pruneExtras: true,
      allowDiscardCopyEdits: true,
      dryRun: true,
    });

    await reconcileAllTargetPresets();
    expect(invoke).toHaveBeenLastCalledWith("reconcile_all_target_presets", {
      presetId: null,
      pruneExtras: false,
      allowDiscardCopyEdits: false,
      dryRun: false,
    });

    await reconcileAllTargetPresets({
      presetId: "preset-core",
      pruneExtras: true,
      allowDiscardCopyEdits: true,
      dryRun: true,
    });
    expect(invoke).toHaveBeenLastCalledWith("reconcile_all_target_presets", {
      presetId: "preset-core",
      pruneExtras: true,
      allowDiscardCopyEdits: true,
      dryRun: true,
    });

    await suggestTargetPresetBindings();
    expect(invoke).toHaveBeenLastCalledWith("suggest_target_preset_bindings", {
      targetId: null,
      apply: false,
    });

    await suggestTargetPresetBindings({
      targetId: "global:codex",
      apply: true,
    });
    expect(invoke).toHaveBeenLastCalledWith("suggest_target_preset_bindings", {
      targetId: "global:codex",
      apply: true,
    });

    const selections = [
      {
        target_id: "global:codex",
        preset_id: "preset-core",
        excluded_skill_ids: ["skill-1"],
      },
    ];
    await applySelectedTargetBindingSuggestions(selections);
    expect(invoke).toHaveBeenLastCalledWith(
      "apply_selected_target_binding_suggestions",
      { selections },
    );
  });
});

describe("presetBindingsApi pure helpers", () => {
  it("computes direct, effective, and inherited preset skill counts safely", () => {
    expect(getPresetDirectSkillCount({ skill_count: 3 })).toBe(3);
    expect(getPresetEffectiveSkillCount({ skill_count: 3 })).toBe(3);
    expect(getPresetInheritedSkillCount({ skill_count: 3 })).toBe(0);

    const composed = {
      skill_count: 2,
      direct_skill_count: 2,
      effective_skill_count: 7,
    };
    expect(getPresetDirectSkillCount(composed)).toBe(2);
    expect(getPresetEffectiveSkillCount(composed)).toBe(7);
    expect(getPresetInheritedSkillCount(composed)).toBe(5);

    // Defensive clamp if a stale fixture ever sets effective < direct.
    expect(
      getPresetInheritedSkillCount({
        skill_count: 4,
        direct_skill_count: 4,
        effective_skill_count: 2,
      }),
    ).toBe(0);
  });

  it("summarizes target drift counts and distinguishes clean sync from drift, offline, disabled, or unbound targets", () => {
    const clean = makeDriftReport();
    expect(isTargetPresetDriftClean(clean)).toBe(true);
    expect(summarizeTargetPresetDrift(clean)).toEqual({
      boundPresetCount: 1,
      desiredCount: 4,
      inSyncCount: 4,
      missingCount: 0,
      excludedPresentCount: 0,
      blockedCount: 0,
      actionableDriftCount: 0,
      totalDriftCount: 0,
      adHocExtraCount: 1,
      isDrifted: false,
      isCleanlyInSync: true,
    });

    const drifted = makeDriftReport({
      in_sync_count: 2,
      missing_count: 2,
      excluded_present_count: 1,
      blocked_disabled_count: 1,
      blocked_foreign_count: 2,
      ad_hoc_extra_count: 3,
      is_drifted: true,
    });
    expect(isTargetPresetDriftClean(drifted)).toBe(false);
    expect(summarizeTargetPresetDrift(drifted)).toEqual({
      boundPresetCount: 1,
      desiredCount: 4,
      inSyncCount: 2,
      missingCount: 2,
      excludedPresentCount: 1,
      blockedCount: 3,
      actionableDriftCount: 3,
      totalDriftCount: 6,
      adHocExtraCount: 3,
      isDrifted: true,
      isCleanlyInSync: false,
    });

    expect(isTargetPresetDriftClean(makeDriftReport({ bound_presets: [] }))).toBe(false);
    expect(isTargetPresetDriftClean(makeDriftReport({ reachability: "offline" }))).toBe(false);
    expect(isTargetPresetDriftClean(makeDriftReport({ target_enabled: false }))).toBe(false);
  });
});
