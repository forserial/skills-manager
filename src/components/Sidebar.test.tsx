// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AppProvider, useApp } from "../context/AppContext";
import type { Preset } from "../lib/tauri";
import { cleanup, mount } from "../test-utils/mount";
import { Sidebar } from "./Sidebar";

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));
vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock("../i18n", () => ({ default: { t: (key: string) => key } }));

const preset = (id: string, name: string): Preset => ({
  id, name, description: null, icon: null,
  sort_order: 0, skill_count: 0, created_at: 0, updated_at: 0,
});

// Stands in for the Rust commands: creating leaves the active preset alone, and
// deleting the active one leaves no preset active.
let backend: { presets: Preset[]; activeId: string | null };

beforeEach(() => {
  localStorage.clear();
  backend = { presets: [preset("work", "Work"), preset("home", "Home")], activeId: "work" };
  mocks.invoke.mockReset();
  mocks.invoke.mockImplementation(async (cmd: string, args?: { id?: string; name?: string }) => {
    switch (cmd) {
      case "get_presets":
        return [...backend.presets];
      case "get_active_preset":
        return backend.presets.find((p) => p.id === backend.activeId) ?? null;
      case "create_preset": {
        const created = preset("created", args?.name ?? "");
        backend.presets.push(created);
        return created;
      }
      case "delete_preset":
        backend.presets = backend.presets.filter((p) => p.id !== args?.id);
        if (backend.activeId === args?.id) backend.activeId = null;
        return null;
      case "get_settings":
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

async function renderSidebar() {
  const node = mount(
    <MemoryRouter>
      <AppProvider>
        <Sidebar />
        <PresetState />
      </AppProvider>
    </MemoryRouter>
  );
  await act(async () => {});
  return node;
}

const presetState = (node: HTMLElement) => node.querySelector("output")?.textContent;

const presetNames = (node: HTMLElement) =>
  Array.from(
    node.querySelectorAll('[data-rfd-droppable-id="presets"] [data-rfd-draggable-id]'),
    (row) => row.querySelector("button")?.textContent
  );

function button(node: HTMLElement, label: string): HTMLButtonElement {
  const found = Array.from(node.querySelectorAll("button")).find(
    (candidate) => candidate.textContent === label
  );
  if (!found) throw new Error(`no button labelled ${label}`);
  return found;
}

async function click(target: HTMLElement) {
  await act(async () => target.click());
}

const deploymentCommands = ["apply_preset_to_default", "apply_preset_to_coding_agents", "switch_preset"];
const deploymentCalls = () =>
  mocks.invoke.mock.calls.filter(([cmd]) => deploymentCommands.includes(cmd));

it("shows a remaining preset, with none active, after the active preset is deleted", async () => {
  const node = await renderSidebar();
  expect(presetState(node)).toBe("viewed=Work active=Work");

  const deleteWork = node.querySelector<HTMLButtonElement>(
    '[data-rfd-draggable-id="work"] button[title="common.delete"]'
  );
  await click(deleteWork!);
  await click(button(node, "common.delete"));

  expect(mocks.invoke).toHaveBeenCalledWith("delete_preset", { id: "work" });
  expect(presetNames(node)).toEqual(["Home"]);
  expect(presetState(node)).toBe("viewed=Home active=none");
  expect(deploymentCalls()).toEqual([]);
});

it("opens a new preset without making it the active one", async () => {
  const node = await renderSidebar();

  await click(button(node, "sidebar.newPreset"));
  const nameInput = node.querySelector<HTMLInputElement>(
    'input[placeholder="preset.namePlaceholder"]'
  )!;
  await act(async () => {
    // React tracks the value through the native setter, so assigning
    // `nameInput.value` directly would not register as a change.
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(nameInput, "Web Dev");
    nameInput.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await click(button(node, "common.create"));

  expect(presetNames(node)).toEqual(["Work", "Home", "Web Dev"]);
  expect(presetState(node)).toBe("viewed=Web Dev active=Work");
  expect(deploymentCalls()).toEqual([]);
});
