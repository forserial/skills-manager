// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SkillTagEditor } from "./SkillTagEditor";

const { setSkillTagsMock } = vi.hoisted(() => ({
  setSkillTagsMock: vi.fn(),
}));

vi.mock("../lib/tauri", () => ({
  setSkillTags: setSkillTagsMock,
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (_key: string, opts?: Record<string, unknown>) =>
      typeof opts?.defaultValue === "string"
        ? opts.defaultValue.replace(/\{\{(\w+)\}\}/g, (_, k: string) => String(opts[k] ?? ""))
        : _key,
  }),
}));

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  setSkillTagsMock.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

function setInputValue(input: HTMLInputElement, value: string) {
  const descriptor = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    "value",
  );
  descriptor?.set?.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

describe("SkillTagEditor", () => {
  it("adds faceted tags via quick prefix chips, validates bad tags, and removes tags", async () => {
    setSkillTagsMock.mockResolvedValue(undefined);
    const onChanged = vi.fn();

    await act(async () =>
      root.render(
        <SkillTagEditor
          skillId="s1"
          tags={["domain:rust"]}
          allTags={["domain:rust", "workflow:needs-review", "origin:internal"]}
          onChanged={onChanged}
        />,
      ),
    );

    expect(
      container.querySelector('[data-testid="skill-tag-chip-domain:rust"]')?.textContent,
    ).toContain("domain:rust");

    // Open editor, try invalid tag, verify validation alert blocks IPC.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-tag-add-btn"]')!
        .click();
    });
    const input = container.querySelector("input")!;
    await act(async () => setInputValue(input, "domain:"));
    const addConfirm = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Add",
    )!;
    await act(async () => addConfirm.click());

    expect(container.querySelector('[data-testid="skill-tag-error"]')).not.toBeNull();
    expect(setSkillTagsMock).not.toHaveBeenCalled();

    // Use workflow: prefix chip and add a valid faceted tag.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-tag-prefix-workflow"]')!
        .click();
    });
    expect(input.value).toBe("workflow:");
    await act(async () => setInputValue(input, "workflow:needs-review"));
    await act(async () => addConfirm.click());

    expect(setSkillTagsMock).toHaveBeenCalledWith("s1", [
      "domain:rust",
      "workflow:needs-review",
    ]);
    expect(onChanged).toHaveBeenCalledWith(["domain:rust", "workflow:needs-review"]);

    // Remove existing tag while parent `tags` prop has not refreshed yet:
    // keeps the just-acknowledged `workflow:needs-review` tag instead of clobbering it.
    const removeBtn = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Remove tag domain:rust"]',
    )!;
    await act(async () => removeBtn.click());
    expect(setSkillTagsMock).toHaveBeenCalledWith("s1", ["workflow:needs-review"]);
  });

  it("accumulates sequential add mutations against acknowledged tags before parent refreshes (CODEX-W10-W3-1)", async () => {
    setSkillTagsMock.mockResolvedValue(undefined);
    const onChanged = vi.fn();

    await act(async () =>
      root.render(
        <SkillTagEditor
          skillId="s1"
          tags={["domain:a"]}
          allTags={["domain:a", "domain:b", "domain:c"]}
          onChanged={onChanged}
        />,
      ),
    );

    // First mutation: add domain:b while parent prop remains ["domain:a"].
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-tag-add-btn"]')!
        .click();
    });
    const input = container.querySelector("input")!;
    const addConfirm = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Add",
    )!;
    await act(async () => setInputValue(input, "domain:b"));
    await act(async () => addConfirm.click());
    expect(setSkillTagsMock).toHaveBeenNthCalledWith(1, "s1", ["domain:a", "domain:b"]);

    // Second mutation BEFORE parent rerenders with updated tags prop: add domain:c.
    const input2 = container.querySelector("input")!;
    const addConfirm2 = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Add",
    )!;
    await act(async () => setInputValue(input2, "domain:c"));
    await act(async () => addConfirm2.click());
    expect(setSkillTagsMock).toHaveBeenNthCalledWith(2, "s1", [
      "domain:a",
      "domain:b",
      "domain:c",
    ]);
    expect(
      container.querySelector('[data-testid="skill-tag-chip-domain:b"]'),
    ).not.toBeNull();
    expect(
      container.querySelector('[data-testid="skill-tag-chip-domain:c"]'),
    ).not.toBeNull();
  });

  it("guards in-flight tag saves when skillId switches before completion", async () => {
    let resolveSave!: () => void;
    setSkillTagsMock.mockImplementationOnce(
      () =>
        new Promise<void>((res) => {
          resolveSave = res;
        }),
    );
    const onChanged = vi.fn();

    await act(async () =>
      root.render(
        <SkillTagEditor skillId="s1" tags={[]} allTags={["domain:erp"]} onChanged={onChanged} />,
      ),
    );

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-tag-add-btn"]')!
        .click();
    });
    const suggestionBtn = container
      .querySelector('[data-testid="skill-tag-suggestions"]')!
      .querySelector("button")!;
    await act(async () => suggestionBtn.click());
    expect(setSkillTagsMock).toHaveBeenCalledWith("s1", ["domain:erp"]);

    // Switch to s2 before s1's save resolves.
    await act(async () =>
      root.render(
        <SkillTagEditor skillId="s2" tags={["origin:local"]} onChanged={onChanged} />,
      ),
    );
    expect(container.querySelector("input")).toBeNull();

    // Resolve stale s1 save: must NOT trigger onChanged against s2.
    await act(async () => resolveSave());
    expect(onChanged).not.toHaveBeenCalled();
  });

  it("reconciles sorted server readbacks and preserves concurrent external additions across local saves (CODEX-W10-W3-1)", async () => {
    setSkillTagsMock.mockResolvedValue(undefined);
    const onChanged = vi.fn();

    // Step 1: start with ["z"]
    await act(async () =>
      root.render(
        <SkillTagEditor skillId="s-order" tags={["z"]} allTags={[]} onChanged={onChanged} />,
      ),
    );

    // Step 2: locally add "a" (out-of-order relative to SQL sorted order)
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-tag-add-btn"]')!
        .click();
    });
    const input = container.querySelector("input")!;
    const addConfirm = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Add",
    )!;
    await act(async () => setInputValue(input, "a"));
    await act(async () => addConfirm.click());
    expect(setSkillTagsMock).toHaveBeenNthCalledWith(1, "s-order", ["z", "a"]);

    // Step 3: server readback returns sorted ["a", "z"] -> must clear pending delta
    await act(async () =>
      root.render(
        <SkillTagEditor skillId="s-order" tags={["a", "z"]} allTags={[]} onChanged={onChanged} />,
      ),
    );

    // Step 4: external tag "b" is added and parent refreshes with ["a", "b", "z"]
    await act(async () =>
      root.render(
        <SkillTagEditor
          skillId="s-order"
          tags={["a", "b", "z"]}
          allTags={[]}
          onChanged={onChanged}
        />,
      ),
    );
    expect(container.querySelector('[data-testid="skill-tag-chip-b"]')).not.toBeNull();

    // Step 5: locally add "c" -> must submit all four tags without dropping "b"
    const input2 = container.querySelector("input")!;
    const addConfirm2 = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Add",
    )!;
    await act(async () => setInputValue(input2, "c"));
    await act(async () => addConfirm2.click());
    const submitted = setSkillTagsMock.mock.calls[1][1] as string[];
    expect(setSkillTagsMock.mock.calls[1][0]).toBe("s-order");
    expect([...submitted].sort()).toEqual(["a", "b", "c", "z"]);
  });

  it("clears pending local deltas once an async onChanged refresh settles with true even if a tag was externally reverted (CODEX-W10-W3-1)", async () => {
    setSkillTagsMock.mockResolvedValue(undefined);
    let resolveRefresh!: (committed: boolean) => void;
    const onChanged = vi.fn(
      () =>
        new Promise<boolean>((res) => {
          resolveRefresh = res;
        }),
    );

    await act(async () =>
      root.render(
        <SkillTagEditor skillId="s-revert" tags={["z"]} allTags={[]} onChanged={onChanged} />,
      ),
    );

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-tag-add-btn"]')!
        .click();
    });
    const input = container.querySelector("input")!;
    const addConfirm = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Add",
    )!;
    await act(async () => setInputValue(input, "temp-tag"));
    await act(async () => addConfirm.click());

    // Optimistic chip visible while parent refresh is still pending.
    expect(container.querySelector('[data-testid="skill-tag-chip-temp-tag"]')).not.toBeNull();

    // Parent refresh commits authoritatively (`true`) with server state still ["z"] (external revert): pending delta clears.
    await act(async () => {
      resolveRefresh(true);
      await Promise.resolve();
    });
    expect(container.querySelector('[data-testid="skill-tag-chip-temp-tag"]')).toBeNull();
    expect(container.querySelector('[data-testid="skill-tag-chip-z"]')).not.toBeNull();
  });

  it("preserves pending tag edits when onChanged refresh fails (resolves false) so a second save keeps both edits (CODEX-W10-W3-1)", async () => {
    setSkillTagsMock.mockResolvedValue(undefined);
    const onChanged = vi.fn(async () => false);

    await act(async () =>
      root.render(
        <SkillTagEditor skillId="s-fail-refresh" tags={["z"]} allTags={[]} onChanged={onChanged} />,
      ),
    );

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-tag-add-btn"]')!
        .click();
    });
    const input = container.querySelector("input")!;
    const addConfirm = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Add",
    )!;
    await act(async () => setInputValue(input, "a"));
    await act(async () => addConfirm.click());
    await act(async () => {
      await Promise.resolve();
    });

    // Even after the failed refresh fulfilled with `false`, "a" MUST remain pending/visible.
    expect(setSkillTagsMock).toHaveBeenNthCalledWith(1, "s-fail-refresh", ["z", "a"]);
    expect(container.querySelector('[data-testid="skill-tag-chip-a"]')).not.toBeNull();

    // Second tag write while parent props are still stale ["z"] MUST submit ["z", "a", "c"].
    const input2 = container.querySelector("input")!;
    const addConfirm2 = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Add",
    )!;
    await act(async () => setInputValue(input2, "c"));
    await act(async () => addConfirm2.click());
    expect(setSkillTagsMock).toHaveBeenNthCalledWith(2, "s-fail-refresh", ["z", "a", "c"]);
  });
});
