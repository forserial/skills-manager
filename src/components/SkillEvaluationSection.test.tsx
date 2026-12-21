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
  appMockState,
} = vi.hoisted(() => ({
  listAgentRunnersMock: vi.fn(),
  getSettingsMock: vi.fn(),
  getSkillEvaluationsMock: vi.fn(),
  refreshEvaluationSummariesMock: vi.fn(),
  startEvaluationMock: vi.fn(),
  appMockState: {
    evaluationRuns: {} as Record<string, {
      runId: string;
      phase: "starting" | "running" | "finished" | "failed" | "cancelled";
      agent?: string | null;
      lines: string[];
      error?: string;
    }>,
  },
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
    evaluationRuns: appMockState.evaluationRuns,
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
  pack_key: "local:lib",
  pack_label: "lib",
  pack_kind: "local_folder",
  curation_note: null,
  in_any_preset: false,
};

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.clearAllMocks();
  appMockState.evaluationRuns = {};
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
    // Once switched away from the failed runner, banner keeps original runner attribution
    // and hides the switch-runner CTA instead of offering to switch back to the failed runner.
    expect(
      container.querySelector('[data-testid="evaluation-auth-recovery"]')?.textContent,
    ).toContain("claude auth login");
    expect(
      container.querySelector('[data-testid="evaluation-auth-recovery"]')?.textContent,
    ).not.toContain("codex login");
    expect(
      container.querySelector('[data-testid="evaluation-switch-runner-btn"]'),
    ).toBeNull();
  });

  it("keeps live failed evaluationRuns auth attribution pinned to the originating runner after switching <select> (AGY-W10-W3-2, CODEX-W10-W3-6)", async () => {
    const liveSkill: ManagedSkill = { ...skill, id: "eval-auth-live-skill" };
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
    appMockState.evaluationRuns = {
      [liveSkill.id]: {
        runId: "live-run-1",
        phase: "failed",
        agent: "claude_code",
        lines: [],
        error: "Claude Code is not signed in (authentication failed).",
      },
    };
    listAgentRunnersMock.mockResolvedValue(runners);
    getSettingsMock.mockResolvedValue(null);
    getSkillEvaluationsMock.mockResolvedValue([]);

    await act(async () => root.render(<SkillEvaluationSection skill={liveSkill} />));

    const toggleBtn = container.querySelector<HTMLButtonElement>('button[aria-controls="skill-evaluation"]')!;
    await act(async () => toggleBtn.click());
    await flush();

    const recoveryBefore = container.querySelector('[data-testid="evaluation-auth-recovery"]')!;
    expect(recoveryBefore.textContent).toContain("claude auth login");
    expect(
      container.querySelector('[data-testid="evaluation-switch-runner-btn"]')?.textContent,
    ).toContain("Codex CLI");

    // Click 1-click Switch to Codex CLI: banner MUST stay attributed to Claude Code,
    // never rewrite to `codex login`, and must hide the switch button.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="evaluation-switch-runner-btn"]')!
        .click();
    });

    const agentSelect = container.querySelectorAll("select")[0] as HTMLSelectElement;
    expect(agentSelect.value).toBe("codex");
    const recoveryAfter = container.querySelector('[data-testid="evaluation-auth-recovery"]')!;
    expect(recoveryAfter.textContent).toContain("claude auth login");
    expect(recoveryAfter.textContent).not.toContain("codex login");
    expect(
      container.querySelector('[data-testid="evaluation-switch-runner-btn"]'),
    ).toBeNull();
  });
});
