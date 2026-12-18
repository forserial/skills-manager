import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  acceptSkillCheckpoint,
  isCheckpointSource,
  isGitSource,
  revertSkillToBaseline,
  seedLocalSkillCheckpoints,
} from "./localChangesApi";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));

describe("localChangesApi checkpoint & revert IPC wrappers", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  it("classifies checkpoint sources vs git sources", () => {
    expect(isCheckpointSource("local")).toBe(true);
    expect(isCheckpointSource("import")).toBe(true);
    expect(isCheckpointSource("git")).toBe(false);
    expect(isCheckpointSource("skillssh")).toBe(false);
    expect(isCheckpointSource("website")).toBe(false);

    expect(isGitSource("git")).toBe(true);
    expect(isGitSource("skillssh")).toBe(true);
    expect(isGitSource("local")).toBe(false);
    expect(isGitSource("import")).toBe(false);
  });

  it("invokes accept_skill_checkpoint with camelCase skillId and nullable note", async () => {
    invokeMock.mockResolvedValue({ ok: true });
    await acceptSkillCheckpoint("skill-1");
    expect(invokeMock).toHaveBeenCalledWith("accept_skill_checkpoint", {
      skillId: "skill-1",
      note: null,
    });

    await acceptSkillCheckpoint("skill-1", "reviewed Hermes edits");
    expect(invokeMock).toHaveBeenLastCalledWith("accept_skill_checkpoint", {
      skillId: "skill-1",
      note: "reviewed Hermes edits",
    });
  });

  it("invokes seed_local_skill_checkpoints with no arguments", async () => {
    invokeMock.mockResolvedValue({ ok: true, seeded: 3, skipped: 0, failed: 0, skills: [] });
    await seedLocalSkillCheckpoints();
    expect(invokeMock).toHaveBeenCalledWith("seed_local_skill_checkpoints");
  });

  it("invokes revert_skill_to_baseline with nullable paths", async () => {
    invokeMock.mockResolvedValue({ ok: true });
    await revertSkillToBaseline("skill-2");
    expect(invokeMock).toHaveBeenCalledWith("revert_skill_to_baseline", {
      skillId: "skill-2",
      paths: null,
    });

    await revertSkillToBaseline("skill-2", ["SKILL.md", "refs/a.md"]);
    expect(invokeMock).toHaveBeenLastCalledWith("revert_skill_to_baseline", {
      skillId: "skill-2",
      paths: ["SKILL.md", "refs/a.md"],
    });
  });
});
