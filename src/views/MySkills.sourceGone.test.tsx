// @vitest-environment jsdom
// Ported from upstream 2962ed0 (#655, #608) and extended for sm-2eo.4: the
// fork adds `source_unreachable`, and shows a pin beside a source state.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { toast } from "sonner";
import * as api from "../lib/tauri";
import type { ManagedSkill } from "../lib/tauri";
import { MySkills } from "./MySkills";

const fixture = vi.hoisted(() => {
  const skill = {
    id: "gone", name: "gone", description: null, source_type: "git",
    source_ref: "https://example.test/skills", source_ref_resolved: null,
    source_subpath: "skills/gone", source_branch: null, source_revision: "old",
    remote_revision: "new", update_status: "update_available", last_checked_at: null,
    last_check_error: null, central_path: "/fixture/gone", enabled: true,
    created_at: 1, updated_at: 1, status: "ok", targets: [], preset_ids: [], tags: [],
    pack_key: "repo:example.test/skills", pack_label: "skills", pack_kind: "repo",
    curation_note: null, in_any_preset: false,
  } as ManagedSkill;
  return { skill, skills: [skill], refresh: vi.fn(async () => {}) };
});
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, options?: Record<string, unknown>) =>
      key + (options ? JSON.stringify(options) : ""),
  }),
}));
vi.mock("react-router-dom", () => ({ useNavigate: () => vi.fn() }));
vi.mock("sonner", () => ({ toast: { info: vi.fn(), success: vi.fn(), error: vi.fn(), warning: vi.fn() } }));
vi.mock("../context/AppContext", () => ({
  useApp: () => ({
    managedSkills: fixture.skills, tools: [], projects: [], viewedPreset: null, activePreset: null,
    evaluationSummaries: {}, detailSkillId: null,
    refreshManagedSkills: fixture.refresh, refreshPresets: fixture.refresh, refreshTools: fixture.refresh,
    refreshProjects: fixture.refresh, openSkillDetailById: vi.fn(), closeSkillDetail: vi.fn(),
  }),
  useOptionalApp: () => null,
}));
vi.mock("../hooks/useSkillViewMode", () => ({ useSkillViewMode: () => ["list", vi.fn(), false, vi.fn()] }));
vi.mock("../hooks/useLocalChangeMarkers", () => ({ useLocalChangeMarkers: () => ({}) }));
vi.mock("../hooks/useWatchedUpstreamMarkers", () => ({ useWatchedUpstreamMarkers: () => ({}) }));
vi.mock("../hooks/useEvaluateCardAction", () => ({ useEvaluateCardAction: () => vi.fn() }));
vi.mock("../hooks/useForkCardAction", () => ({
  useForkCardAction: () => ({ forkAction: vi.fn(), dialog: null }),
}));
vi.mock("../components/SkillDetailPanel", () => ({ SkillDetailPanel: () => null }));
vi.mock("../components/OrphanedFoldersNotice", () => ({ OrphanedFoldersNotice: () => null }));
vi.mock("../lib/tauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("../lib/tauri")>(),
  getPresetSkillOrder: vi.fn(async () => []),
  getAllTags: vi.fn(async () => []),
  gitBackupPendingConflicts: vi.fn(async () => []),
  getSettings: vi.fn(async () => null),
  gitBackupStatus: vi.fn(async () => null),
  updateSkill: vi.fn(),
  batchUpdateSkills: vi.fn(),
}));
// The fork's action lists hold empty slots, which the real menu skips.
type Action = { key: string; onSelect: () => void };
vi.mock("../components/CardActionMenu", () => ({
  CardActionMenu: ({ actions }: { actions: (Action | null | false | undefined)[] }) => (
    <>{actions.filter((action): action is Action => !!action).map((action) => <button key={action.key} data-action={action.key} onClick={(event) => { event.stopPropagation(); action.onSelect(); }}>{action.key}</button>)}</>
  ),
}));

let container: HTMLDivElement;
let root: Root;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.clearAllMocks();
  fixture.skills = [fixture.skill];
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

function updatedTo(update_status: string, last_check_error: string | null = null): api.UpdateSkillResult {
  return {
    skill: { ...fixture.skill, update_status, last_check_error },
    content_changed: false, pending_removals: [], removal_approval: null,
  } as unknown as api.UpdateSkillResult;
}

async function clickRefresh() {
  await act(async () => root.render(<MySkills />));
  const refresh = container.querySelector<HTMLButtonElement>('[data-action="refresh"]');
  expect(refresh).not.toBeNull();
  await act(async () => refresh!.click());
}

it("reports a removed upstream without an already-up-to-date toast", async () => {
  vi.mocked(api.updateSkill).mockResolvedValue(updatedTo("source_gone"));
  await clickRefresh();
  expect(api.updateSkill).toHaveBeenCalledWith("gone", undefined);
  expect(toast.info).toHaveBeenCalledWith("mySkills.updateStatus.sourceGone");
  expect(toast.info).not.toHaveBeenCalledWith("mySkills.updateActions.alreadyUpToDate");
  expect(toast.success).not.toHaveBeenCalled();
  expect(fixture.refresh).toHaveBeenCalled();
});

it("reports a repository that did not answer as unreachable, not as up to date", async () => {
  vi.mocked(api.updateSkill).mockResolvedValue(updatedTo("source_unreachable", "status code: 404"));
  await clickRefresh();
  expect(toast.warning).toHaveBeenCalledWith("mySkills.updateStatus.sourceUnreachable");
  expect(toast.info).not.toHaveBeenCalled();
  expect(toast.success).not.toHaveBeenCalled();
});

it("names both source states after a batch update", async () => {
  vi.mocked(api.batchUpdateSkills).mockResolvedValue({
    refreshed: 0, unchanged: 0, held_back: [], failed: [], pinned: [],
    source_gone: ["gone"], source_unreachable: ["a", "b"],
  });
  await act(async () => root.render(<MySkills />));
  const updateAll = [...container.querySelectorAll<HTMLButtonElement>("button")]
    .find((button) => button.textContent?.includes("mySkills.updateActions.updateAvailable"));
  expect(updateAll).toBeDefined();
  await act(async () => updateAll!.click());
  expect(api.batchUpdateSkills).toHaveBeenCalledWith(["gone"]);
  expect(toast.info).toHaveBeenCalledWith('mySkills.batchSourceGone{"count":1}');
  expect(toast.warning).toHaveBeenCalledWith('mySkills.batchSourceUnreachable{"count":2}');
});

// Owner's decision, detail 2: neither state hides the other.
it("shows a pin beside a gone source", async () => {
  fixture.skills = [{
    ...fixture.skill,
    update_status: "source_gone",
    pin: { pinned: true, revision: "old", pinned_at: 1, note: null },
  }];
  await act(async () => root.render(<MySkills />));
  expect(container.textContent).toContain("mySkills.updateStatus.sourceGone");
  expect(container.textContent).toContain("mySkills.updateStatus.pinned");
  expect(container.textContent).not.toContain("pin.badge");
});
