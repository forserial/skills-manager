// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AppProvider, useApp } from "../context/AppContext";
import type { Preset } from "../lib/tauri";
import { cleanup, mount } from "../test-utils/mount";
import { notifySyncInboxChanged, onOpenSyncInbox } from "./sync-inbox/inboxEvents";
import { Sidebar } from "./Sidebar";

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));
vi.mock("react-i18next", () => {
  const t = (key: string) => key;
  return { useTranslation: () => ({ t }) };
});
vi.mock("../i18n", () => ({ default: { t: (key: string) => key } }));

const preset = (id: string, name: string): Preset => ({
  id, name, description: null, icon: null,
  sort_order: 0, skill_count: 0, created_at: 0, updated_at: 0,
});

// Stands in for the Rust commands: creating leaves the active preset alone, and
// deleting the active one leaves no preset active.
let backend: { presets: Preset[]; activeId: string | null; inboxPending: number };

beforeEach(() => {
  localStorage.clear();
  backend = {
    presets: [preset("work", "Work"), preset("home", "Home")],
    activeId: "work",
    inboxPending: 0,
  };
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
      case "preview_delete_preset":
        return {
          preset_id: args?.id ?? "",
          preset_name: backend.presets.find((p) => p.id === args?.id)?.name ?? "",
          parent_presets: [],
          bound_targets: [],
        };
      case "get_settings":
        return null;
      case "check_app_update":
        return { has_update: false };
      case "list_inbox_items":
        return {
          items: [],
          total_items: backend.inboxPending,
          library_match_count: 0,
          vendor_bundled_count: 0,
          third_party_count: 0,
          ignored_count: 0,
          external_owned_count: 0,
          targets: [],
        };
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

it("shows a non-alarming pending badge when inbox has items and opens Sync Inbox on click", async () => {
  backend.inboxPending = 3;
  const onOpen = vi.fn();
  const unsub = onOpenSyncInbox(onOpen);

  const node = await renderSidebar();

  const badge = node.querySelector('[data-testid="sidebar-inbox-badge"]');
  expect(badge?.textContent).toBe("3");
  expect(badge?.className).not.toContain("red-");

  const trigger = Array.from(node.querySelectorAll("button")).find((btn) =>
    btn.textContent?.includes("sidebar.syncInbox")
  )!;
  await click(trigger);
  expect(onOpen).toHaveBeenCalledWith({ targetId: null });

  backend.inboxPending = 0;
  await act(async () => {
    notifySyncInboxChanged();
  });
  expect(node.querySelector('[data-testid="sidebar-inbox-badge"]')).toBeNull();

  unsub();
});

it("ignores an older pre-disposition inbox badge response arriving after a newer cleared count", async () => {
  type InboxPayload = {
    items: [];
    total_items: number;
    library_match_count: number;
    vendor_bundled_count: number;
    third_party_count: number;
    ignored_count: number;
    external_owned_count: number;
    targets: [];
  };
  const resolvers: Array<(payload: InboxPayload) => void> = [];
  const makePayload = (total: number): InboxPayload => ({
    items: [],
    total_items: total,
    library_match_count: 0,
    vendor_bundled_count: 0,
    third_party_count: 0,
    ignored_count: 0,
    external_owned_count: 0,
    targets: [],
  });

  const baseImpl = mocks.invoke.getMockImplementation()!;
  mocks.invoke.mockImplementation((cmd: string, args?: { id?: string; name?: string }) => {
    if (cmd === "list_inbox_items") {
      return new Promise<InboxPayload>((resolve) => {
        resolvers.push(resolve);
      });
    }
    return baseImpl(cmd, args);
  });

  const node = await renderSidebar();
  // Initial mount starts request #1 (slow pre-disposition response).
  expect(resolvers.length).toBeGreaterThanOrEqual(1);
  const firstReq = resolvers[resolvers.length - 1];

  // Trigger a newer notification (request #2) while request #1 is still in flight.
  await act(async () => {
    notifySyncInboxChanged();
  });
  const secondReq = resolvers[resolvers.length - 1];
  expect(secondReq).not.toBe(firstReq);

  // Newer response resolves FIRST with 0 pending items.
  await act(async () => {
    secondReq(makePayload(0));
  });
  expect(node.querySelector('[data-testid="sidebar-inbox-badge"]')).toBeNull();

  // Older stale response resolves SECOND with 5 pending items — must be ignored!
  await act(async () => {
    firstReq(makePayload(5));
  });
  expect(node.querySelector('[data-testid="sidebar-inbox-badge"]')).toBeNull();
});

it("renders an Effective Load navigation link targeting /effective-load", async () => {
  const node = mount(
    <MemoryRouter initialEntries={["/effective-load"]}>
      <AppProvider>
        <Sidebar />
      </AppProvider>
    </MemoryRouter>
  );
  await act(async () => {});

  const link = node.querySelector<HTMLAnchorElement>('a[href="/effective-load"]');
  expect(link).not.toBeNull();
  expect(link?.textContent).toContain("sidebar.effectiveLoad");
  expect(link?.className).toContain("bg-surface-active");
});

it("displays effective skill count with inherited indicator, bound target badge, Extract Core trigger, and delete impact warning", async () => {
  backend.presets = [
    {
      ...preset("composed", "Composed"),
      skill_count: 2,
      direct_skill_count: 2,
      effective_skill_count: 5,
      included_preset_ids: ["core"],
      bound_target_count: 2,
    },
    {
      ...preset("core", "Core"),
      skill_count: 3,
      direct_skill_count: 3,
      effective_skill_count: 3,
      included_by_preset_ids: ["composed"],
      bound_target_count: 0,
    },
  ];
  backend.activeId = null;

  const baseImpl = mocks.invoke.getMockImplementation()!;
  mocks.invoke.mockImplementation(async (cmd: string, args?: { id?: string; name?: string }) => {
    if (cmd === "preview_delete_preset" && args?.id === "core") {
      return {
        preset_id: "core",
        preset_name: "Core",
        parent_presets: [{ id: "composed", name: "Composed" }],
        bound_targets: [{ target_id: "global:codex", display_name: "Codex", kind: "global_agent" }],
      };
    }
    return baseImpl(cmd, args);
  });

  const node = await renderSidebar();

  const effectiveBadge = node.querySelector('[data-testid="preset-effective-count-badge-composed"]');
  expect(effectiveBadge?.textContent).toContain("5");
  expect(effectiveBadge?.textContent).toContain("+3");

  const boundBadge = node.querySelector('[data-testid="preset-bound-targets-badge-composed"]');
  expect(boundBadge?.textContent).toBe("2");

  // Extract Core button opens the ExtractCoreDialog.
  await click(node.querySelector<HTMLButtonElement>('[data-testid="sidebar-extract-core-btn"]')!);
  expect(node.querySelector('[data-testid="extract-core-dialog"]')).not.toBeNull();
  await click(button(node, "common.cancel"));

  // Deleting Core opens DeletePresetImpactDialog with parent + bound target impact.
  const deleteCore = node.querySelector<HTMLButtonElement>(
    '[data-rfd-draggable-id="core"] button[title="common.delete"]'
  )!;
  await click(deleteCore);
  expect(node.querySelector('[data-testid="delete-preset-impact-parents"]')?.textContent).toContain("Composed");
  expect(node.querySelector('[data-testid="delete-preset-impact-targets"]')?.textContent).toContain("Codex");
  await click(button(node, "common.delete"));
  expect(mocks.invoke).toHaveBeenCalledWith("delete_preset", { id: "core" });
});
