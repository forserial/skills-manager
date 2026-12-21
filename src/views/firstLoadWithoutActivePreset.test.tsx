// @vitest-environment jsdom
// sm-m4g: app startup no longer activates a preset by itself, so the first load
// can find presets with none active, or no presets at all.
import { act } from "react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Sidebar } from "../components/Sidebar";
import { AppProvider, useApp } from "../context/AppContext";
import type { ManagedSkill, Preset } from "../lib/tauri";
import { cleanup, mount } from "../test-utils/mount";
import { MySkills } from "./MySkills";

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));
vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock("../i18n", () => ({ default: { t: (key: string) => key } }));

const preset = (id: string, name: string): Preset => ({
  id, name, description: null, icon: null,
  sort_order: 0, skill_count: 1, created_at: 0, updated_at: 0,
});

const skill = (name: string, presetIds: string[]): ManagedSkill => ({
  id: name, name, description: null,
  source_type: "local", source_ref: null, source_ref_resolved: null,
  source_subpath: null, source_branch: null, source_revision: null,
  remote_revision: null, update_status: "local_only",
  last_checked_at: null, last_check_error: null,
  central_path: `/library/${name}`, enabled: true,
  created_at: 0, updated_at: 0, status: "ok",
  targets: [], preset_ids: presetIds, tags: [],
  pack_key: "local:library", pack_label: "library", pack_kind: "local_folder",
  curation_note: null, in_any_preset: presetIds.length > 0,
});

let presets: Preset[];

beforeEach(() => {
  localStorage.clear();
  presets = [preset("work", "Work"), preset("home", "Home")];
  mocks.invoke.mockReset();
  mocks.invoke.mockImplementation(async (cmd: string) => {
    switch (cmd) {
      case "get_presets":
        return presets;
      case "get_managed_skills":
        return [skill("cedar", presets.map(({ id }) => id))];
      case "get_active_preset":
      case "get_settings":
      case "git_backup_status":
        return null;
      case "check_app_update":
        return { has_update: false };
      default:
        return [];
    }
  });
});
afterEach(cleanup);

function PresetState() {
  const { viewedPreset, activePreset } = useApp();
  return (
    <output>{`viewed=${viewedPreset?.name ?? "none"} active=${activePreset?.name ?? "none"}`}</output>
  );
}

async function loadApp() {
  const node = mount(
    <MemoryRouter>
      <AppProvider>
        <Sidebar />
        <main><MySkills /></main>
        <PresetState />
      </AppProvider>
    </MemoryRouter>
  );
  await act(async () => {});
  return node;
}

const presetState = (node: HTMLElement) => node.querySelector("output")?.textContent;

const presetRows = (node: HTMLElement) =>
  Array.from(
    node.querySelectorAll<HTMLElement>('[data-rfd-droppable-id="presets"] [data-rfd-draggable-id]')
  );

const deploymentCalls = () =>
  mocks.invoke.mock.calls.filter(([cmd]) =>
    ["apply_preset_to_default", "apply_preset_to_coding_agents", "switch_preset"].includes(cmd)
  );

it("lists the presets and lets you open one while none is active", async () => {
  const node = await loadApp();

  expect(presetRows(node).map((row) => row.querySelector("button")?.textContent)).toEqual(["Work1", "Home1"]);
  expect(presetState(node)).toBe("viewed=Work active=none");
  expect(node.querySelector("main")?.textContent).toContain("cedar");

  await act(async () => presetRows(node)[1].querySelector("button")!.click());
  expect(presetState(node)).toBe("viewed=Home active=none");
  expect(node.querySelector("main")?.textContent).toContain("cedar");
  expect(deploymentCalls()).toEqual([]);
});

it("renders a library without presets and offers to create one", async () => {
  presets = [];
  const node = await loadApp();

  expect(presetRows(node)).toEqual([]);
  expect(presetState(node)).toBe("viewed=none active=none");
  expect(node.querySelector("main")?.textContent).toContain("cedar");
  expect(node.textContent).toContain("sidebar.newPreset");
});
