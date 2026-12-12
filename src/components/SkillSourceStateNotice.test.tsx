// @vitest-environment jsdom
// sm-2eo.4: what the detail panel says about a skill in a source state.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ManagedSkill } from "../lib/tauri";
import { getWatchedUpstreams, type WatchedUpstream } from "../lib/watchedUpstreamsApi";
import { SkillSourceStateNotice } from "./SkillSourceStateNotice";

vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock("../lib/watchedUpstreamsApi", () => ({ getWatchedUpstreams: vi.fn(async () => []) }));

const gitSkill: ManagedSkill = {
  id: "gone-id", name: "gone", description: null, source_type: "git",
  source_ref: "https://example.test/skills.git", source_ref_resolved: "https://example.test/skills.git",
  source_subpath: "skills/gone", source_branch: null, source_revision: "old", remote_revision: "new",
  update_status: "source_gone", last_checked_at: null, last_check_error: null,
  central_path: "/fixture/gone", enabled: true, created_at: 0, updated_at: 0, status: "ok",
  targets: [], preset_ids: [], tags: [],
};

function watch(git_url: string, subpath: string | null, branch: string | null = null): WatchedUpstream {
  return {
    id: `${git_url}#${subpath}`, git_url, subpath, branch, last_seen_revision: null, note: null,
    added_at: 0, remote_revision: null, moved: false, checked_at: null, check_error: null,
  };
}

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

it("labels an upstream removal without offering it as an update", async () => {
  await render(gitSkill);
  expect(container.textContent).toContain("mySkills.updateStatus.sourceGone");
  expect(container.textContent).toContain("mySkills.sourceState.goneHint");
  expect(container.textContent).not.toContain("mySkills.updateActions.alreadyUpToDate");
  expect(container.textContent).not.toContain("mySkills.updateStatus.available");
});

it("says nothing for a skill in neither state", async () => {
  await render({ ...gitSkill, update_status: "error", last_check_error: "boom" });
  expect(container.textContent).toBe("");
  expect(getWatchedUpstreams).not.toHaveBeenCalled();
});

it("shows what an unreachable repository answered", async () => {
  await render({ ...gitSkill, update_status: "source_unreachable", last_check_error: "status code: 404" });
  expect(container.textContent).toContain("mySkills.updateStatus.sourceUnreachable");
  expect(container.textContent).toContain("mySkills.sourceState.unreachableHint");
  expect(container.textContent).toContain("status code: 404");
  expect(getWatchedUpstreams).not.toHaveBeenCalled();
});

// Owner's decision, detail 2.
it("shows a pin beside the source state", async () => {
  await render({ ...gitSkill, pin: { pinned: true, revision: "old", pinned_at: 1, note: null } });
  expect(container.textContent).toContain("mySkills.updateStatus.sourceGone");
  expect(container.textContent).toContain("mySkills.updateStatus.pinned");
});

// Owner's decision, detail 4.
it("suggests switching to a watched upstream, but not to the location that is gone", async () => {
  vi.mocked(getWatchedUpstreams).mockResolvedValue([
    watch("https://example.test/skills.git", "skills/gone"),
    watch("https://example.test/fork.git", "skills/gone", "main"),
  ]);
  await render(gitSkill);
  expect(getWatchedUpstreams).toHaveBeenCalledWith("gone-id");
  expect(container.textContent).toContain("mySkills.sourceState.switchSuggestion");
  const commands = [...container.querySelectorAll("li")].map((item) => item.textContent);
  expect(commands).toEqual([
    "skills-manager-cli skills set-source gone --git-url https://example.test/fork.git --subpath skills/gone --branch main",
  ]);
});

it("offers no suggestion when the only watch is the location that is gone", async () => {
  vi.mocked(getWatchedUpstreams).mockResolvedValue([watch("https://example.test/skills.git", "skills/gone")]);
  await render(gitSkill);
  expect(container.textContent).not.toContain("mySkills.sourceState.switchSuggestion");
});
