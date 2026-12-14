// @vitest-environment jsdom
// sm-2eo.7: the Health page renders the report `get_health_report` returns,
// and each action reaches the command it stands for.
import { act } from "react";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { HealthReport, OwnerGroup } from "../lib/healthApi";
import { Health } from "./Health";

const { invoke, toast, refreshManagedSkills } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), error: vi.fn() },
  refreshManagedSkills: vi.fn(async () => {}),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => ({ useApp: () => ({ refreshManagedSkills }) }));
vi.mock("react-i18next", () => {
  // `key` alone, or `key(value, …)` with the values it interpolates.
  const t = (key: string, options?: Record<string, unknown>) =>
    options ? `${key}(${Object.values(options).join(", ")})` : key;
  return { useTranslation: () => ({ t }) };
});

const NO_COUNTS = {
  up_to_date: 0, update_available: 0, unknown: 0, skipped: 0, pinned: 0, held_removals: 0,
  held_overwrites: 0, held_merge_conflict: 0, held_back: 0, source_gone: 0, source_unreachable: 0,
  failed: 0,
};

const ROUND_COUNTS = {
  checked: 5, available: 1, updated: 1, unchanged: 3, held_back: 0, pinned: 0, skipped_held: 1,
  skipped_backoff: 2, probed: 1, source_gone: 0, source_unreachable: 0, failed: 0,
};

const healthy: HealthReport = {
  generated_at: "2026-12-14T10:00:00Z",
  checked: false,
  needs_owner: false,
  updates: {
    total: 3,
    needs_owner: 0,
    counts: { ...NO_COUNTS, up_to_date: 2, pinned: 1 },
    groups: [],
    pinned_in_source_state: [],
  },
  backup: {
    configured: true, needs_owner: false, status: "healthy",
    remote_url: "https://git.test/me/backup.git", branch: "main",
    last_successful_push: "2026-12-14T09:00:00Z", last_failed_push: null,
    consecutive_push_failures: 0, commits_waiting: 0, last_error: null,
    credential_source: "stored_token", last_contact_at: "2026-12-14T09:00:00Z",
    last_contact_succeeded: true, actions: ["open_backup"],
  },
  remotes: [
    {
      scope: "backup", key: "b", url: "https://git.test/me/backup", skill_count: 0,
      last_successful_contact: "2026-12-14T09:00:00Z", credential_source: "stored_token",
      consecutive_failures: 0, last_failure_at: null, retry_after: null,
    },
    {
      scope: "source", key: "s", url: "https://git.test/team/skills", skill_count: 3,
      last_successful_contact: null, credential_source: null,
      consecutive_failures: 0, last_failure_at: null, retry_after: null,
    },
  ],
  automatic_rounds: {
    enabled: true, interval_secs: 21600, applies_updates: true,
    last_run_at: "2026-12-14T08:00:00Z",
    last_round: { finished_at: "2026-12-14T08:00:00Z", counts: ROUND_COUNTS },
    next_due_at: "2026-12-14T14:00:00Z", repositories_backing_off: 0,
  },
};

const unreachable: OwnerGroup = {
  id: "source_unreachable:team",
  cause: "source_unreachable",
  repository: { key: "team", url: "https://git.test/team/skills" },
  error: "Could not resolve host: git.test",
  since: "2026-12-13T10:00:00Z",
  next_retry_at: "2026-12-14T12:00:00Z",
  actions: ["retry", "point_at_another_source", "keep_local", "pin"],
  skills: [
    { id: "one-id", name: "one", source_type: "git", error: null, hold: null },
    {
      id: "two-id", name: "two", source_type: "git", error: null, hold: null,
      suggested_sources: [{ git_url: "https://git.test/fork/skills.git", subpath: "skills/two", branch: "main" }],
    },
    { id: "three-id", name: "three", source_type: "git", error: null, hold: null },
  ],
};

const held: OwnerGroup = {
  id: "held_overwrites:team",
  cause: "held_overwrites",
  repository: { key: "team", url: "https://git.test/team/skills" },
  error: null,
  since: "2026-12-14T08:00:00Z",
  next_retry_at: null,
  actions: ["retry", "point_at_another_source", "keep_local", "pin"],
  skills: [{
    id: "held-id", name: "held", source_type: "git", error: null,
    hold: { automatic: true, remote_revision: "2222222222222222222222", held_at: "2026-12-14T08:00:00Z" },
  }],
};

