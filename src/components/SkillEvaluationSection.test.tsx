// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ManagedSkill } from "../lib/tauri";
import type { AgentRunnerInfo, EvaluationRecord } from "../lib/evaluationApi";
import { SkillEvaluationSection } from "./SkillEvaluationSection";

const {
  listAgentRunnersMock,
  getSettingsMock,
  getSkillEvaluationsMock,
  refreshEvaluationSummariesMock,
  startEvaluationMock,
} = vi.hoisted(() => ({
  listAgentRunnersMock: vi.fn(),
  getSettingsMock: vi.fn(),
  getSkillEvaluationsMock: vi.fn(),
  refreshEvaluationSummariesMock: vi.fn(),
  startEvaluationMock: vi.fn(),
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) =>
      typeof opts?.defaultValue === "string"
        ? opts.defaultValue.replace(/\{\{(\w+)\}\}/g, (_, k: string) => String(opts[k] ?? ""))
        : key,
  }),
}));

vi.mock("sonner", () => ({
  toast: { success: vi.fn(), error: vi.fn() },
}));

vi.mock("../lib/tauri", () => ({
  listAgentRunners: listAgentRunnersMock,
  getSettings: getSettingsMock,
  getSkillEvaluations: getSkillEvaluationsMock,
  installFromSkillssh: vi.fn(),
}));

vi.mock("../context/AppContext", () => ({
  useApp: () => ({
    evaluationRuns: {},
    evaluationSummaries: {},
    refreshEvaluationSummaries: refreshEvaluationSummariesMock,
    startEvaluation: startEvaluationMock,
    cancelEvaluation: vi.fn(),
    managedSkills: [{ id: "judge", name: "skill-judge", tags: [] }],
    refreshManagedSkills: vi.fn(async () => {}),
    refreshPresets: vi.fn(async () => {}),
  }),
}));

const skill: ManagedSkill = {
  id: "eval-auth-skill",
  name: "demo-eval",
  description: null,
  source_type: "local",
  source_ref: null,
  source_ref_resolved: null,
  source_subpath: null,
  source_branch: null,
  source_revision: null,
  remote_revision: null,
  update_status: "local_only",
  last_checked_at: null,
  last_check_error: null,
  central_path: "/lib/demo-eval",
  enabled: true,
  created_at: 0,
  updated_at: 0,
  status: "ok",
  targets: [],
  preset_ids: [],
  tags: [],
};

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

describe("SkillEvaluationSection (sm-ye2 & sm-566)", () => {
  it("renders graduated Codex CLI without Experimental label and shows actionable auth recovery with 1-click switch", async () => {
    const runners: AgentRunnerInfo[] = [
      {
        key: "claude_code",
        display_name: "Claude Code",
        experimental: false,
        binary: "/usr/local/bin/claude",
        binary_error: null,
      },
      {
        key: "codex",
        display_name: "Codex CLI",
        experimental: false,
        binary: "/usr/local/bin/codex",
        binary_error: null,
      },
    ];
    const failedAuth: EvaluationRecord = {
      id: "ev-auth-1",
      skill_id: skill.id,
      skill_content_hash: "h",
      evaluator: "skill-judge",
      evaluator_content_hash: null,
      agent: "claude_code",
      model: null,
      status: "failed",
      started_at: 1,
      finished_at: 2,
      duration_ms: 100,
      cost_usd: null,
      result: null,
      report_md: null,
      error: "Claude Code is not signed in (authentication failed). Run `claude auth login` in a terminal, then try again.",
      stale: false,
      source_revision: null,
      baseline_revision: null,
      subject: "library",
      upstream_revision: null,
    };

    listAgentRunnersMock.mockResolvedValue(runners);
    getSettingsMock.mockResolvedValue(null);
    getSkillEvaluationsMock.mockResolvedValue([failedAuth]);

    await act(async () => root.render(<SkillEvaluationSection skill={skill} />));

    // Expand evaluation section.
    const toggleBtn = container.querySelector<HTMLButtonElement>('button[aria-controls="skill-evaluation"]')!;
    await act(async () => toggleBtn.click());
    await flush();

    const options = Array.from(container.querySelectorAll("select")[0].querySelectorAll("option")).map(
      (opt) => opt.textContent,
    );
    expect(options).toEqual(["Claude Code", "Codex CLI"]);

    const recovery = container.querySelector('[data-testid="evaluation-auth-recovery"]');
    expect(recovery).not.toBeNull();
    expect(recovery?.textContent).toContain("claude auth login");
    expect(recovery?.textContent).toContain("Codex CLI");

    const switchBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="evaluation-switch-runner-btn"]',
    )!;
    await act(async () => switchBtn.click());

    const agentSelect = container.querySelectorAll("select")[0] as HTMLSelectElement;
    expect(agentSelect.value).toBe("codex");
  });
});
