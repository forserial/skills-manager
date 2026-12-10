// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, expect, it, vi } from "vitest";
import { Layout } from "./Layout";
import { Backup } from "../views/Backup";
import { cleanup, mount } from "../test-utils/mount";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));
vi.mock("../context/AppContext", () => ({ useApp: () => ({ managedSkills: [] }) }));
vi.mock("./Sidebar", () => ({ Sidebar: () => null }));
vi.mock("./CommandPalette", () => ({ CommandPalette: () => null }));
vi.mock("react-i18next", () => {
  const t = (key: string, options?: { count?: number }) =>
    options?.count === undefined ? key : `${key} ${options.count}`;
  return { useTranslation: () => ({ t }) };
});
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
  expect(node.textContent).toContain("backup.pushFailure.waiting 2");
  await act(async () => node.querySelector("button")!.click());
  expect(node.querySelector("h1")?.textContent).toBe("Backup");
  invoke.mockResolvedValue({ upstream_health: "healthy", commits_waiting: 0 });
  await act(async () => { window.dispatchEvent(new Event("focus")); });
  expect(node.textContent).not.toContain("backup.pushFailure.title");
});

it.each([
  { waiting: null, copy: "backup.pushFailure.waitingUnknown" },
  { waiting: 0, copy: "backup.pushFailure.waiting 0" },
])("shows $copy and polls local status while the push is unresolved", async ({ waiting, copy }) => {
  vi.useFakeTimers();
  try {
    invoke.mockReset().mockResolvedValue({ upstream_health: "push_failed", commits_waiting: waiting });
    const node = mount(<MemoryRouter><Layout /></MemoryRouter>);
    await act(async () => {});
    expect(node.textContent).toContain("backup.pushFailure.title");
    expect(node.textContent).toContain(copy);
    invoke.mockClear();
    await act(async () => { vi.advanceTimersByTime(60_000); });
    expect(invoke.mock.calls.map(([command]) => command)).toEqual(["git_backup_status"]);
    expect(node.textContent).toContain(copy);
  } finally {
    vi.useRealTimers();
  }
});

it.each(["detached", "unrelated_histories"])("keeps the recovery action for %s with a push error", async (topology) => {
  invoke.mockReset();
  invoke.mockImplementation(async (command: string) => {
    if (command === "git_backup_status") {
      return { is_repo: true, remote_url: "backup.git", upstream_health: topology, last_push_error: "push rejected" };
    }
    if (command === "git_backup_pending_conflicts" || command === "git_backup_list_versions") return [];
    return null;
  });
  const node = mount(<MemoryRouter><Backup /></MemoryRouter>);
  await act(async () => {});
  expect(node.textContent).toContain("backup.status.needsFix");
  const buttons = Array.from(node.querySelectorAll("button"));
  expect(buttons.some(button => button.textContent === "backup.actions.retry")).toBe(false);
  const repair = buttons.find(button => button.textContent === "settings.gitRecoveryTitle");
  expect(repair).toBeDefined();
  await act(async () => repair!.click());
  expect(document.body.textContent).toContain("settings.gitRecoveryCardRecloneTitle");
  expect(document.body.textContent).toContain(
    topology === "detached" ? "settings.gitRecoverySubtitleDetached" : "settings.gitRecoverySubtitleUnrelated",
  );
  expect(invoke.mock.calls.some(([command]) => command === "git_backup_sync")).toBe(false);
});