const troubled: HealthReport = {
  ...healthy,
  needs_owner: true,
  updates: {
    total: 6,
    needs_owner: 4,
    counts: { ...NO_COUNTS, up_to_date: 1, held_overwrites: 1, source_unreachable: 3, pinned: 1 },
    groups: [held, unreachable],
    pinned_in_source_state: [{ id: "pinned-id", name: "pinned", source_state: "source_unreachable" }],
  },
  backup: {
    ...healthy.backup,
    needs_owner: true, status: "push_failed", last_failed_push: "2026-12-14T09:30:00Z",
    consecutive_push_failures: 2, commits_waiting: 2,
    last_error: "remote: Repository not found.", last_contact_succeeded: false,
  },
  remotes: [
    healthy.remotes[0],
    {
      ...healthy.remotes[1],
      consecutive_failures: 3, last_failure_at: "2026-12-14T09:00:00Z",
      retry_after: "2026-12-14T12:00:00Z",
    },
  ],
  automatic_rounds: { ...healthy.automatic_rounds, repositories_backing_off: 1 },
};

/** Answer each command as `answers` says, else with an empty object. */
function answering(answers: Record<string, unknown>) {
  invoke.mockImplementation(async (command: string) => {
    const answer = answers[command];
    if (answer instanceof Error) throw answer;
    return answer ?? {};
  });
}

function calls(command: string) {
  return invoke.mock.calls.filter(([name]) => name === command).map(([, args]) => args);
}

let node: HTMLDivElement;

async function render(report: HealthReport, more: Record<string, unknown> = {}) {
  answering({ get_health_report: report, ...more });
  node = mount(
    <MemoryRouter initialEntries={["/health"]}>
      <Routes>
        <Route path="/health" element={<Health />} />
        <Route path="/backup" element={<h1>Backup page</h1>} />
      </Routes>
    </MemoryRouter>
  );
  await act(async () => {});
}

function group(id: string): HTMLElement {
  return node.querySelector<HTMLElement>(`[data-group="${id}"]`)!;
}

function button(within: HTMLElement, label: string): HTMLButtonElement {
  const found = [...within.querySelectorAll("button")].find((candidate) => candidate.textContent === label);
  if (!found) throw new Error(`no button ${label} in ${within.textContent}`);
  return found;
}

async function click(target: HTMLElement) {
  await act(async () => target.click());
}

beforeEach(() => vi.clearAllMocks());
afterEach(cleanup);

it("says nothing needs the owner for a healthy library", async () => {
  await render(healthy);
  const text = node.textContent!;
  expect(calls("get_health_report")).toHaveLength(1);
  expect(text).toContain("health.allClear");
  expect(text).not.toContain("health.needsOwner");
  expect(text).toContain("health.updates.nothing");
  expect(text).toContain("health.state.up_to_date 2");
  expect(text).toContain("health.state.pinned 1");
  expect(node.querySelectorAll("[data-group]")).toHaveLength(0);
  expect(text).toContain("health.backup.status.healthy");
});

it("shows several skills from one repository as one group with the cause stated once", async () => {
  await render(troubled);
  expect(node.textContent).toContain("health.needsOwnerGroups(2)");
  const card = group("source_unreachable:team");
  const text = card.textContent!;
  expect(text).toContain("health.state.source_unreachable · health.updates.skillCount(3)");
  expect(text).toContain("health.updates.from(https://git.test/team/skills)");
  expect(node.textContent!.split("Could not resolve host: git.test")).toHaveLength(2);
  expect([...card.querySelectorAll("li")].map((item) => item.querySelector("span")?.textContent))
    .toEqual(["one", "two", "three"]);
  expect(text).toContain("health.updates.suggestion(https://git.test/fork/skills.git)");
  expect(text).toContain("health.updates.retryAt(");
  expect([...card.querySelectorAll("button")].map((action) => action.textContent)).toEqual([
    "health.actions.retry",
    "health.actions.pointAtAnotherSource",
    "health.actions.keepLocal",
    "health.actions.pin",
  ]);

  expect(group("held_overwrites:team").textContent)
    .toContain("health.updates.heldAutomatic(222222222222)");
  expect(node.textContent).toContain("health.updates.pinnedBeside(pinned, health.state.source_unreachable)");
});

it("shows the backup's failure, commits waiting and credential, and opens Backup", async () => {
  await render(troubled);
  const text = node.textContent!;
  expect(text).toContain("health.needsOwnerBackup");
  expect(text).toContain("health.backup.status.push_failed");
  expect(text).toContain("remote: Repository not found.");
  expect(text).toContain("health.backup.waiting2");
  expect(text).toContain("backup.credential.stored_token · backup.credential.failed");

  await click(button(node, "health.actions.openBackup"));
  expect(node.querySelector("h1")?.textContent).toBe("Backup page");
});

