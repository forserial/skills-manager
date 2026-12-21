// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentRunnerInfo } from "../lib/evaluationApi";
import { EvaluationSettingsSection } from "./EvaluationSettingsSection";

const { listAgentRunnersMock, getSettingsMock, setSettingsMock } = vi.hoisted(() => ({
  listAgentRunnersMock: vi.fn(),
  getSettingsMock: vi.fn(),
  setSettingsMock: vi.fn(),
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string) => key,
  }),
}));

vi.mock("sonner", () => ({
  toast: { success: vi.fn(), error: vi.fn() },
}));

vi.mock("../context/AppContext", () => ({
  useApp: () => ({ managedSkills: [] }),
}));

vi.mock("../lib/tauri", () => ({
  listAgentRunners: listAgentRunnersMock,
  getSettings: getSettingsMock,
  setSettings: setSettingsMock,
}));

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

async function flush() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("EvaluationSettingsSection (sm-ye2)", () => {
  it("lists graduated Codex CLI without Experimental tag while preserving dynamic experimental flag", async () => {
    const runners: AgentRunnerInfo[] = [
      {
        key: "claude_code",
        display_name: "Claude Code",
        experimental: false,
        binary: "/usr/bin/claude",
        binary_error: null,
      },
      {
        key: "codex",
        display_name: "Codex CLI",
        experimental: false,
        binary: "/usr/bin/codex",
        binary_error: null,
      },
      {
        key: "preview_runner",
        display_name: "Preview CLI",
        experimental: true,
        binary: null,
        binary_error: "not on PATH",
      },
    ];
    listAgentRunnersMock.mockResolvedValue(runners);
    getSettingsMock.mockResolvedValue(null);

    await act(async () => root.render(<EvaluationSettingsSection />));
    await flush();

    const agentOptions = Array.from(
      container.querySelectorAll("select")[0].querySelectorAll("option"),
    ).map((opt) => opt.textContent);

    expect(agentOptions[0]).toBe("Claude Code");
    expect(agentOptions[1]).toBe("Codex CLI");
    expect(agentOptions[2]).toContain("evaluation.experimental");
    expect(container.textContent).toContain("not on PATH");
  });
});
