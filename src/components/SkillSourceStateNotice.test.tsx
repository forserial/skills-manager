// @vitest-environment jsdom
// sm-2eo.4: what the detail panel says about a skill in a source state.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { checkSkillUpdate, keepSkillAsLocal, type ManagedSkill } from "../lib/tauri";
import { SkillSourceStateNotice } from "./SkillSourceStateNotice";

const { toast, refreshManagedSkills } = vi.hoisted(() => ({
  toast: { success: vi.fn(), error: vi.fn() },
  refreshManagedSkills: vi.fn(async () => {}),
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) =>
      typeof opts?.defaultValue === "string" ? opts.defaultValue : key,
  }),
}));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => ({ useApp: () => ({ refreshManagedSkills }) }));
vi.mock("../lib/tauri", () => ({
  keepSkillAsLocal: vi.fn(async () => ({})),
  checkSkillUpdate: vi.fn(async () => ({})),
}));

const gitSkill: ManagedSkill = {
  id: "gone-id", name: "gone", description: null, source_type: "git",
  source_ref: "https://example.test/skills.git", source_ref_resolved: "https://example.test/skills.git",
  source_subpath: "skills/gone", source_branch: null, source_revision: "old", remote_revision: "new",
  update_status: "source_gone", last_checked_at: null, last_check_error: null,
  central_path: "/fixture/gone", enabled: true, created_at: 0, updated_at: 0, status: "ok",
  targets: [], preset_ids: [], tags: [],
  pack_key: "repo:example.test/skills", pack_label: "skills", pack_kind: "repo",
  curation_note: null, in_any_preset: false,
};

const fork = { git_url: "https://example.test/fork.git", subpath: "skills/gone", branch: "main" };

let container: HTMLDivElement;
let root: Root;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.clearAllMocks();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

async function render(skill: ManagedSkill) {
  await act(async () => root.render(<SkillSourceStateNotice skill={skill} />));
}

function commands() {
  return [...container.querySelectorAll("li")].map((item) => item.textContent);
}

function keepLocalButton() {
  return [...container.querySelectorAll("button")].find(
    (button) => button.textContent === "mySkills.sourceState.keepLocal"
  );
}

it("labels an upstream removal without offering it as an update", async () => {
  await render(gitSkill);
  expect(container.textContent).toContain("mySkills.updateStatus.sourceGone");
  expect(container.textContent).toContain("mySkills.sourceState.goneHint");
  expect(container.textContent).not.toContain("mySkills.updateActions.alreadyUpToDate");
  expect(container.textContent).not.toContain("mySkills.updateStatus.available");
});

it("says nothing for a healthy skill without check errors", async () => {
  await render({
    ...gitSkill,
    update_status: "up_to_date",
    last_check_error: null,
    suggested_sources: [fork],
  });
  expect(container.textContent).toBe("");
});

it("surfaces actionable multi-cause last_check_error and Retry Check button for error status (sm-566)", async () => {
  const multiCause =
    "fetch failed: remote hung up; fallback shallow clone failed: connection reset";
  await render({
    ...gitSkill,
    update_status: "error",
    last_check_error: multiCause,
    suggested_sources: [fork],
  });
  expect(container.querySelector('[data-testid="source-error-badge"]')?.textContent).toBe(
    "Check failed",
  );
  expect(container.querySelector('[data-testid="source-state-error-detail"]')?.textContent).toBe(
    multiCause,
  );
  expect(commands()).toEqual([]);

  const retryBtn = container.querySelector<HTMLButtonElement>(
    '[data-testid="source-state-retry-btn"]',
  )!;
  await act(async () => retryBtn.click());
  expect(checkSkillUpdate).toHaveBeenCalledWith("gone-id", true);
  expect(refreshManagedSkills).toHaveBeenCalled();
});

it("distinguishes failed updates from check failures and respects busy prop (sm-566)", async () => {
  await render({
    ...gitSkill,
    update_status: "update_available",
    last_check_error: "Update failed: local merge conflict in SKILL.md",
  });
  expect(container.querySelector('[data-testid="source-error-badge"]')?.textContent).toBe(
    "Update failed",
  );
  expect(
    container.querySelector('[data-testid="source-state-error-detail"]')?.textContent,
  ).toContain("local merge conflict in SKILL.md");

  await act(async () =>
    root.render(
      <SkillSourceStateNotice
        skill={{ ...gitSkill, update_status: "error", last_check_error: "network error" }}
        busy={true}
      />,
    ),
  );
  expect(
    container.querySelector<HTMLButtonElement>('[data-testid="source-state-retry-btn"]')?.disabled,
  ).toBe(true);
});

