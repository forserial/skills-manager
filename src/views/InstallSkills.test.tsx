// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import { onOpenSyncInbox } from "../components/sync-inbox/inboxEvents";
import { InstallSkills } from "./InstallSkills";

const { invoke, toast, refreshManagedSkills, refreshPresets, openSkillDetailById } = vi.hoisted(
  () => ({
    invoke: vi.fn(),
    toast: {
      success: vi.fn(),
      warning: vi.fn(),
      error: vi.fn(),
      info: vi.fn(),
      loading: vi.fn(() => "toast-id"),
      dismiss: vi.fn(),
    },
    refreshManagedSkills: vi.fn(async () => {}),
    refreshPresets: vi.fn(async () => {}),
    openSkillDetailById: vi.fn(),
  })
);

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => ({
  useApp: () => ({
    refreshPresets,
    refreshManagedSkills,
    managedSkills: [],
    openSkillDetailById,
    tools: [
      {
        key: "claude_code",
        display_name: "Claude Code",
        installed: true,
        skills_dir: "/home/.claude/skills",
        enabled: true,
        is_custom: false,
        has_path_override: false,
        project_relative_skills_dir: ".claude/skills",
        has_project_path_override: false,
        category: "coding",
        icon: null,
      },
    ],
  }),
}));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) =>
      typeof opts?.defaultValue === "string"
        ? opts.defaultValue.replace(/\{\{(\w+)\}\}/g, (_, k) => String(opts[k] ?? ""))
        : opts
          ? `${key}(${Object.values(opts).join(",")})`
          : key,
  }),
}));

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("InstallSkills unified local scan (F6)", () => {
  it("renders unified scan target labels, note, Open Inbox action, and imports discovered skill", async () => {
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "scan_local_skills") {
        return {
          tools_scanned: 3,
          skills_found: 2,
          groups: [
            {
              name: "custom-helper",
              fingerprint: "fp-1",
              imported: false,
              found_at: 1700000000000,
              locations: [
                {
                  id: "entry-1",
                  tool: "claude_code",
                  found_path: "/home/.claude/skills/custom-helper",
                },
                {
                  id: "entry-2",
                  tool: "agents_shared",
                  found_path: "/home/.agents/skills/custom-helper",
                },
              ],
            },
          ],
        };
      }
      if (cmd === "import_existing_skill") {
        return undefined;
      }
      return {};
    });

    const onInboxOpen = vi.fn();
    const unsub = onOpenSyncInbox(onInboxOpen);

    const node = mount(
      <MemoryRouter initialEntries={["/install?tab=local"]}>
        <Routes>
          <Route path="/install" element={<InstallSkills />} />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    expect(invoke).toHaveBeenCalledWith("scan_local_skills");
    expect(node.querySelector('[data-testid="install-unified-scan-note"]')?.textContent).toContain(
      "stopped WSL"
    );

    const labels = [...node.querySelectorAll('[data-testid="scan-location-target-label"]')].map(
      (el) => el.textContent
    );
    expect(labels).toEqual(["Claude Code", "Shared (~/.agents/skills)"]);

    // Open Inbox action opens Sync Inbox drawer
    const inboxBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="install-open-sync-inbox-btn"]'
    )!;
    await act(async () => {
      inboxBtn.click();
    });
    expect(onInboxOpen).toHaveBeenCalledWith({ targetId: null });

    // Import discovered skill
    const importBtn = [...node.querySelectorAll("button")].find((btn) =>
      btn.textContent?.includes("install.scan.importOne")
    )!;
    await act(async () => {
      importBtn.click();
    });
    expect(invoke).toHaveBeenCalledWith("import_existing_skill", {
      sourcePath: "/home/.claude/skills/custom-helper",
      name: "custom-helper",
    });

    unsub();
  });

  it("renders empty unified scan state cleanly when no actionable skills are found", async () => {
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "scan_local_skills") {
        return { tools_scanned: 4, skills_found: 0, groups: [] };
      }
      return {};
    });

    const node = mount(
      <MemoryRouter initialEntries={["/install?tab=local"]}>
        <Routes>
          <Route path="/install" element={<InstallSkills />} />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {});

    expect(node.textContent).toContain("install.scan.noResults");
  });
});
