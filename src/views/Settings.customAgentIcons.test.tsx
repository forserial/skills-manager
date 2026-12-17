// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import i18next from "i18next";
import { I18nextProvider } from "react-i18next";
import en from "../i18n/en.json";
import zh from "../i18n/zh.json";
import type { ToolInfo } from "../lib/tauri";
import { cleanup, mount } from "../test-utils/mount";
import { Settings } from "./Settings";

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), refreshTools: vi.fn() }));

vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@tauri-apps/api/app", () => ({ getVersion: vi.fn(async () => "") }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn() }));
vi.mock("@tauri-apps/plugin-clipboard-manager", () => ({ writeText: vi.fn() }));
vi.mock("@tauri-apps/plugin-updater", () => ({ check: vi.fn() }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn(), confirm: vi.fn() }));
vi.mock("react-router-dom", () => ({ useNavigate: () => vi.fn() }));
vi.mock("../context/AppContext", () => ({
  useApp: () => app,
  useOptionalApp: () => app,
}));
vi.mock("../context/ThemeContext", () => ({
  useThemeContext: () => ({ theme: "system", setTheme: vi.fn() }),
}));
vi.mock("../components/EvaluationSettingsSection", () => ({ EvaluationSettingsSection: () => null }));
vi.mock("../components/WhatsNewDialog", () => ({ WhatsNewDialog: () => null }));

function customAgent(key: string, icon: string | null): ToolInfo {
  return {
    key, display_name: key, installed: true, skills_dir: `/agents/${key}/skills`, enabled: true,
    is_custom: true, has_path_override: false, project_relative_skills_dir: null,
    has_project_path_override: false, category: "coding", icon,
  };
}

const app = {
  tools: [customAgent("first_agent", null), customAgent("second_agent", "cursor")],
  refreshTools: mocks.refreshTools,
  refreshManagedSkills: vi.fn(),
  openHelp: vi.fn(),
  appUpdate: null,
  refreshAppUpdate: vi.fn(),
};

const i18n = i18next.createInstance();

beforeAll(async () => {
  await i18n.init({
    lng: "en",
    resources: { en: { translation: en }, zh: { translation: zh } },
    interpolation: { escapeValue: false },
    react: { useSuspense: false },
  });
});

beforeEach(() => {
  vi.clearAllMocks();
  mocks.invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "get_central_repo_warnings") return [];
    if (cmd === "get_central_repo_path") return "/fixture/library";
    return null;
  });
});

afterEach(async () => {
  cleanup();
  vi.restoreAllMocks();
  await i18n.changeLanguage("en");
});

async function render() {
  let node!: HTMLDivElement;
  await act(async () => {
    node = mount(
      <I18nextProvider i18n={i18n}>
        <Settings />
      </I18nextProvider>,
    );
  });
  return node;
}

async function click(target: HTMLElement) {
  await act(async () => target.click());
}

async function pressKey(element: HTMLElement, code: string) {
  await act(async () => {
    element.dispatchEvent(new KeyboardEvent("keydown", { key: code === "Space" ? " " : code, code, bubbles: true }));
    await new Promise((resolve) => setTimeout(resolve, 30));
  });
}

function buttonsTitled(node: HTMLElement, title: string): HTMLButtonElement[] {
  return Array.from(node.querySelectorAll<HTMLButtonElement>("button")).filter(
    (button) => button.title === title,
  );
}

function dragHandles(node: HTMLElement): HTMLButtonElement[] {
  return buttonsTitled(node, i18n.t("settings.dragToReorder"));
}

function editIconButton(node: HTMLElement, agentKey: string): HTMLButtonElement {
  const card = dragHandles(node)
    .map((handle) => handle.parentElement!)
    .find((row) => row.textContent?.includes(agentKey))!;
  return buttonsTitled(card, i18n.t("settings.changeAgentIcon"))[0];
}

function expectNoSortableButtonAbove(button: HTMLElement) {
  expect(button.parentElement?.closest('[role="button"], [aria-roledescription="sortable"]')).toBeNull();
}

// sm-1pg.4 round 1 (B2): as #609 did for My Skills, the drag handle, not the
// card, carries the sortable button role, so the custom-agent icon controls
// inside a card are not nested in another button.
describe("Settings custom agent cards", () => {
  it("give the sortable role to the drag handle and leave the icon controls outside it", async () => {
    const node = await render();
    const handles = dragHandles(node);
    expect(handles).toHaveLength(2);
    for (const handle of handles) {
      expect(handle.getAttribute("role")).toBe("button");
      expect(handle.tabIndex).toBe(0);
      expect(handle.getAttribute("aria-roledescription")).toBe("sortable");
      expect(handle.getAttribute("aria-describedby")).toBeTruthy();
    }

    const edit = editIconButton(node, "first_agent");
    expectNoSortableButtonAbove(edit);
    await click(edit);
    const picker = edit.parentElement!.querySelector<HTMLElement>(".grid")!;
    const pickerButtons = Array.from(picker.querySelectorAll<HTMLButtonElement>("button"));
    expect(pickerButtons.length).toBeGreaterThan(1);
    for (const button of pickerButtons) {
      expectNoSortableButtonAbove(button);
      expect(button.getAttribute("aria-label")).toBe(button.title);
    }
  });

  it("reorder with Space, ArrowDown, Space from the focused handle", async () => {
    const node = await render();
    const handles = dragHandles(node);
    const grid = handles[0].closest(".grid")!;
    const sortables = Array.from(grid.children);
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      const index = Math.max(sortables.indexOf(this), 0);
      return { x: 0, y: index * 100, top: index * 100, left: 0, right: 200,
        bottom: (index + 1) * 100, width: 200, height: 100, toJSON: () => ({}) };
    });

    handles[0].focus();
    await pressKey(handles[0], "Space");
    expect(handles[0].getAttribute("aria-pressed")).toBe("true");
    await pressKey(handles[0], "ArrowDown");
    await pressKey(handles[0], "Space");

    expect(mocks.invoke).toHaveBeenCalledWith("set_tool_order_cmd", {
      order: ["second_agent", "first_agent"],
    });
    expect(mocks.refreshTools).toHaveBeenCalled();
  });
});

// sm-1pg.4 round 1 (B3): both icon pickers name their clear option in the
// user's language.
describe("Settings icon pickers in Chinese", () => {
  it("label the clear option with the Chinese text in the add form and the inline editor", async () => {
    await i18n.changeLanguage("zh");
    const node = await render();

    const [addAgent] = Array.from(node.querySelectorAll<HTMLButtonElement>("button")).filter(
      (button) => button.textContent?.trim() === zh.settings.addCustomAgent,
    );
    await click(addAgent);
    await click(editIconButton(node, "second_agent"));

    const clearOptions = buttonsTitled(node, zh.settings.noIcon);
    expect(clearOptions).toHaveLength(2);
    for (const option of clearOptions) {
      expect(option.getAttribute("aria-label")).toBe(zh.settings.noIcon);
    }
    expect(buttonsTitled(node, en.settings.noIcon)).toHaveLength(0);
  });
});
