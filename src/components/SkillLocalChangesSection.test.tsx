// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SkillLocalChangesSection } from "./SkillLocalChangesSection";
import { LocalChangeMarker } from "./LocalChangeMarker";
import type { ManagedSkill } from "../lib/tauri";
import type { LocalDiff } from "../lib/localChangesApi";
import type { ChangesReport } from "../lib/changeNotesApi";

const api = vi.hoisted(() => ({
  getSkillChangeNotes: vi.fn(),
  setSkillChangeNote: vi.fn(),
  exportSkillLocalPatch: vi.fn(),
  getSkillLocalDiff: vi.fn(),
  acceptSkillCheckpoint: vi.fn(),
  revertSkillToBaseline: vi.fn(),
  refreshManagedSkills: vi.fn(async () => {}),
  save: vi.fn(),
}));
const messages = vi.hoisted(() => ({ success: vi.fn(), error: vi.fn(), warning: vi.fn() }));
vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock("sonner", () => ({ toast: messages }));
vi.mock("../context/AppContext", () => ({
  useOptionalApp: () => ({ refreshManagedSkills: api.refreshManagedSkills }),
}));
vi.mock("../lib/localChangesApi", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/localChangesApi")>()),
  getSkillLocalDiff: api.getSkillLocalDiff,
  acceptSkillCheckpoint: api.acceptSkillCheckpoint,
  revertSkillToBaseline: api.revertSkillToBaseline,
}));
vi.mock("../lib/changeNotesApi", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/changeNotesApi")>()),
  getSkillChangeNotes: api.getSkillChangeNotes,
  setSkillChangeNote: api.setSkillChangeNote,
  exportSkillLocalPatch: api.exportSkillLocalPatch,
}));
vi.mock("@tauri-apps/plugin-dialog", () => ({ save: api.save }));

const skill: ManagedSkill = {
  id: "demo", name: "demo", description: null, source_type: "git",
  source_ref: "https://github.com/owner/repo.git", source_ref_resolved: null,
  source_subpath: "skills/demo", source_branch: null, source_revision: "1".repeat(40),
  remote_revision: null, update_status: "up_to_date", last_checked_at: null,
  last_check_error: null, central_path: "/fixture/demo", enabled: true, created_at: 0,
  updated_at: 0, status: "ok", targets: [], preset_ids: [], tags: [],
  pack_key: "repo:github.com/owner/repo", pack_label: "owner/repo", pack_kind: "repo",
  curation_note: null, in_any_preset: false,
};

const noted = (path: string, state: "modified" | "added" | "deleted", note: string | null = null) => ({
  path,
  state,
  note,
  note_updated_at: note ? 1 : null,
});

const changes = (overrides: Partial<ChangesReport> = {}): ChangesReport => ({
  skill_id: "demo",
  name: "demo",
  state: "changed",
  baseline_revision: "1".repeat(40),
  files: [
    noted("SKILL.md", "modified"),
    noted("refs/gone.md", "deleted"),
    noted("refs/new.md", "added"),
  ],
  held_notes: [],
  ...overrides,
});

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.resetAllMocks();
  api.refreshManagedSkills.mockResolvedValue(undefined);
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

const render = async (targetSkill: ManagedSkill = skill) => {
  await act(async () => root.render(<SkillLocalChangesSection skill={targetSkill} />));
};
const button = (label: string, scope: ParentNode = container) =>
  [...scope.querySelectorAll("button")].find((b) => b.textContent?.includes(label));
const dialogConfirmButton = (label: string) =>
  [...document.body.querySelectorAll("button")].filter((b) => b.textContent?.includes(label)).at(-1);

