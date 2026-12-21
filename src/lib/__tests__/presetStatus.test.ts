// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";
import {
  collectEffectivePresetIds,
  computePresetStatus,
  getEffectiveSkillsForPreset,
  notifyPresetBindingsChanged,
  onPresetBindingsChanged,
  resolveBoundTargetRoute,
} from "../presetStatus";
import type { ManagedSkill, Preset } from "../tauri";

function makePreset(id: string, included?: string[]): Preset {
  return {
    id,
    name: id,
    description: null,
    icon: null,
    sort_order: 0,
    skill_count: 0,
    created_at: 0,
    updated_at: 0,
    included_preset_ids: included,
  };
}

function makeSkill(id: string, presetIds: string[]): ManagedSkill {
  return {
    id,
    name: id,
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
    central_path: `/fixture/${id}`,
    enabled: true,
    created_at: 0,
    updated_at: 0,
    status: "ok",
    targets: [],
    preset_ids: presetIds,
    tags: [],
    pack_key: "local:fixture",
    pack_label: "fixture",
    pack_kind: "local_folder",
    curation_note: null,
    in_any_preset: presetIds.length > 0,
  };
}

describe("presetStatus composition expansion", () => {
  it("expands transitive multi-hop and diamond includes without duplicates", () => {
    const base = makePreset("base");
    const left = makePreset("left", ["base"]);
    const right = makePreset("right", ["base"]);
    const top = makePreset("top", ["left", "right"]);
    const presets = [base, left, right, top];

    const ids = collectEffectivePresetIds("top", presets);
    expect([...ids].sort()).toEqual(["base", "left", "right", "top"]);

    const skills = [
      makeSkill("s-base", ["base"]),
      makeSkill("s-left", ["left"]),
      makeSkill("s-right", ["right"]),
      makeSkill("s-top", ["top"]),
      makeSkill("s-other", ["unrelated"]),
    ];

    const effective = getEffectiveSkillsForPreset(top, skills, presets);
    expect(effective.map((s) => s.id)).toEqual(["s-base", "s-left", "s-right", "s-top"]);
  });

  it("terminates safely on direct and indirect cycles", () => {
    const a = makePreset("a", ["b"]);
    const b = makePreset("b", ["c"]);
    const c = makePreset("c", ["a"]);
    const presets = [a, b, c];

    const ids = collectEffectivePresetIds("a", presets);
    expect([...ids].sort()).toEqual(["a", "b", "c"]);
  });

  it("computes status across effective composed skills in both agent-pair and logical-skill modes", () => {
    const core = makePreset("core");
    const full = makePreset("full", ["core"]);
    const presets = [core, full];
    const skills = [
      makeSkill("core-skill", ["core"]),
      makeSkill("extra-skill", ["full"]),
    ];

    const pairRes = computePresetStatus(
      full,
      skills,
      ["codex", "claude_code"],
      (s, a) => s.id === "core-skill" && a === "codex",
      "agent-pair",
      presets
    );
    expect(pairRes).toEqual({ status: "partial", installed: 1, total: 4 });

    const logicalRes = computePresetStatus(
      full,
      skills,
      ["codex", "claude_code"],
      (s) => s.id === "core-skill",
      "logical-skill",
      presets
    );
    expect(logicalRes).toEqual({ status: "partial", installed: 1, total: 2 });

    const activeRes = computePresetStatus(
      full,
      skills,
      ["codex"],
      () => true,
      "agent-pair",
      presets
    );
    expect(activeRes).toEqual({ status: "active", installed: 2, total: 2 });
  });

  it("dispatches and unsubscribes preset-bindings-changed events", () => {
    const listener = vi.fn();
    const unsub = onPresetBindingsChanged(listener);
    notifyPresetBindingsChanged();
    expect(listener).toHaveBeenCalledTimes(1);
    unsub();
    notifyPresetBindingsChanged();
    expect(listener).toHaveBeenCalledTimes(1);
  });

  it("routes project/linked targets to /project/<id>?target=<targetId> and others to /effective-load?target=<targetId>", () => {
    expect(
      resolveBoundTargetRoute("project:proj-1:.freehand/skills", "project_dir"),
    ).toBe("/project/proj-1?target=project%3Aproj-1%3A.freehand%2Fskills");
    expect(
      resolveBoundTargetRoute("linked:proj-2", "linked_workspace", "proj-2"),
    ).toBe("/project/proj-2?target=linked%3Aproj-2");
    expect(resolveBoundTargetRoute("global:codex", "global_agent")).toBe(
      "/effective-load?target=global%3Acodex",
    );
  });
});
