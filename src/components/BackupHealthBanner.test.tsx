// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, expect, it, vi } from "vitest";
import { Layout } from "./Layout";
import { cleanup, mount } from "../test-utils/mount";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));
vi.mock("../context/AppContext", () => ({ useApp: () => ({}) }));
vi.mock("./Sidebar", () => ({ Sidebar: () => null }));
vi.mock("./CommandPalette", () => ({ CommandPalette: () => null }));
vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
afterEach(cleanup);

it("shows the push failure on Settings, opens Backup and clears after recovery", async () => {
  invoke.mockResolvedValue({ upstream_health: "push_failed", commits_waiting: 2 });
  const node = mount(
    <MemoryRouter initialEntries={["/settings"]}>
      <Routes>
        <Route element={<Layout />}>
          <Route path="/settings" element={<h1>Settings</h1>} />
          <Route path="/backup" element={<h1>Backup</h1>} />
        </Route>
      </Routes>
    </MemoryRouter>
  );
  await act(async () => {});
  expect(node.querySelector("h1")?.textContent).toBe("Settings");
  expect(node.textContent).toContain("backup.pushFailure.title");
  await act(async () => node.querySelector("button")!.click());
  expect(node.querySelector("h1")?.textContent).toBe("Backup");
  invoke.mockResolvedValue({ upstream_health: "healthy", commits_waiting: 0 });
  await act(async () => { window.dispatchEvent(new Event("focus")); });
  expect(node.textContent).not.toContain("backup.pushFailure.title");
});