describe("SkillLocalChangesSection", () => {
  it("lists each changed file with its state", async () => {
    api.getSkillChangeNotes.mockResolvedValue(changes());
    await render();
    expect(api.getSkillChangeNotes).toHaveBeenCalledWith("demo");
    expect(container.textContent).toContain("localChanges.title");
    const rows = [...container.querySelectorAll("li")].map((li) => li.textContent);
    expect(rows).toEqual([
      "localChanges.state.modifiedSKILL.md",
      "localChanges.state.deletedrefs/gone.md",
      "localChanges.state.addedrefs/new.md",
    ]);
  });

  it("renders nothing for a clean skill or a local skill", async () => {
    api.getSkillChangeNotes.mockResolvedValue(changes({ state: "clean", files: [] }));
    await render();
    expect(container.innerHTML).toBe("");

    api.getSkillChangeNotes.mockResolvedValue(changes({ state: "untracked", files: [] }));
    await act(async () => root.render(<SkillLocalChangesSection skill={{ ...skill, id: "x" }} />));
    expect(container.innerHTML).toBe("");
  });

  it("says when the baseline is unknown or suspect", async () => {
    api.getSkillChangeNotes.mockResolvedValue(
      changes({ state: "baseline_unknown", files: [], baseline_revision: null }),
    );
    await render();
    expect(container.textContent).toContain("localChanges.unknownHint");

    api.getSkillChangeNotes.mockResolvedValue(changes({ state: "baseline_suspect", files: [] }));
    await act(async () => root.render(<SkillLocalChangesSection skill={{ ...skill, id: "y" }} />));
    expect(container.textContent).toContain("localChanges.suspectHint");
  });

  it("loads the diff on demand and toggles it", async () => {
    api.getSkillChangeNotes.mockResolvedValue(changes());
    const diff: LocalDiff = {
      skill_id: "demo",
      state: "changed",
      baseline_revision: "1".repeat(40),
      files: [{ path: "SKILL.md", state: "modified" }],
      base_source: "base_store",
      entries: [
        {
          relative_path: "SKILL.md",
          status: "modified",
          content_kind: "text",
          original_text: "v1\n",
          updated_text: "mine\n",
          executable_before: false,
          executable_after: false,
        },
      ],
      message: null,
    };
    api.getSkillLocalDiff.mockResolvedValue(diff);
    await render();
    await act(async () => button("localChanges.showDiff")!.click());
    expect(api.getSkillLocalDiff).toHaveBeenCalledWith("demo");
    expect(container.textContent).toContain("mine");
    expect(button("localChanges.hideDiff")).toBeTruthy();

    await act(async () => button("localChanges.hideDiff")!.click());
    expect(container.textContent).not.toContain("mine");
    // Opening again reuses the loaded diff.
    await act(async () => button("localChanges.showDiff")!.click());
    expect(api.getSkillLocalDiff).toHaveBeenCalledTimes(1);
  });

  it("lists paths only when the baseline content is unavailable", async () => {
    api.getSkillChangeNotes.mockResolvedValue(changes());
    api.getSkillLocalDiff.mockResolvedValue({
      skill_id: "demo",
      state: "changed",
      baseline_revision: "1".repeat(40),
      files: [],
      base_source: null,
      entries: null,
      message: "baseline content unavailable",
    } satisfies LocalDiff);
    await render();
    await act(async () => button("localChanges.showDiff")!.click());
    expect(container.textContent).toContain("localChanges.diffUnavailable");
    expect(container.querySelectorAll("li")).toHaveLength(3);
  });

  it("shows each file's note", async () => {
    api.getSkillChangeNotes.mockResolvedValue(
      changes({ files: [noted("SKILL.md", "modified", "removed the usage ping"), noted("b.md", "added")] }),
    );
    await render();
    const notes = [...container.querySelectorAll('[data-testid="change-note"]')];
    expect(notes.map((n) => n.textContent)).toEqual(["removed the usage ping"]);
    const edits = [...container.querySelectorAll('[data-testid="change-note-edit"]')];
    expect(edits.map((b) => b.getAttribute("aria-label"))).toEqual([
      "localChanges.editNote",
      "localChanges.addNote",
    ]);
  });

  const typeInto = async (input: HTMLInputElement, value: string) => {
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      setter.call(input, value);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
  };
  const press = async (input: HTMLInputElement, key: string) => {
    await act(async () => {
      input.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true }));
    });
  };
  const editButton = () =>
    container.querySelector<HTMLButtonElement>('[data-testid="change-note-edit"]')!;
  const noteInput = () =>
    container.querySelector<HTMLInputElement>('[data-testid="change-note-input"]');

  it("edits a note and saves it on Enter", async () => {
    api.getSkillChangeNotes.mockResolvedValue(changes());
    api.setSkillChangeNote.mockResolvedValue(
      changes({ files: [noted("SKILL.md", "modified", "Windows paths")] }),
    );
    await render();
    await act(async () => editButton().click());
    expect(noteInput()!.value).toBe("");
    await typeInto(noteInput()!, "  Windows paths ");
    await press(noteInput()!, "Enter");
    expect(api.setSkillChangeNote).toHaveBeenCalledWith("demo", "SKILL.md", "Windows paths");
    expect(noteInput()).toBeNull();
    expect(container.querySelector('[data-testid="change-note"]')?.textContent).toBe("Windows paths");
  });

  it("clears a note saved empty, and Escape cancels an edit", async () => {
    api.getSkillChangeNotes.mockResolvedValue(
      changes({ files: [noted("SKILL.md", "modified", "old reason")] }),
    );
    api.setSkillChangeNote.mockResolvedValue(changes({ files: [noted("SKILL.md", "modified")] }));
    await render();

    await act(async () => editButton().click());
    expect(noteInput()!.value).toBe("old reason");
    await typeInto(noteInput()!, "something else");
    await press(noteInput()!, "Escape");
    expect(api.setSkillChangeNote).not.toHaveBeenCalled();
    expect(container.querySelector('[data-testid="change-note"]')?.textContent).toBe("old reason");

    await act(async () => editButton().click());
    await typeInto(noteInput()!, "   ");
    await act(async () => button("common.save")!.click());
    expect(api.setSkillChangeNote).toHaveBeenCalledWith("demo", "SKILL.md", null);
    expect(container.querySelector('[data-testid="change-note"]')).toBeNull();
  });

  it("keeps the edit open and reports a refused note", async () => {
    api.getSkillChangeNotes.mockResolvedValue(changes());
    api.setSkillChangeNote.mockRejectedValue(new Error("SKILL.md does not differ"));
    await render();
    await act(async () => editButton().click());
    await typeInto(noteInput()!, "why");
    await press(noteInput()!, "Enter");
    expect(messages.error).toHaveBeenCalled();
    expect(noteInput()).toBeTruthy();
  });

  it("exports the patch to the chosen file", async () => {
    api.getSkillChangeNotes.mockResolvedValue(changes());
    api.save.mockResolvedValue("/tmp/demo.patch");
    api.exportSkillLocalPatch.mockResolvedValue({
      skill_id: "demo",
      name: "demo",
      baseline_revision: "1".repeat(40),
      base_source: "base_store",
      path_prefix: "skills/demo",
      file_count: 3,
      noted_file_count: 0,
    });
    await render();
    await act(async () => button("localChanges.exportPatch")!.click());
    expect(api.save).toHaveBeenCalledWith(
      expect.objectContaining({ defaultPath: "demo-local-changes.patch" }),
    );
    expect(api.exportSkillLocalPatch).toHaveBeenCalledWith("demo", "/tmp/demo.patch");
    expect(messages.success).toHaveBeenCalledWith("localChanges.exported");
  });

  it("does nothing when the save dialog is cancelled, and reports a failed export", async () => {
    api.getSkillChangeNotes.mockResolvedValue(changes());
    api.save.mockResolvedValue(null);
    await render();
    await act(async () => button("localChanges.exportPatch")!.click());
    expect(api.exportSkillLocalPatch).not.toHaveBeenCalled();

    api.save.mockResolvedValue("/tmp/demo.patch");
    api.exportSkillLocalPatch.mockRejectedValue(new Error("baseline content could not be obtained"));
    await act(async () => button("localChanges.exportPatch")!.click());
    expect(messages.error).toHaveBeenCalled();
  });

  it("shows Create Checkpoint for an untracked local skill and seeds its checkpoint", async () => {
    const localSkill: ManagedSkill = { ...skill, id: "local-1", name: "local-1", source_type: "local" };
    api.getSkillChangeNotes
      .mockResolvedValueOnce(changes({ skill_id: "local-1", name: "local-1", state: "untracked", baseline_revision: null, files: [] }))
      .mockResolvedValueOnce(changes({ skill_id: "local-1", name: "local-1", state: "clean", baseline_revision: "checkpoint:abcdef123456", files: [] }));
    api.acceptSkillCheckpoint.mockResolvedValue({
      ok: true,
      dry_run: false,
      skill_id: "local-1",
      name: "local-1",
      previous_state: "untracked",
      previous_revision: null,
      revision: "checkpoint:abcdef123456",
      file_count: 2,
      accepted_files: [],
      checkpoint_note: null,
      content_hash_updated: false,
    });

    await render(localSkill);
    expect(container.querySelector('[data-testid="local-changes-checkpoint-untracked"]')).toBeTruthy();

    const createBtn = container.querySelector<HTMLButtonElement>('[data-testid="create-checkpoint-btn"]')!;
    await act(async () => createBtn.click());

    expect(api.acceptSkillCheckpoint).toHaveBeenCalledWith("local-1", null);
    expect(api.refreshManagedSkills).toHaveBeenCalled();
    expect(container.querySelector('[data-testid="local-changes-checkpoint-clean"]')).toBeTruthy();
    expect(container.querySelector('[data-testid="checkpoint-revision"]')?.textContent).toBe("abcdef12");
    expect(messages.success).toHaveBeenCalledWith("localChanges.checkpoint.createdToast");
  });

  it("lets a changed local/import skill accept a checkpoint with an inline note", async () => {
    const importSkill: ManagedSkill = { ...skill, id: "imp-1", name: "imp-1", source_type: "import" };
    api.getSkillChangeNotes
      .mockResolvedValueOnce(
        changes({
          skill_id: "imp-1",
          name: "imp-1",
          state: "changed",
          baseline_revision: "checkpoint:111122223333",
          files: [noted("SKILL.md", "modified")],
        }),
      )
      .mockResolvedValueOnce(
        changes({
          skill_id: "imp-1",
          name: "imp-1",
          state: "clean",
          baseline_revision: "checkpoint:999988887777",
          files: [],
        }),
      );
    api.acceptSkillCheckpoint.mockResolvedValue({
      ok: true,
      dry_run: false,
      skill_id: "imp-1",
      name: "imp-1",
      previous_state: "changed",
      previous_revision: "checkpoint:111122223333",
      revision: "checkpoint:999988887777",
      file_count: 1,
      accepted_files: [{ path: "SKILL.md", state: "modified" }],
      checkpoint_note: "Hermes prompt tuning",
      content_hash_updated: true,
    });

    await render(importSkill);
    expect(container.querySelector('[data-testid="accept-checkpoint-toggle"]')).toBeTruthy();

    await act(async () =>
      container.querySelector<HTMLButtonElement>('[data-testid="accept-checkpoint-toggle"]')!.click(),
    );
    const input = container.querySelector<HTMLInputElement>('[data-testid="checkpoint-note-input"]')!;
    expect(input).toBeTruthy();
    await typeInto(input, "  Hermes prompt tuning  ");
    await act(async () =>
      container.querySelector<HTMLButtonElement>('[data-testid="accept-checkpoint-confirm"]')!.click(),
    );

    expect(api.acceptSkillCheckpoint).toHaveBeenCalledWith("imp-1", "Hermes prompt tuning");
    expect(api.refreshManagedSkills).toHaveBeenCalled();
    expect(container.querySelector('[data-testid="local-changes-checkpoint-clean"]')).toBeTruthy();
    expect(container.querySelector('[data-testid="checkpoint-note"]')?.textContent).toBe("Hermes prompt tuning");
    expect(messages.success).toHaveBeenCalledWith("localChanges.checkpoint.acceptedToast");
  });

  it("reverts a changed local skill after explicit confirmation and surfaces refusal errors cleanly", async () => {
    const localSkill: ManagedSkill = { ...skill, id: "local-2", name: "local-2", source_type: "local" };
    api.getSkillChangeNotes
      .mockResolvedValueOnce(
        changes({
          skill_id: "local-2",
          name: "local-2",
          state: "changed",
          baseline_revision: "checkpoint:aaaa1111bbbb",
          files: [noted("SKILL.md", "modified"), noted("extra.md", "added")],
        }),
      )
      .mockResolvedValueOnce(
        changes({
          skill_id: "local-2",
          name: "local-2",
          state: "clean",
          baseline_revision: "checkpoint:aaaa1111bbbb",
          files: [],
        }),
      );
    api.revertSkillToBaseline
      .mockRejectedValueOnce(new Error("local-only file .env would be exposed"))
      .mockResolvedValueOnce({
        ok: true,
        dry_run: false,
        skill_id: "local-2",
        name: "local-2",
        baseline_revision: "checkpoint:aaaa1111bbbb",
        baseline_origin: "checkpoint",
        restored_files: ["SKILL.md"],
        added_files: [],
        deleted_files: ["extra.md"],
        skipped_diverged_targets: ["freehand"],
        local_changes: {
          skill_id: "local-2",
          state: "clean",
          baseline_revision: "checkpoint:aaaa1111bbbb",
          files: [],
        },
        content_hash_updated: true,
      });

    await render(localSkill);

    // First attempt: error from backend (e.g. local-only exposure refusal).
    await act(async () =>
      container.querySelector<HTMLButtonElement>('[data-testid="revert-baseline-btn"]')!.click(),
    );
    expect(document.body.textContent).toContain("localChanges.checkpoint.revertConfirmTitle");
    await act(async () => dialogConfirmButton("localChanges.checkpoint.revertAction")!.click());
    expect(api.revertSkillToBaseline).toHaveBeenCalledWith("local-2", null);
    expect(messages.error).toHaveBeenCalledWith("local-only file .env would be exposed");

    // Second attempt: succeeds and warns about skipped diverged copy target.
    await act(async () =>
      container.querySelector<HTMLButtonElement>('[data-testid="revert-baseline-btn"]')!.click(),
    );
    await act(async () => dialogConfirmButton("localChanges.checkpoint.revertAction")!.click());
    expect(api.revertSkillToBaseline).toHaveBeenCalledTimes(2);
    expect(messages.success).toHaveBeenCalledWith("localChanges.checkpoint.revertedToast");
    expect(messages.warning).toHaveBeenCalledWith("localChanges.revert.skippedTargetsToast");
    expect(container.querySelector('[data-testid="local-changes-checkpoint-clean"]')).toBeTruthy();
  });

  it("supports per-file revert and never shows Accept Checkpoint for git/skillssh skills", async () => {
    const gitSkill: ManagedSkill = { ...skill, id: "git-1", name: "git-1", source_type: "git" };
    api.getSkillChangeNotes
      .mockResolvedValueOnce(
        changes({
          skill_id: "git-1",
          name: "git-1",
          state: "changed",
          files: [noted("SKILL.md", "modified"), noted("refs/new.md", "added")],
        }),
      )
      .mockResolvedValueOnce(
        changes({
          skill_id: "git-1",
          name: "git-1",
          state: "changed",
          files: [noted("refs/new.md", "added")],
        }),
      );
    api.revertSkillToBaseline.mockResolvedValue({
      ok: true,
      dry_run: false,
      skill_id: "git-1",
      name: "git-1",
      baseline_revision: "1".repeat(40),
      baseline_origin: "install",
      restored_files: ["SKILL.md"],
      added_files: [],
      deleted_files: [],
      content_hash_updated: true,
    });

    await render(gitSkill);
    expect(container.querySelector('[data-testid="accept-checkpoint-toggle"]')).toBeNull();
    expect(container.querySelector('[data-testid="create-checkpoint-btn"]')).toBeNull();
    expect(container.querySelector('[data-testid="revert-baseline-btn"]')).toBeTruthy();

    // Per-file revert on SKILL.md.
    const perFileButtons = container.querySelectorAll<HTMLButtonElement>('[data-testid="revert-file-btn"]');
    expect(perFileButtons).toHaveLength(2);
    await act(async () => perFileButtons[0].click());
    expect(document.body.textContent).toContain("localChanges.revert.confirmTitle");
    await act(async () => dialogConfirmButton("localChanges.revert.action")!.click());

    expect(api.acceptSkillCheckpoint).not.toHaveBeenCalled();
    expect(api.revertSkillToBaseline).toHaveBeenCalledWith("git-1", ["SKILL.md"]);
    expect(messages.success).toHaveBeenCalledWith("localChanges.revert.revertedToast");
  });

  it("renders persisted baseline_recorded_at and checkpoint_note after remount and unrelated skill.updated_at bump", async () => {
    const persistedEpochSec = 1_700_000_000;
    const unrelatedUpdatedAtMs = 1_799_999_999_000;
    const localSkill: ManagedSkill = {
      ...skill,
      id: "local-persisted",
      name: "local-persisted",
      source_type: "local",
      updated_at: unrelatedUpdatedAtMs,
    };

    api.getSkillChangeNotes.mockResolvedValue(
      changes({
        skill_id: "local-persisted",
        name: "local-persisted",
        state: "clean",
        baseline_revision: "checkpoint:deadbeef1234",
        baseline_recorded_at: persistedEpochSec,
        checkpoint_note: "Persisted checkpoint rationale",
        files: [],
      }),
    );

    await render(localSkill);
    expect(container.querySelector('[data-testid="local-changes-checkpoint-clean"]')).toBeTruthy();
    expect(container.querySelector('[data-testid="checkpoint-note"]')?.textContent).toBe(
      "Persisted checkpoint rationale",
    );
    const expectedTimestamp = new Date(persistedEpochSec * 1000).toLocaleString();
    const wrongTimestamp = new Date(unrelatedUpdatedAtMs).toLocaleString();
    const renderedTimestamp = container.querySelector('[data-testid="checkpoint-timestamp"]')?.textContent;
    expect(renderedTimestamp).toBe(expectedTimestamp);
    expect(renderedTimestamp).not.toBe(wrongTimestamp);
  });

  it("discards a stale in-flight local diff response arriving after Accept Checkpoint", async () => {
    const localSkill: ManagedSkill = {
      ...skill,
      id: "local-race",
      name: "local-race",
      source_type: "local",
    };

    let resolveDiff!: (value: LocalDiff) => void;
    api.getSkillLocalDiff.mockImplementation(
      () =>
        new Promise<LocalDiff>((resolve) => {
          resolveDiff = resolve;
        }),
    );
    api.getSkillChangeNotes
      .mockResolvedValueOnce(
        changes({
          skill_id: "local-race",
          name: "local-race",
          state: "changed",
          baseline_revision: "checkpoint:111122223333",
          files: [noted("SKILL.md", "modified")],
        }),
      )
      .mockResolvedValueOnce(
        changes({
          skill_id: "local-race",
          name: "local-race",
          state: "clean",
          baseline_revision: "checkpoint:444455556666",
          baseline_recorded_at: 1_700_000_100,
          checkpoint_note: "Saved clean",
          files: [],
        }),
      );
    api.acceptSkillCheckpoint.mockResolvedValue({
      ok: true,
      dry_run: false,
      skill_id: "local-race",
      name: "local-race",
      previous_state: "changed",
      previous_revision: "checkpoint:111122223333",
      revision: "checkpoint:444455556666",
      file_count: 1,
      accepted_files: [{ path: "SKILL.md", state: "modified" }],
      checkpoint_note: "Saved clean",
      content_hash_updated: true,
    });

    await render(localSkill);

    // Start loading diff (kept pending).
    await act(async () => button("localChanges.showDiff")!.click());
    expect(api.getSkillLocalDiff).toHaveBeenCalledTimes(1);

    // Accept checkpoint while diff is still in flight.
    await act(async () =>
      container.querySelector<HTMLButtonElement>('[data-testid="accept-checkpoint-toggle"]')!.click(),
    );
    await act(async () =>
      container.querySelector<HTMLButtonElement>('[data-testid="accept-checkpoint-confirm"]')!.click(),
    );
    expect(container.querySelector('[data-testid="local-changes-checkpoint-clean"]')).toBeTruthy();

    // Late diff resolves after checkpoint — must be silently discarded!
    await act(async () => {
      resolveDiff({
        skill_id: "local-race",
        state: "changed",
        baseline_revision: "checkpoint:111122223333",
        files: [{ path: "SKILL.md", state: "modified" }],
        base_source: "base_store",
        entries: [
          {
            relative_path: "SKILL.md",
            status: "modified",
            content_kind: "text",
            original_text: "old\n",
            updated_text: "stale-diff-content\n",
            executable_before: false,
            executable_after: false,
          },
        ],
        message: null,
      });
    });

    expect(container.textContent).not.toContain("stale-diff-content");
  });
});

describe("LocalChangeMarker", () => {
  const renderMarker = async (marker: Parameters<typeof LocalChangeMarker>[0]["marker"]) => {
    await act(async () => root.render(<LocalChangeMarker marker={marker} />));
  };

  it("marks edited skills and, distinctly, unknown baselines", async () => {
    await renderMarker({ skill_id: "demo", state: "changed", change_count: 2 });
    expect(container.querySelector('[data-testid="local-change-marker"]')).toBeTruthy();
    expect(container.textContent).toBe("localChanges.markerChanged");

    await renderMarker({ skill_id: "demo", state: "baseline_unknown", change_count: null });
    expect(container.querySelector('[data-testid="local-change-marker"]')).toBeNull();
    expect(container.querySelector('[data-testid="baseline-unknown-marker"]')?.getAttribute("title"))
      .toBe("localChanges.unknownHint");

    await renderMarker({ skill_id: "demo", state: "baseline_suspect", change_count: null });
    expect(container.querySelector('[data-testid="baseline-unknown-marker"]')?.getAttribute("title"))
      .toBe("localChanges.suspectHint");
  });

  it("renders nothing without a marker", async () => {
    await renderMarker(undefined);
    expect(container.innerHTML).toBe("");
  });
});