it("shows what an unreachable repository answered", async () => {
  await render({ ...gitSkill, update_status: "source_unreachable", last_check_error: "status code: 404" });
  expect(container.textContent).toContain("mySkills.updateStatus.sourceUnreachable");
  expect(container.textContent).toContain("mySkills.sourceState.unreachableHint");
  expect(container.textContent).toContain("status code: 404");
});

// Owner's decision, detail 2.
it("shows a pin beside the source state", async () => {
  await render({ ...gitSkill, pin: { pinned: true, revision: "old", pinned_at: 1, note: null } });
  expect(container.textContent).toContain("mySkills.updateStatus.sourceGone");
  expect(container.textContent).toContain("mySkills.updateStatus.pinned");
});

// Owner's decision, detail 4. Which watches qualify is the backend's call
// (`source_state::switch_suggestions`); the notice shows what it was given.
it("suggests switching to the watched upstreams the backend offers", async () => {
  await render({ ...gitSkill, suggested_sources: [fork] });
  expect(container.textContent).toContain("mySkills.sourceState.switchSuggestion");
  expect(commands()).toEqual([
    "skills-manager-cli skills set-source gone-id --git-url https://example.test/fork.git --subpath skills/gone --branch main",
  ]);
});

// Round 2, A6: two skills can share a name, so the command names the id, and
// a command copied into PowerShell or a POSIX shell must read the same in both.
it("quotes every argument the same way for PowerShell and POSIX shells", async () => {
  const url = "https://example.test/fork.git";
  await render({
    ...gitSkill,
    name: "shared name",
    suggested_sources: [
      { git_url: url, subpath: "skills/my skill", branch: "it's" },
      { git_url: url, subpath: "skills/$HOME", branch: null },
      { git_url: url, subpath: "it's $HOME", branch: null },
    ],
  });
  expect(commands()).toEqual([
    `skills-manager-cli skills set-source gone-id --git-url ${url} --subpath "skills/my skill" --branch "it's"`,
    `skills-manager-cli skills set-source gone-id --git-url ${url} --subpath 'skills/$HOME'`,
    // No quoting reads the same in both shells: the values, not a command.
    `${url} it's $HOME`,
  ]);
  expect(container.textContent).not.toContain("shared name");
  expect(container.textContent).not.toContain("'\\''");
});

it("offers no suggestion without one, and none left from the previous skill", async () => {
  await render({ ...gitSkill, suggested_sources: [fork] });
  expect(commands()).toHaveLength(1);
  await render({ ...gitSkill, id: "other-id", name: "other" });
  expect(container.textContent).not.toContain("mySkills.sourceState.switchSuggestion");
  expect(commands()).toEqual([]);
});

it("offers no suggestion for an unreachable skill", async () => {
  await render({ ...gitSkill, update_status: "source_unreachable", suggested_sources: [fork] });
  expect(commands()).toEqual([]);
});

it.each(["source_gone", "source_unreachable"])("keeps a %s skill as a local skill", async (state) => {
  await render({ ...gitSkill, update_status: state });
  await act(async () => keepLocalButton()!.click());
  expect(keepSkillAsLocal).toHaveBeenCalledWith("gone-id");
  expect(toast.success).toHaveBeenCalledWith("mySkills.sourceState.keptLocal");
  expect(refreshManagedSkills).toHaveBeenCalled();
});

it("reports a skill that could not be kept as local", async () => {
  vi.mocked(keepSkillAsLocal).mockRejectedValueOnce({
    kind: "not_found",
    message: "The library copy of gone is missing",
  });
  await render(gitSkill);
  await act(async () => keepLocalButton()!.click());
  expect(toast.error).toHaveBeenCalledWith("The library copy of gone is missing");
  expect(refreshManagedSkills).not.toHaveBeenCalled();
  expect(keepLocalButton()!.disabled).toBe(false);
});