it("shows each remote's last contact and backoff, and the automatic rounds", async () => {
  await render(troubled);
  const text = node.textContent!;
  expect(text).toContain("https://git.test/me/backup");
  expect(text).toContain("health.remotes.backup");
  expect(text).toContain("health.remotes.source(3)");
  expect(text).toContain("health.remotes.neverContacted");
  expect(text).toContain("health.remotes.failures(3)");
  expect(text).toContain("health.remotes.waitUntil(");
  expect(text).toContain("health.rounds.every(6) · health.rounds.applying");
  expect(text).toContain("health.rounds.counts.skipped_held1");
  expect(text).toContain("health.rounds.counts.skipped_backoff2");
  expect(text).toContain("health.rounds.backingOff(1)");
});

it("retries every skill of a group and reloads the report", async () => {
  await render(troubled);
  await click(button(group("source_unreachable:team"), "health.actions.retry"));
  expect(calls("update_skill")).toEqual([
    { skillId: "one-id", approvedRemovals: null },
    { skillId: "two-id", approvedRemovals: null },
    { skillId: "three-id", approvedRemovals: null },
  ]);
  expect(toast.success).toHaveBeenCalledWith("health.actions.retried(3)");
  expect(calls("get_health_report")).toHaveLength(2);
  expect(refreshManagedSkills).toHaveBeenCalled();
});

it("pins every skill of a group", async () => {
  await render(troubled);
  await click(button(group("source_unreachable:team"), "health.actions.pin"));
  expect(calls("pin_skill").map((args) => (args as { skillId: string }).skillId))
    .toEqual(["one-id", "two-id", "three-id"]);
  expect(toast.success).toHaveBeenCalledWith("health.actions.pinned(3)");
});

it("keeps the local copies only once the owner confirms", async () => {
  await render(troubled);
  await click(button(group("source_unreachable:team"), "health.actions.keepLocal"));
  expect(calls("keep_skill_as_local")).toHaveLength(0);
  expect(node.textContent).toContain("health.keepLocal.message");

  await click(button(node, "health.keepLocal.confirm"));
  expect(calls("keep_skill_as_local")).toEqual([
    { skillId: "one-id" },
    { skillId: "two-id" },
    { skillId: "three-id" },
  ]);
  expect(toast.success).toHaveBeenCalledWith("health.actions.keptLocal(3)");
  expect(node.textContent).not.toContain("health.keepLocal.message");
});

it("points a skill at another source, starting from its watched upstream", async () => {
  await render(troubled, {
    set_skill_git_source: { skill_id: "two-id", name: "two", clone_url: "https://git.test/fork/skills.git" },
  });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  const form = card.querySelector("form")!;
  const select = form.querySelector("select")!;
  await act(async () => {
    select.value = "two-id";
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  const inputs = [...form.querySelectorAll<HTMLInputElement>("input:not([type=checkbox])")];
  expect(inputs.map((input) => input.value)).toEqual([
    "https://git.test/fork/skills.git",
    "skills/two",
    "main",
  ]);
  await click(form.querySelector<HTMLInputElement>("input[type=checkbox]")!);
  await click(button(form, "health.repoint.submit"));

  expect(calls("set_skill_git_source")).toEqual([{
    skillId: "two-id",
    gitUrl: "https://git.test/fork/skills.git",
    subpath: "skills/two",
    branch: "main",
    replaceLibraryCopy: true,
  }]);
  expect(toast.success).toHaveBeenCalledWith("health.repoint.done(two, https://git.test/fork/skills.git)");
  expect(card.querySelector("form")).toBeNull();
  expect(calls("get_health_report")).toHaveLength(2);
});

it("says why a source could not be changed and keeps the form open", async () => {
  await render(troubled, { set_skill_git_source: new Error("the new source's files differ") });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  const url = card.querySelector<HTMLInputElement>("form input")!;
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
  await act(async () => {
    setter.call(url, "https://git.test/other/skills.git");
    url.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await click(button(card, "health.repoint.submit"));
  expect(calls("set_skill_git_source")).toEqual([{
    skillId: "one-id",
    gitUrl: "https://git.test/other/skills.git",
    subpath: null,
    branch: null,
    replaceLibraryCopy: false,
  }]);
  expect(toast.error).toHaveBeenCalledWith("the new source's files differ");
  expect(card.querySelector("form")).not.toBeNull();
});

it("checks the sources and the backup remote when asked", async () => {
  await render(healthy, { check_health: { ...troubled, checked: true } });
  expect(node.textContent).toContain("health.fromRecord(");
  expect(calls("check_health")).toHaveLength(0);

  await click(button(node, "health.checkNow"));
  expect(calls("check_health")).toHaveLength(1);
  expect(node.textContent).toContain("health.fromCheck(");
  expect(node.textContent).toContain("health.needsOwner");
});
