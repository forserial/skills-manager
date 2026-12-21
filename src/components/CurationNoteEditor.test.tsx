// @vitest-environment jsdom
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CurationNoteEditor } from "./CurationNoteEditor";
import {
  MAX_CURATION_NOTE_CHARS,
  onCurationNotesChanged,
  type CurationNoteRecord,
  type CurationNotesChangedDetail,
} from "../lib/curationApi";

const { invokeMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, options?: Record<string, string | number>) =>
      options ? `${key} ${Object.values(options).join(" ")}` : key,
  }),
}));

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  invokeMock.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

async function render(node: ReactNode) {
  await act(async () => root.render(node));
}

function setTextareaValue(textarea: HTMLTextAreaElement, value: string) {
  const descriptor = Object.getOwnPropertyDescriptor(
    window.HTMLTextAreaElement.prototype,
    "value",
  );
  descriptor?.set?.call(textarea, value);
  textarea.dispatchEvent(new Event("input", { bubbles: true }));
}

function findButton(labelSubstring: string): HTMLButtonElement {
  const buttons = Array.from(container.querySelectorAll("button"));
  const found = buttons.find((btn) =>
    (btn.textContent ?? "").includes(labelSubstring),
  );
  if (!found) {
    throw new Error(
      `Button containing "${labelSubstring}" not found. Available: ${buttons
        .map((b) => b.textContent)
        .join(", ")}`,
    );
  }
  return found;
}

describe("CurationNoteEditor", () => {
  it("adds, saves, broadcasts event, and calls onSaved for an empty note", async () => {
    const savedRecord: CurationNoteRecord = {
      schema_version: 1,
      scope: "skill",
      target_key: "skill-a",
      note: "Keep for Acumatica reviews",
      updated_at: 100,
    };
    invokeMock.mockResolvedValueOnce(savedRecord);

    const events: CurationNotesChangedDetail[] = [];
    const unsubscribe = onCurationNotesChanged((detail) => events.push(detail));
    const onSaved = vi.fn();

    await render(
      <CurationNoteEditor
        scope="skill"
        targetKey="skill-a"
        note={null}
        onSaved={onSaved}
      />,
    );

    const addBtn = findButton("curationNote.addButton");
    await act(async () => addBtn.click());

    const textarea = container.querySelector("textarea")!;
    await act(async () => {
      setTextareaValue(textarea, "  Keep for Acumatica reviews  ");
    });

    const saveBtn = findButton("curationNote.saveButton");
    await act(async () => saveBtn.click());

    expect(invokeMock).toHaveBeenCalledWith("set_curation_note", {
      scope: "skill",
      targetKey: "skill-a",
      note: "Keep for Acumatica reviews",
    });
    expect(onSaved).toHaveBeenCalledWith("Keep for Acumatica reviews");
    expect(events).toEqual([
      {
        scope: "skill",
        targetKey: "skill-a",
        note: "Keep for Acumatica reviews",
      },
    ]);
    unsubscribe();
  });

  it("clears an existing pack note and emits null update", async () => {
    invokeMock.mockResolvedValueOnce(true);

    const events: CurationNotesChangedDetail[] = [];
    const unsubscribe = onCurationNotesChanged((detail) => events.push(detail));
    const onSaved = vi.fn();

    await render(
      <CurationNoteEditor
        scope="pack"
        targetKey="repo:github.com/acme/tools"
        note="Pinned for Q4"
        variant="inline"
        onSaved={onSaved}
      />,
    );

    expect(container.textContent).toContain("Pinned for Q4");
    const clearBtn = findButton("curationNote.clearButton");
    await act(async () => clearBtn.click());

    expect(invokeMock).toHaveBeenCalledWith("clear_curation_note", {
      scope: "pack",
      targetKey: "repo:github.com/acme/tools",
    });
    expect(onSaved).toHaveBeenCalledWith(null);
    expect(events).toEqual([
      {
        scope: "pack",
        targetKey: "repo:github.com/acme/tools",
        note: null,
      },
    ]);
    unsubscribe();
  });

  it("blocks saving when note exceeds MAX_CURATION_NOTE_CHARS", async () => {
    await render(
      <CurationNoteEditor scope="preset" targetKey="preset-1" note={null} />,
    );

    await act(async () => findButton("curationNote.addButton").click());
    const textarea = container.querySelector("textarea")!;
    await act(async () => {
      setTextareaValue(textarea, "a".repeat(MAX_CURATION_NOTE_CHARS + 1));
    });

    const saveBtn = findButton("curationNote.saveButton");
    expect(saveBtn.disabled).toBe(true);
    expect(textarea.getAttribute("aria-invalid")).toBe("true");
    expect(container.querySelector('[role="alert"]')?.textContent).toContain(
      "curationNote.tooLong",
    );
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("guards in-flight saves when targetKey changes before completion", async () => {
    let resolveSave!: (value: CurationNoteRecord) => void;
    invokeMock.mockImplementationOnce(
      () =>
        new Promise<CurationNoteRecord>((resolve) => {
          resolveSave = resolve;
        }),
    );

    const events: CurationNotesChangedDetail[] = [];
    const unsubscribe = onCurationNotesChanged((detail) => events.push(detail));
    const onSaved = vi.fn();

    await render(
      <CurationNoteEditor
        scope="skill"
        targetKey="skill-1"
        note="Old note 1"
        onSaved={onSaved}
      />,
    );

    await act(async () => findButton("curationNote.editButton").click());
    const textarea = container.querySelector("textarea")!;
    await act(async () => {
      setTextareaValue(textarea, "Updated note 1");
    });

    // Start saving skill-1 (stays pending).
    await act(async () => {
      findButton("curationNote.saveButton").click();
    });
    expect(invokeMock).toHaveBeenCalledWith("set_curation_note", {
      scope: "skill",
      targetKey: "skill-1",
      note: "Updated note 1",
    });

    // Switch target to skill-2 before skill-1's save resolves.
    await render(
      <CurationNoteEditor
        scope="skill"
        targetKey="skill-2"
        note="Note for skill 2"
        onSaved={onSaved}
      />,
    );
    expect(container.querySelector("textarea")).toBeNull();
    expect(container.textContent).toContain("Note for skill 2");

    // Now resolve the stale skill-1 save.
    await act(async () => {
      resolveSave({
        schema_version: 1,
        scope: "skill",
        target_key: "skill-1",
        note: "Updated note 1",
        updated_at: 200,
      });
    });

    // Stale save MUST NOT fire onSaved against skill-2 or overwrite skill-2's UI,
    // while still broadcasting the persisted event for skill-1.
    expect(onSaved).not.toHaveBeenCalled();
    expect(container.textContent).toContain("Note for skill 2");
    expect(events).toEqual([
      {
        scope: "skill",
        targetKey: "skill-1",
        note: "Updated note 1",
      },
    ]);
    unsubscribe();
  });

  it("shows an error alert and keeps draft editable when save fails", async () => {
    invokeMock.mockRejectedValueOnce({
      kind: "io",
      message: "Disk full",
    });

    await render(
      <CurationNoteEditor scope="skill" targetKey="skill-err" note={null} />,
    );

    await act(async () => findButton("curationNote.addButton").click());
    const textarea = container.querySelector("textarea")!;
    await act(async () => {
      setTextareaValue(textarea, "Draft that fails");
    });
    await act(async () => findButton("curationNote.saveButton").click());

    expect(container.querySelector('[role="alert"]')?.textContent).toBe(
      "Disk full",
    );
    expect(container.querySelector("textarea")?.value).toBe("Draft that fails");
  });
});
