// @vitest-environment jsdom
import { act } from "react";
import { afterEach, expect, it, vi } from "vitest";
import { StartupSyncConversionNotice } from "./StartupSyncConversionNotice";
import { cleanup, mount } from "../test-utils/mount";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
const toast = vi.hoisted(() => ({ info: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("react-i18next", () => {
  const t = (key: string, options?: { count?: number; agents?: string }) =>
    `${key}:${options?.count}:${options?.agents}`;
  return { useTranslation: () => ({ t }) };
});
afterEach(() => {
  cleanup();
  invoke.mockReset();
  toast.info.mockReset();
});

it("announces how many deployments were converted, and for which agents", async () => {
  invoke.mockResolvedValue({
    converted: 3,
    agents: [
      { agent: "antigravity", display_name: "Antigravity", count: 2 },
      { agent: "cursor", display_name: "Cursor", count: 1 },
    ],
  });
  mount(<StartupSyncConversionNotice />);
  await act(async () => {});

  expect(invoke).toHaveBeenCalledWith("take_startup_sync_conversion");
  expect(toast.info).toHaveBeenCalledTimes(1);
  expect(toast.info.mock.calls[0][0]).toBe(
    "settings.syncModeConverted:3:Antigravity (2), Cursor (1)"
  );
});

it("says nothing when the launch converted nothing", async () => {
  invoke.mockResolvedValue(null);
  mount(<StartupSyncConversionNotice />);
  await act(async () => {});

  expect(invoke).toHaveBeenCalledWith("take_startup_sync_conversion");
  expect(toast.info).not.toHaveBeenCalled();
});
