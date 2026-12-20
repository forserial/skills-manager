// @vitest-environment jsdom
// sm-2eo.7: the Health page renders the report `get_health_report` returns,
// and each action reaches the command it stands for.
import { act } from "react";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { HealthReport, OwnerGroup } from "../lib/healthApi";
import { onOpenSyncInbox } from "../components/sync-inbox/inboxEvents";
import { Health } from "./Health";

const { invoke, toast, refreshManagedSkills, openSkillDetailById } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn() },
  refreshManagedSkills: vi.fn(async () => {}),
  openSkillDetailById: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => ({
  useApp: () => ({ refreshManagedSkills, openSkillDetailById }),
  useOptionalApp: () => ({
    refreshManagedSkills,
    refreshPresets: vi.fn(async () => {}),
    openSkillDetailById,
  }),
}));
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
    unrecorded_checks: [],
  },
  backup: {
    configured: true, needs_owner: false, status: "healthy",
    remote_url: "https://git.test/me/backup.git", branch: "main",
    last_successful_push: "2026-12-14T09:00:00Z", last_failed_push: null,
    consecutive_push_failures: 0, commits_waiting: 0, last_error: null,
    credential_source: "stored_token", last_contact_at: "2026-12-14T09:00:00Z",
    last_contact_succeeded: true, prefer_stored_token: true, fetch_error: null,
    actions: ["open_backup"],
  },
  remotes: [
    {
      scope: "backup", role: "fetch_and_push", key: "b", url: "https://git.test/me/backup", skill_count: 0,
      last_successful_contact: "2026-12-14T09:00:00Z", credential_source: "stored_token",
      consecutive_failures: 0, last_failure_at: null, retry_after: null,
    },
    {
      scope: "source", role: "fetch", key: "s", url: "https://git.test/team/skills", skill_count: 3,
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
  legacy_adoption: null,
};

const unreachable: OwnerGroup = {
  id: "source_unreachable:team",
  cause: "source_unreachable",
  repository: { key: "team", url: "https://git.test/team/skills" },
  error: "Could not resolve host: git.test",
  since: null,
  last_checked_at: "2026-12-13T10:00:00Z",
  next_retry_at: "2026-12-14T12:00:00Z",
  actions: ["retry", "point_at_another_source", "keep_local", "pin"],
  skills: [
    { id: "one-id", name: "one", source_type: "git", hold: null },
    {
      id: "two-id", name: "two", source_type: "git", hold: null,
      suggested_sources: [{
        watch_id: "watch-two", git_url: "https://git.test/fork/skills.git", subpath: "skills/two", branch: "main",
        location_unverified: false, subpath_unverified: false, branch_unverified: false,
      }],
    },
    { id: "three-id", name: "three", source_type: "git", hold: null },
  ],
};

const held: OwnerGroup = {
  id: "held_overwrites:team",
  cause: "held_overwrites",
  repository: { key: "team", url: "https://git.test/team/skills" },
  error: null,
  since: "2026-12-14T08:00:00Z",
  last_checked_at: "2026-12-14T08:00:00Z",
  next_retry_at: null,
  actions: ["retry", "point_at_another_source", "keep_local", "pin"],
  skills: [{
    id: "held-id", name: "held", source_type: "git",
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
    pinned_in_source_state: [{
      id: "pinned-id", name: "pinned", source_state: "source_gone",
      suggested_sources: [{
        watch_id: "watch-pinned", git_url: "https://git.test/fork/pinned.git", subpath: null, branch: null,
        location_unverified: false, subpath_unverified: false, branch_unverified: false,
      }],
    }],
    unrecorded_checks: [{ id: "stale-id", name: "stale", error: "database or disk is full" }],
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

/** The markers of a credential and a query in an address; never shown. */
const MARKED_URL = "https://user:sec_marker@host.test/org/repo.git?tok=q_marker";
const MARKERS = ["sec_marker", "q_marker", "sec_user", "scp_marker"];

/** Answer each command as `answers` says, else with an empty object. An
 *  answer may be a function of the command's arguments. */
function answering(answers: Record<string, unknown>) {
  invoke.mockImplementation(async (command: string, args: unknown) => {
    const given = answers[command];
    const answer = typeof given === "function" ? await given(args) : given;
    if (answer instanceof Error) throw answer;
    return answer ?? {};
  });
}

/** A promise and the function that settles it. */
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((settle) => {
    resolve = settle;
  });
  return { promise, resolve };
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
        <Route path="/my-skills" element={<h1>My Skills page</h1>} />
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

async function choose(select: HTMLSelectElement, value: string) {
  await act(async () => {
    select.value = value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

async function type(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
  await act(async () => {
    setter.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

/** The repoint form's address, folder and branch fields, and its checkbox. */
function repointFields(form: HTMLFormElement) {
  const [url, subpath, branch] = form.querySelectorAll<HTMLInputElement>("input:not([type=checkbox])");
  const replace = form.querySelector<HTMLInputElement>("input[type=checkbox]")!;
  return { url, subpath, branch, replace };
}

/** Everything the page and its toasts said. */
function everythingShown(): string {
  const toasts = [toast.success, toast.warning, toast.error].flatMap((spy) => spy.mock.calls.flat());
  return [node.textContent, ...toasts].join("\n");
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
  expect(node.textContent).toContain("health.updates.pinnedBeside(pinned, health.state.source_gone)");
});

it("dates a failure by its last check and a hold by when it began", async () => {
  await render(troubled);
  const failing = group("source_unreachable:team").textContent!;
  expect(failing).toContain("health.updates.lastChecked(");
  expect(failing).not.toContain("health.updates.heldSince(");
  const holding = group("held_overwrites:team").textContent!;
  expect(holding).toContain("health.updates.heldSince(");
  expect(node.textContent).not.toContain("health.updates.since(");
});

it("tells the owner the old library is still being taken in, and which skills are still in it", async () => {
  await render({
    ...healthy,
    needs_owner: true,
    legacy_adoption: { legacy_root: "C:\\Users\\me\\.agent-skills", skills_left: ["foo", "bar"] },
  });
  const text = node.textContent!;
  expect(text).toContain("health.needsOwnerLegacy");
  expect(text).toContain("health.legacy.title(C:\\Users\\me\\.agent-skills)");
  expect(text).toContain("health.legacy.skillsLeft(2)");
  expect(text).toContain("foo, bar");
});

it("says nothing of the old library once it is all in", async () => {
  await render(healthy);
  expect(node.textContent).not.toContain("health.legacy.");
});

it("shows where a pinned skill could switch to, and the checks that could not be recorded", async () => {
  await render(troubled);
  const text = node.textContent!;
  expect(text).toContain("health.updates.suggestion(https://git.test/fork/pinned.git)");
  expect(text).toContain("health.needsOwnerUnrecorded(1)");
  expect(text).toContain("health.updates.unrecorded(1)");
  expect(text).toContain("stale");
  expect(text).toContain("database or disk is full");
});

it("shows the backup's failure, commits waiting and credential, and opens Backup", async () => {
  await render(troubled);
  const text = node.textContent!;
  expect(text).toContain("health.needsOwnerBackup");
  expect(text).toContain("health.backup.status.push_failed");
  expect(text).toContain("remote: Repository not found.");
  expect(text).toContain("health.backup.waiting2");
  expect(text).toContain("backup.credential.stored_token · backup.credential.failed");
  expect(text).toContain("health.backup.credentialOrderhealth.backup.storedTokenFirst");

  await click(button(node, "health.actions.openBackup"));
  expect(node.querySelector("h1")?.textContent).toBe("Backup page");
});

it("says a backup is not set up only when it has no remote, and claims nothing about it", async () => {
  await render({
    ...healthy,
    backup: {
      ...healthy.backup, configured: false, status: "no_remote", remote_url: null, branch: null,
      last_successful_push: null, credential_source: null, last_contact_at: null,
      last_contact_succeeded: null, commits_waiting: null,
    },
    remotes: [],
  });
  const text = node.textContent!;
  expect(text).toContain("health.backup.notConfigured");
  expect(text).toContain("health.allClearHintNoBackup");
  expect(text).not.toContain("health.allClearHint ");
  expect(text).not.toContain("health.backup.credentialOrder");
});

it("says why a backup whose status cannot be read needs the owner", async () => {
  await render({
    ...troubled,
    backup: {
      ...troubled.backup, status: "unknown", last_failed_push: null, consecutive_push_failures: 0,
      commits_waiting: null, last_error: "Could not read the backup status: database is locked",
      fetch_error: "fatal: could not read from host.test:org/repo.git",
    },
  });
  const text = node.textContent!;
  expect(text).toContain("health.backup.status.unknown");
  expect(text).not.toContain("health.backup.notConfigured");
  expect(text).toContain("Could not read the backup status: database is locked");
  expect(text).toContain("health.backup.fetchFailed");
  expect(text).toContain("fatal: could not read from host.test:org/repo.git");
});

it("lists the backup's fetch and push addresses apart", async () => {
  await render({
    ...healthy,
    remotes: [
      { ...healthy.remotes[0], role: "fetch", key: "f", url: "https://git.test/me/backup" },
      { ...healthy.remotes[0], role: "push", key: "p", url: "https://push.test/me/backup" },
    ],
  });
  const text = node.textContent!;
  expect(text).toContain("health.remotes.backupFetch");
  expect(text).toContain("health.remotes.backupPush");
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

const UPDATED = { content_changed: true, pending_removals: [], removal_approval: null };

it("retries every skill of a group, says which went through, and reloads the report", async () => {
  await render(troubled, {
    update_skill: ({ skillId }: { skillId: string }) => {
      if (skillId === "two-id") {
        return { ...UPDATED, pending_removals: [{ location: "library", path: "old.md" }], removal_approval: "t" };
      }
      if (skillId === "three-id") return new Error("no route to host");
      return UPDATED;
    },
  });
  await click(button(group("source_unreachable:team"), "health.actions.retry"));
  expect(calls("update_skill")).toEqual([
    { skillId: "one-id", approvedRemovals: null },
    { skillId: "two-id", approvedRemovals: null },
    { skillId: "three-id", approvedRemovals: null },
  ]);
  expect(toast.success).toHaveBeenCalledWith("health.actions.retried(1)");
  expect(toast.warning).toHaveBeenCalledWith("health.actions.stillHeld(1)");
  expect(toast.error).toHaveBeenCalledWith("health.actions.failed(three, no route to host)");
  expect(calls("get_health_report")).toHaveLength(2);
  expect(refreshManagedSkills).toHaveBeenCalled();
});

it("retries a local skill whose source folder is missing by importing it again", async () => {
  const missing: OwnerGroup = {
    id: "failed:local:0123456789ab",
    cause: "failed",
    repository: null,
    error: "The source folder is missing: C:/skills/mine",
    since: null,
    last_checked_at: "2026-12-14T08:00:00Z",
    next_retry_at: null,
    actions: ["retry", "point_at_another_source"],
    skills: [
      { id: "local-id", name: "mine", source_type: "local", hold: null },
      { id: "import-id", name: "imported", source_type: "import", hold: null },
    ],
  };
  await render(
    { ...troubled, updates: { ...troubled.updates, groups: [missing] } },
    { reimport_local_skill: { pending_removals: [], removal_approval: null } },
  );
  await click(button(group(missing.id), "health.actions.retry"));
  expect(calls("reimport_local_skill")).toEqual([
    { skillId: "local-id", approvedRemovals: null },
    { skillId: "import-id", approvedRemovals: null },
  ]);
  expect(calls("update_skill")).toHaveLength(0);
  expect(toast.success).toHaveBeenCalledWith("health.actions.retried(2)");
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

it("points a skill at its watched upstream by the watch, and shows only the scrubbed address", async () => {
  await render(troubled, {
    set_skill_git_source: { skill_id: "two-id", name: "two", clone_url: "https://host.test/org/repo.git" },
  });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  const form = card.querySelector("form")!;
  await choose(form.querySelector("select")!, "two-id");
  const fields = repointFields(form);
  expect([fields.url.value, fields.subpath.value, fields.branch.value]).toEqual([
    "https://git.test/fork/skills.git",
    "skills/two",
    "main",
  ]);
  await click(fields.replace);
  await click(button(form, "health.repoint.submit"));

  expect(calls("set_skill_git_source")).toEqual([{
    skillId: "two-id",
    gitUrl: "https://git.test/fork/skills.git",
    watchId: "watch-two",
    originWatchId: "watch-two",
    subpath: "skills/two",
    branch: "main",
    subpathGiven: false,
    branchGiven: false,
    locationConfirmed: false,
    replaceLibraryCopy: true,
  }]);
  expect(toast.success).toHaveBeenCalledWith("health.repoint.done(two, https://host.test/org/repo.git)");
  expect(card.querySelector("form")).toBeNull();
  expect(calls("get_health_report")).toHaveLength(2);
  expect(refreshManagedSkills).toHaveBeenCalled();
});

it("points a skill at an address typed instead of the suggestion, and never shows its secrets", async () => {
  await render(troubled, {
    set_skill_git_source: { skill_id: "two-id", name: "two", clone_url: "https://host.test/org/repo.git" },
  });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  const form = card.querySelector("form")!;
  await choose(form.querySelector("select")!, "two-id");
  await type(repointFields(form).url, MARKED_URL);
  await click(button(form, "health.repoint.submit"));

  expect(calls("set_skill_git_source")).toEqual([{
    skillId: "two-id",
    gitUrl: MARKED_URL,
    watchId: null,
    originWatchId: "watch-two",
    subpath: "skills/two",
    branch: "main",
    subpathGiven: false,
    branchGiven: false,
    locationConfirmed: false,
    replaceLibraryCopy: false,
  }]);
  const shown = everythingShown();
  for (const marker of MARKERS) expect(shown).not.toContain(marker);
});

/** `troubled`, with skill two's suggestion on branch `release#2`, folder `skills/theme#2`. */
function troubledWithAHashInTheWatch(): HealthReport {
  const skills = unreachable.skills.map((skill) =>
    skill.id === "two-id"
      ? {
          ...skill,
          suggested_sources: [{
            watch_id: "watch-hash", git_url: "https://git.test/fork/skills.git",
            subpath: "skills/theme#2", branch: "release#2",
            location_unverified: false, subpath_unverified: false, branch_unverified: false,
          }],
        }
      : skill
  );
  return { ...troubled, updates: { ...troubled.updates, groups: [held, { ...unreachable, skills }] } };
}

it("keeps the watch when its folder or branch is edited, and sends the edits with it", async () => {
  await render(troubledWithAHashInTheWatch(), {
    set_skill_git_source: { skill_id: "two-id", name: "two", clone_url: "https://git.test/fork/skills.git" },
  });
  const card = group("source_unreachable:team");
  const submitted = async (edit: (fields: ReturnType<typeof repointFields>) => Promise<void>) => {
    await click(button(card, "health.actions.pointAtAnotherSource"));
    const form = card.querySelector("form")!;
    await choose(form.querySelector("select")!, "two-id");
    await edit(repointFields(form));
    await click(button(form, "health.repoint.submit"));
    const [call] = calls("set_skill_git_source").slice(-1) as {
      watchId: string | null; subpath: string; branch: string; subpathGiven: boolean; branchGiven: boolean;
    }[];
    return [call.watchId, call.subpath, call.branch, call.subpathGiven, call.branchGiven];
  };

  expect(await submitted(async () => {})).toEqual(["watch-hash", "skills/theme#2", "release#2", false, false]);
  expect(await submitted((fields) => type(fields.subpath, "skills/theme")))
    .toEqual(["watch-hash", "skills/theme", "release#2", true, false]);
  expect(await submitted((fields) => type(fields.branch, "release")))
    .toEqual(["watch-hash", "skills/theme#2", "release", false, true]);
  expect(await submitted((fields) => type(fields.url, "https://git.test/other/skills.git")))
    .toEqual([null, "skills/theme#2", "release#2", false, false]);
});

it("asks the owner to confirm an older watch's folder and branch before pointing at it", async () => {
  const report = troubledWithAHashInTheWatch();
  const skills = report.updates.groups[1].skills.map((skill) =>
    skill.id === "two-id"
      ? {
          ...skill,
          suggested_sources: [{
            watch_id: "watch-old", git_url: "https://git.test/fork/skills.git",
            subpath: "skills/theme", branch: "release",
            location_unverified: true, subpath_unverified: true, branch_unverified: true,
          }],
        }
      : skill
  );
  await render(
    { ...report, updates: { ...report.updates, groups: [held, { ...unreachable, skills }] } },
    { set_skill_git_source: { skill_id: "two-id", name: "two", clone_url: "https://git.test/fork/skills.git" } }
  );
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  const form = card.querySelector("form")!;
  await choose(form.querySelector("select")!, "two-id");
  const submit = button(form, "health.repoint.submit");
  expect(submit.disabled).toBe(true);

  const confirm = [...form.querySelectorAll("label")]
    .find((label) => label.textContent?.includes("health.repoint.confirmLocation"))!
    .querySelector("input")!;
  await click(confirm);
  await click(submit);

  expect(calls("set_skill_git_source")).toEqual([{
    skillId: "two-id",
    gitUrl: "https://git.test/fork/skills.git",
    watchId: "watch-old",
    originWatchId: "watch-old",
    subpath: "skills/theme",
    branch: "release",
    subpathGiven: false,
    branchGiven: false,
    locationConfirmed: true,
    replaceLibraryCopy: false,
  }]);
});

/** `troubled`, with skill two's suggestion an older watch whose folder may
 *  have lost part of its name and whose branch did not. */
function troubledWithAnOlderFolder(): HealthReport {
  const report = troubledWithAHashInTheWatch();
  const skills = report.updates.groups[1].skills.map((skill) =>
    skill.id === "two-id"
      ? {
          ...skill,
          suggested_sources: [{
            watch_id: "watch-old", git_url: "https://git.test/fork/skills.git",
            subpath: "skills/theme", branch: "release",
            location_unverified: true, subpath_unverified: true, branch_unverified: false,
          }],
        }
      : skill
  );
  return { ...report, updates: { ...report.updates, groups: [held, { ...unreachable, skills }] } };
}

it("asks about an older watch's folder until it is confirmed or edited, whatever else is edited", async () => {
  await render(troubledWithAnOlderFolder(), {
    set_skill_git_source: { skill_id: "two-id", name: "two", clone_url: "https://git.test/fork/skills.git" },
  });
  const card = group("source_unreachable:team");
  const open = async () => {
    await click(button(card, "health.actions.pointAtAnotherSource"));
    const form = card.querySelector("form")!;
    await choose(form.querySelector("select")!, "two-id");
    return form;
  };
  const confirmation = (form: HTMLFormElement) =>
    [...form.querySelectorAll("label")]
      .find((label) => label.textContent?.includes("health.repoint.confirmLocation"))
      ?.querySelector("input") ?? null;

  let form = await open();
  await type(repointFields(form).branch, "newbranch");
  expect(confirmation(form)?.checked).toBe(false);
  expect(button(form, "health.repoint.submit").disabled).toBe(true);
  await click(confirmation(form)!);
  await click(button(form, "health.repoint.submit"));

  form = await open();
  await type(repointFields(form).branch, "newbranch");
  await type(repointFields(form).subpath, "skills/theme-2");
  expect(confirmation(form)).toBeNull();
  await click(button(form, "health.repoint.submit"));

  const sent = {
    skillId: "two-id", gitUrl: "https://git.test/fork/skills.git", watchId: "watch-old", originWatchId: "watch-old",
    replaceLibraryCopy: false,
  };
  expect(calls("set_skill_git_source")).toEqual([
    { ...sent, subpath: "skills/theme", branch: "newbranch", subpathGiven: false, branchGiven: true, locationConfirmed: true },
    { ...sent, subpath: "skills/theme-2", branch: "newbranch", subpathGiven: true, branchGiven: true, locationConfirmed: false },
  ]);
});

it("keeps an older watch's folder unsure when only the address is edited, and the watch while the address is the same", async () => {
  await render(troubledWithAnOlderFolder(), {
    set_skill_git_source: { skill_id: "two-id", name: "two", clone_url: "https://git.test/fork/skills.git" },
  });
  const card = group("source_unreachable:team");
  const open = async () => {
    await click(button(card, "health.actions.pointAtAnotherSource"));
    const form = card.querySelector("form")!;
    await choose(form.querySelector("select")!, "two-id");
    return form;
  };
  const confirmation = (form: HTMLFormElement) =>
    [...form.querySelectorAll("label")]
      .find((label) => label.textContent?.includes("health.repoint.confirmLocation"))
      ?.querySelector("input") ?? null;
  const addressed = async (url: string) => {
    const form = await open();
    await type(repointFields(form).url, url);
    expect(button(form, "health.repoint.submit").disabled).toBe(true);
    await click(confirmation(form)!);
    await click(button(form, "health.repoint.submit"));
  };

  await addressed("https://git.test/fork/skills.git ");
  await addressed("https://git.test/other/skills.git");

  const sent = {
    skillId: "two-id", subpath: "skills/theme", branch: "release", originWatchId: "watch-old",
    subpathGiven: false, branchGiven: false, locationConfirmed: true, replaceLibraryCopy: false,
  };
  expect(calls("set_skill_git_source")).toEqual([
    { ...sent, gitUrl: "https://git.test/fork/skills.git", watchId: "watch-old" },
    { ...sent, gitUrl: "https://git.test/other/skills.git", watchId: null },
  ]);
});

it("starts the form over for each skill chosen", async () => {
  await render(troubled, { set_skill_git_source: new Error("the new source's files differ") });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  const form = card.querySelector("form")!;
  const select = form.querySelector("select")!;
  await choose(select, "two-id");
  await click(repointFields(form).replace);
  await click(button(form, "health.repoint.submit"));
  expect(form.textContent).toContain("the new source's files differ");

  await choose(select, "three-id");
  const fields = repointFields(form);
  expect([fields.url.value, fields.subpath.value, fields.branch.value]).toEqual(["", "", ""]);
  expect(fields.replace.checked).toBe(false);
  expect(form.textContent).not.toContain("the new source's files differ");

  await type(fields.url, "https://git.test/other/skills.git");
  await click(button(form, "health.repoint.submit"));
  expect(calls("set_skill_git_source").at(-1)).toEqual({
    skillId: "three-id",
    gitUrl: "https://git.test/other/skills.git",
    watchId: null,
    originWatchId: null,
    subpath: null,
    branch: null,
    subpathGiven: false,
    branchGiven: false,
    locationConfirmed: false,
    replaceLibraryCopy: false,
  });
});

it("keeps pointing at the skill it started with, and holds the group's actions meanwhile", async () => {
  const pointing = deferred<unknown>();
  await render(troubled, { set_skill_git_source: () => pointing.promise });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  const form = card.querySelector("form")!;
  const select = form.querySelector("select")!;
  await choose(select, "two-id");
  await click(button(form, "health.repoint.submit"));

  expect(select.disabled).toBe(true);
  for (const action of ["health.actions.retry", "health.actions.keepLocal", "health.actions.pin"]) {
    expect(button(card, action).disabled).toBe(true);
  }
  await act(async () => pointing.resolve({ skill_id: "two-id", name: "two", clone_url: "https://git.test/fork/skills.git" }));
  expect(calls("set_skill_git_source")).toHaveLength(1);
  expect(toast.success).toHaveBeenCalledWith("health.repoint.done(two, https://git.test/fork/skills.git)");
  expect(button(card, "health.actions.retry").disabled).toBe(false);
});

it("says why a source could not be changed, keeps the form open, and reloads the report", async () => {
  await render(troubled, { set_skill_git_source: new Error("the new source's files differ") });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  const form = card.querySelector("form")!;
  await type(repointFields(form).url, "https://git.test/other/skills.git");
  await click(button(card, "health.repoint.submit"));
  expect(calls("set_skill_git_source")).toEqual([{
    skillId: "one-id",
    gitUrl: "https://git.test/other/skills.git",
    watchId: null,
    originWatchId: null,
    subpath: null,
    branch: null,
    subpathGiven: false,
    branchGiven: false,
    locationConfirmed: false,
    replaceLibraryCopy: false,
  }]);
  expect(group("source_unreachable:team").querySelector("form")?.textContent)
    .toContain("the new source's files differ");
  expect(calls("get_health_report")).toHaveLength(2);
});

it("checks the sources and the backup remote when asked", async () => {
  await render(healthy, { check_health: { ...troubled, checked: true } });
  expect(node.textContent).toContain("health.fromRecord(");
  expect(calls("check_health")).toHaveLength(0);

  await click(button(node, "health.checkNow"));
  expect(calls("check_health")).toHaveLength(1);
  expect(node.textContent).toContain("health.fromCheck(");
  expect(node.textContent).toContain("health.needsOwner");
  expect(refreshManagedSkills).toHaveBeenCalled();
});

it("shows the newest report when an older one answers late", async () => {
  const firstLoad = deferred<HealthReport>();
  await render(healthy, {
    get_health_report: () => firstLoad.promise,
    check_health: { ...troubled, checked: true },
  });
  await click(button(node, "health.checkNow"));
  expect(node.textContent).toContain("health.fromCheck(");

  await act(async () => firstLoad.resolve(healthy));
  expect(node.textContent).toContain("health.fromCheck(");
  expect(node.textContent).not.toContain("health.allClear");
});

/** `troubled`, with the unreachable group listing only the skills named. */
function troubledWith(...skillIds: string[]): HealthReport {
  const skills = unreachable.skills.filter((skill) => skillIds.includes(skill.id));
  return {
    ...troubled,
    updates: { ...troubled.updates, groups: [held, { ...unreachable, skills }] },
  };
}

/** Answer `get_health_report` with each report in turn, the last one after. */
function reportsInTurn(...reports: HealthReport[]) {
  let answered = 0;
  return () => reports[Math.min(answered++, reports.length - 1)];
}

it("never brings back a replacement the owner allowed once the chosen skill leaves and returns", async () => {
  await render(troubled, {
    get_health_report: reportsInTurn(troubled, troubledWith("one-id", "three-id"), troubled),
  });
  const card = () => group("source_unreachable:team");
  await click(button(card(), "health.actions.pointAtAnotherSource"));
  await choose(card().querySelector("select")!, "two-id");
  await click(repointFields(card().querySelector("form")!).replace);
  expect(repointFields(card().querySelector("form")!).replace.checked).toBe(true);

  await click(button(node, "settings.refresh"));
  await click(button(node, "settings.refresh"));

  const form = card().querySelector("form")!;
  const fields = repointFields(form);
  expect(form.querySelector("select")!.value).toBe("one-id");
  expect(fields.replace.checked).toBe(false);
  expect([fields.url.value, fields.subpath.value, fields.branch.value]).toEqual(["", "", ""]);
});

it("holds the group's actions until the report has reloaded after a repoint", async () => {
  const reload = deferred<HealthReport>();
  let loads = 0;
  await render(troubled, {
    get_health_report: () => (++loads === 1 ? troubled : reload.promise),
    set_skill_git_source: { skill_id: "two-id", name: "two", clone_url: "https://git.test/fork/skills.git" },
  });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  await choose(card.querySelector("select")!, "two-id");
  await click(button(card, "health.repoint.submit"));

  expect(toast.success).toHaveBeenCalled();
  expect(button(card, "health.actions.retry").disabled).toBe(true);
  await act(async () => reload.resolve(troubled));
  expect(button(group("source_unreachable:team"), "health.actions.retry").disabled).toBe(false);
});

it("holds the group actions while a check runs, and the check while an action runs", async () => {
  const checking = deferred<HealthReport>();
  const pinning = deferred<unknown>();
  await render(troubled, {
    check_health: () => checking.promise,
    pin_skill: () => pinning.promise,
  });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  await type(repointFields(card.querySelector("form")!).url, "https://git.test/other/skills.git");

  await click(button(node, "health.checkNow"));
  for (const action of ["health.actions.retry", "health.actions.keepLocal", "health.actions.pin"]) {
    expect(button(card, action).disabled).toBe(true);
  }
  expect(button(card, "health.repoint.submit").disabled).toBe(true);
  await act(async () => checking.resolve({ ...troubled, checked: true }));
  expect(node.textContent).toContain("health.fromCheck(");

  const after = group("source_unreachable:team");
  await click(button(after, "health.actions.pin"));
  expect(button(node, "health.checkNow").disabled).toBe(true);
  expect(button(node, "settings.refresh").disabled).toBe(true);
  await act(async () => pinning.resolve(null));
  expect(button(node, "health.checkNow").disabled).toBe(false);
  expect(button(node, "settings.refresh").disabled).toBe(false);
});

it("keeps the local copies of no skill confirmed while a check runs, and shows what the check found", async () => {
  const checking = deferred<HealthReport>();
  await render(troubled, { check_health: () => checking.promise });
  await click(button(group("source_unreachable:team"), "health.actions.keepLocal"));

  await click(button(node, "health.checkNow"));
  await click(button(node, "health.keepLocal.confirm"));
  await act(async () => checking.resolve({ ...troubled, checked: true }));

  expect(calls("keep_skill_as_local")).toHaveLength(0);
  expect(node.textContent).toContain("health.fromCheck(");
});

it("names the skill a repoint failed for even when the reload takes its group away", async () => {
  await render(troubled, {
    get_health_report: reportsInTurn(troubled, healthy),
    set_skill_git_source: new Error("the source changed, but copying it failed"),
  });
  const card = group("source_unreachable:team");
  await click(button(card, "health.actions.pointAtAnotherSource"));
  await choose(card.querySelector("select")!, "two-id");
  await click(button(card, "health.repoint.submit"));

  expect(node.querySelector("[data-group]")).toBeNull();
  expect(toast.error).toHaveBeenCalledWith(
    "health.actions.failed(two, the source changed, but copying it failed)"
  );
});

it("never says a retry went through while the source is still unreachable", async () => {
  await render(troubled, {
    update_skill: { ...UPDATED, content_changed: false, skill: { update_status: "source_unreachable" } },
  });
  await click(button(group("source_unreachable:team"), "health.actions.retry"));
  expect(calls("update_skill")).toHaveLength(3);
  expect(toast.success).not.toHaveBeenCalled();
  expect(toast.warning).toHaveBeenCalledWith("health.actions.stillFailing(3)");
});

it("never says no skill needs the owner while a check could not be recorded", async () => {
  await render({
    ...troubled,
    updates: { ...troubled.updates, groups: [], pinned_in_source_state: [] },
  });
  expect(node.textContent).toContain("health.updates.unrecorded(1)");
  expect(node.textContent).not.toContain("health.updates.nothing");
});

it("renders an informational Review Queue card separately from error cards for local edits and inbox items", async () => {
  const onInboxOpen = vi.fn();
  const unsub = onOpenSyncInbox(onInboxOpen);

  await render({
    ...healthy,
    needs_owner: false,
    local_edits: {
      uncheckpointed_local_skills: [
        {
          id: "local-1",
          name: "smart-home-stack",
          source_type: "local",
          changed_file_count: 2,
          unannotated_file_count: 2,
          changed_files: ["SKILL.md", "notes.md"],
        },
      ],
      unannotated_git_skills: [
        {
          id: "git-1",
          name: "karakeep-review-queue",
          source_type: "git",
          changed_file_count: 8,
          unannotated_file_count: 5,
          changed_files: ["SKILL.md"],
        },
      ],
      unseeded_local_count: 0,
      inbox_pending_count: 4,
    },
  });

  // Still healthy / all clear — Review Queue is strictly informational, never red error!
  expect(node.textContent).toContain("health.allClear");
  expect(node.textContent).not.toContain("health.needsOwner");

  const card = node.querySelector<HTMLElement>('[data-testid="health-review-queue-card"]')!;
  expect(card).not.toBeNull();
  expect(card.className).not.toContain("red-");
  expect(card.textContent).toContain("smart-home-stack");
  expect(card.textContent).toContain("karakeep-review-queue");
  expect(card.textContent).toContain("health.reviewQueue.reviewInbox");

  // Review Inbox button triggers Sync Inbox drawer
  const inboxBtn = [...card.querySelectorAll("button")].find((btn) =>
    btn.textContent?.includes("health.reviewQueue.reviewInbox")
  )!;
  await click(inboxBtn);
  expect(onInboxOpen).toHaveBeenCalledWith({ targetId: null });

  // Clicking a skill opens its detail view in My Skills
  const skillBtn = [...card.querySelectorAll("button")].find((btn) =>
    btn.textContent?.includes("smart-home-stack")
  )!;
  await click(skillBtn);
  expect(openSkillDetailById).toHaveBeenCalledWith("local-1");
  expect(node.querySelector("h1")?.textContent).toBe("My Skills page");

  unsub();
});

it("renders Deployment Integrity & Identity card with foreign_replaced, broken_links, missing_deployments, identity collisions, and Reconcile Pointers", async () => {
  const integrityReport: HealthReport = {
    ...healthy,
    deployment_integrity: {
      foreign_replaced_count: 1,
      foreign_replaced: [
        {
          deployment_id: "dep-orca-1",
          skill_id: "skill-orca",
          skill_name: "orca-cli",
          target_id: "global:claude_code",
          target_label: "Claude Code",
          target_path: "/home/.claude/skills/orca-cli",
          actual_link_target: "/home/.agents/skills/orca-cli",
          owner_hint: "orca",
        },
      ],
      missing_deployment_count: 1,
      missing_deployments: [
        {
          deployment_id: "dep-missing-1",
          skill_id: "skill-missing",
          skill_name: "missing-skill",
          target_id: "shared:user_agents",
          target_label: "Shared (~/.agents/skills)",
          target_path: "/home/.agents/skills/missing-skill",
        },
      ],
      broken_link_count: 2,
      broken_links: [
        {
          entry_id: "entry-broken-1",
          deployment_id: null,
          skill_id: null,
          skill_name: null,
          source_kind: "unmanaged_entry",
          target_id: "global:codex",
          target_label: "Codex",
          relative_path: "stale-link",
          path: "/home/.codex/skills/stale-link",
          link_target: "/deleted/stale-link",
        },
        {
          entry_id: null,
          deployment_id: "dep-broken-tracked",
          skill_id: "skill-tracked",
          skill_name: "tracked-dangling",
          source_kind: "tracked_deployment",
          target_id: "global:claude_code",
          target_label: "Claude Code",
          relative_path: "tracked-dangling",
          path: "/home/.claude/skills/tracked-dangling",
          link_target: "/deleted/tracked-dangling",
        },
      ],
      identity_collision_count: 1,
      slug_mismatch_count: 1,
      identity_report: {
        total_skills_scanned: 10,
        duplicate_frontmatter_groups: [
          {
            frontmatter_name: "handoff",
            normalized_key: "handoff",
            members: [
              {
                skill_id: "sk-handoff-1",
                name: "handoff",
                folder_slug: "handoff",
                frontmatter_name: "handoff",
                central_path: "/lib/handoff",
                active_deployment_count: 2,
              },
              {
                skill_id: "sk-handoff-2",
                name: "handoff",
                folder_slug: "handoff-2",
                frontmatter_name: "handoff",
                central_path: "/lib/handoff-2",
                active_deployment_count: 1,
              },
            ],
          },
        ],
        slug_name_mismatches: [
          {
            skill_id: "sk-handoff-2",
            name: "handoff",
            folder_slug: "handoff-2",
            frontmatter_name: "handoff",
            central_path: "/lib/handoff-2",
            collides_with_skill_ids: ["sk-handoff-1"],
          },
        ],
      },
      hindsight_diverged_count: 1,
      inspection_incomplete: true,
      inspection_warnings: ["Skipped target WSL: wsl_distro_stopped:ubuntu"],
    },
  };

  await render(integrityReport, {
    reconcile_global_deployment_pointers: {
      dry_run: false,
      targets_checked: 3,
      deployments_checked: 10,
      updated_count: 1,
      ok_count: 8,
      foreign_replaced_count: 1,
      missing_count: 1,
      broken_link_count: 0,
      skipped_targets: [],
      items: [],
    },
    forget_deployment_db_only: {},
    remove_broken_link_entry: {
      ok: true,
      dry_run: false,
      entry_id: "entry-broken-1",
      target_id: "global:codex",
      target_display_name: "Codex",
      relative_path: "stale-link",
      path: "/home/.codex/skills/stale-link",
      removed_from_disk: true,
      db_entry_removed: true,
    },
    deploy_skill_to_target: {
      ok: true,
      dry_run: false,
      changed: true,
      skill_id: "skill-missing",
      skill_name: "missing-skill",
      target_id: "shared:user_agents",
      target_display_name: "Shared (~/.agents/skills)",
      target_kind: "shared_dir",
      relative_path: "missing-skill",
      target_path: "/home/.agents/skills/missing-skill",
      mode: "symlink",
      identity_warnings: [],
    },
    undeploy_skill_from_target: {
      ok: true,
      dry_run: false,
      changed: true,
      removed_from_disk: false,
      removed_db_record: true,
      skill_id: "skill-missing",
      skill_name: "missing-skill",
      target_id: "shared:user_agents",
      target_display_name: "Shared (~/.agents/skills)",
      target_kind: "shared_dir",
    },
  });

  const card = node.querySelector<HTMLElement>('[data-testid="health-deployment-integrity-card"]')!;
  expect(card).not.toBeNull();
  expect(card.textContent).toContain("wsl_distro_stopped:ubuntu");
  expect(card.querySelector('[data-testid="integrity-hindsight-diverged"]')).not.toBeNull();

  // Foreign-replaced row: primary Forget Record (DB-only), NO overwrite Re-link button
  const foreignRow = card.querySelector<HTMLElement>('[data-testid="integrity-foreign-dep-orca-1"]')!;
  expect(foreignRow.textContent).toContain("orca-cli");
  expect(foreignRow.textContent).toContain("Orca");
  expect(foreignRow.textContent).not.toContain("Re-link");
  await click(
    [...foreignRow.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("health.deploymentIntegrity.forgetRecord")
    )!
  );
  expect(calls("forget_deployment_db_only")).toEqual([
    { deploymentId: "dep-orca-1", markExternalOwned: true, requireMissingOnDisk: false },
  ]);

  // Broken links: unmanaged entry calls remove_broken_link_entry; tracked deployment calls forget_deployment_db_only
  const unmanagedBroken = card.querySelector<HTMLElement>('[data-testid="integrity-broken-entry-broken-1"]')!;
  expect(unmanagedBroken.textContent).toContain("health.deploymentIntegrity.unmanagedEntryBadge");
  await click(
    [...unmanagedBroken.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("health.deploymentIntegrity.removeBrokenLink")
    )!
  );
  expect(calls("remove_broken_link_entry")).toEqual([
    { entryId: "entry-broken-1", dryRun: false },
  ]);

  const trackedBroken = card.querySelector<HTMLElement>('[data-testid="integrity-broken-dep-broken-tracked"]')!;
  expect(trackedBroken.textContent).toContain("health.deploymentIntegrity.trackedDeploymentBadge");
  await click(
    [...trackedBroken.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("health.deploymentIntegrity.forgetRecord")
    )!
  );
  expect(calls("forget_deployment_db_only")).toContainEqual({
    deploymentId: "dep-broken-tracked",
    markExternalOwned: true,
    requireMissingOnDisk: false,
  });

  // Missing deployment: Re-deploy & Remove Record (must use exact-ID DB-only forget, never undeploy)
  const missingRow = card.querySelector<HTMLElement>('[data-testid="integrity-missing-dep-missing-1"]')!;
  await click(
    [...missingRow.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("health.deploymentIntegrity.redeploy")
    )!
  );
  expect(calls("deploy_skill_to_target")).toEqual([
    {
      skillId: "skill-missing",
      targetId: "shared:user_agents",
      modeOverride: null,
      categoryRelDir: null,
      forceOverwriteDiverged: false,
      dryRun: false,
    },
  ]);

  await click(
    [...missingRow.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("health.deploymentIntegrity.removeRecord")
    )!
  );
  expect(calls("undeploy_skill_from_target")).toHaveLength(0);
  expect(calls("forget_deployment_db_only")).toContainEqual({
    deploymentId: "dep-missing-1",
    markExternalOwned: false,
    requireMissingOnDisk: true,
  });

  // Reconcile Pointers button
  await click(card.querySelector<HTMLButtonElement>('[data-testid="health-reconcile-pointers-btn"]')!);
  expect(calls("reconcile_global_deployment_pointers")).toEqual([
    { targetId: null, dryRun: false },
  ]);

  // Identity collision group & slug mismatch link opens skill detail
  const collisionGroup = card.querySelector<HTMLElement>('[data-testid="identity-collision-group-handoff"]')!;
  expect(collisionGroup.textContent).toContain("handoff-2");
  await click(card.querySelector<HTMLButtonElement>('[data-testid="identity-slug-mismatch-sk-handoff-2"]')!);
  expect(openSkillDetailById).toHaveBeenCalledWith("sk-handoff-2");
});

it("refreshes Health and ManagedSkills without touching disk when missing-record removal conflicts with a restored placement (CODEX-W8-W3-1)", async () => {
  const missingReport: HealthReport = {
    ...healthy,
    deployment_integrity: {
      foreign_replaced_count: 0,
      foreign_replaced: [],
      missing_deployment_count: 1,
      missing_deployments: [
        {
          deployment_id: "dep-restored-1",
          skill_id: "skill-restored",
          skill_name: "restored-skill",
          target_id: "shared:user_agents",
          target_label: "Shared (~/.agents/skills)",
          target_path: "/home/.agents/skills/restored-skill",
        },
      ],
      broken_link_count: 0,
      broken_links: [],
      identity_collision_count: 0,
      slug_mismatch_count: 0,
      identity_report: {
        total_skills_scanned: 1,
        duplicate_frontmatter_groups: [],
        slug_name_mismatches: [],
      },
      hindsight_diverged_count: 0,
    },
  };

  const restoredReport: HealthReport = {
    ...healthy,
    deployment_integrity: {
      ...missingReport.deployment_integrity!,
      missing_deployment_count: 0,
      missing_deployments: [],
    },
  };

  await render(missingReport, {
    get_health_report: reportsInTurn(missingReport, restoredReport),
    forget_deployment_db_only: new Error("Placement returned on disk since inspection"),
  });

  const missingRow = node.querySelector<HTMLElement>('[data-testid="integrity-missing-dep-restored-1"]')!;
  await click(
    [...missingRow.querySelectorAll("button")].find((b) =>
      b.textContent?.includes("health.deploymentIntegrity.removeRecord")
    )!
  );

  expect(calls("undeploy_skill_from_target")).toHaveLength(0);
  expect(calls("forget_deployment_db_only")).toEqual([
    {
      deploymentId: "dep-restored-1",
      markExternalOwned: false,
      requireMissingOnDisk: true,
    },
  ]);
  expect(toast.warning).toHaveBeenCalledWith("Placement returned on disk since inspection");
  expect(calls("get_health_report")).toHaveLength(2);
  expect(refreshManagedSkills).toHaveBeenCalledTimes(1);
  expect(node.querySelector('[data-testid="integrity-missing-dep-restored-1"]')).toBeNull();
});

it("enforces relink eligibility on foreign_replaced and broken_links, blocks protected broken-link cleanup, and warns on partial pointer reconciliation (CODEX-W8-W3-7, 14, 19)", async () => {
  const report: HealthReport = {
    ...healthy,
    deployment_integrity: {
      foreign_replaced_count: 2,
      foreign_replaced: [
        {
          deployment_id: "dep-foreign-link",
          skill_id: "skill-link",
          skill_name: "foreign-link-skill",
          target_id: "global:claude_code",
          target_label: "Claude Code",
          target_path: "/home/.claude/skills/foreign-link-skill",
          actual_link_target: "/other/place/foreign-link-skill",
          owner_hint: "dev_override",
          can_relink: true,
        },
        {
          deployment_id: "dep-foreign-dir",
          skill_id: "skill-dir",
          skill_name: "foreign-dir-skill",
          target_id: "global:claude_code",
          target_label: "Claude Code",
          target_path: "/home/.claude/skills/foreign-dir-skill",
          actual_link_target: null,
          owner_hint: "third_party",
          can_relink: false,
          relink_blocked_reason: "Slot is occupied by a real directory; move it aside manually.",
        },
      ],
      missing_deployment_count: 0,
      missing_deployments: [],
      broken_link_count: 3,
      broken_links: [
        {
          entry_id: "entry-eligible",
          deployment_id: null,
          skill_id: null,
          skill_name: null,
          source_kind: "unmanaged_entry",
          target_id: "global:hermes",
          target_label: "Hermes",
          relative_path: "dangling-unmanaged",
          path: "/home/.hermes/skills/dangling-unmanaged",
          link_target: "/missing/unmanaged",
          can_remove: true,
        },
        {
          entry_id: "entry-protected",
          deployment_id: null,
          skill_id: null,
          skill_name: null,
          source_kind: "unmanaged_entry",
          target_id: "global:hermes",
          target_label: "Hermes",
          relative_path: "bundled-dangling",
          path: "/home/.hermes/skills/bundled-dangling",
          link_target: "/missing/bundled",
          can_remove: false,
          blocked_reason: "Protected by Hermes .bundled_manifest",
        },
        {
          entry_id: null,
          deployment_id: "dep-tracked-broken",
          skill_id: "skill-tracked-broken",
          skill_name: "tracked-broken",
          source_kind: "tracked_deployment",
          target_id: "global:codex",
          target_label: "Codex",
          relative_path: "tracked-broken",
          path: "/home/.codex/skills/tracked-broken",
          link_target: "/missing/tracked",
          can_relink: true,
          can_remove: false,
        },
      ],
      identity_collision_count: 0,
      slug_mismatch_count: 0,
      identity_report: {
        total_skills_scanned: 3,
        duplicate_frontmatter_groups: [],
        slug_name_mismatches: [],
      },
      hindsight_diverged_count: 0,
    },
  };

  await render(report, {
    relink_tracked_deployment: {
      ok: true,
      dry_run: false,
      changed: true,
      skill_id: "skill-link",
      skill_name: "foreign-link-skill",
      target_id: "global:claude_code",
      target_display_name: "Claude Code",
      target_kind: "global_agent",
      relative_path: "foreign-link-skill",
      target_path: "/home/.claude/skills/foreign-link-skill",
      mode: "symlink",
      identity_warnings: [],
    },
    reconcile_global_deployment_pointers: {
      dry_run: false,
      targets_checked: 2,
      deployments_checked: 5,
      updated_count: 0,
      ok_count: 4,
      foreign_replaced_count: 1,
      missing_count: 0,
      broken_link_count: 0,
      skipped_targets: [
        {
          target_id: "instance:hermes:wsl:ubuntu",
          display_name: "Hermes (ubuntu)",
          reason: "wsl_distro_stopped",
        },
      ],
      unverified_warnings: ["Could not verify root permissions on /mnt/offline"],
      items: [],
    },
  });

  // Eligible foreign link offers Re-link to Library with exact witness payload
  const relinkForeignBtn = node.querySelector<HTMLButtonElement>(
    '[data-testid="relink-foreign-dep-foreign-link"]'
  )!;
  expect(relinkForeignBtn).not.toBeNull();
  await click(relinkForeignBtn);
  expect(calls("relink_tracked_deployment")).toContainEqual({
    deploymentId: "dep-foreign-link",
    expectedLinkTarget: "/other/place/foreign-link-skill",
    expectBrokenLink: false,
  });

  // Foreign real directory suppresses Re-link and renders blocked reason
  const foreignDirRow = node.querySelector<HTMLElement>(
    '[data-testid="integrity-foreign-dep-foreign-dir"]'
  )!;
  expect(foreignDirRow.querySelector('[data-testid="relink-foreign-dep-foreign-dir"]')).toBeNull();
  expect(
    foreignDirRow.querySelector('[data-testid="integrity-relink-blocked-reason"]')?.textContent
  ).toContain("Slot is occupied by a real directory");

  // Eligible unmanaged broken link offers Remove; protected unmanaged broken link suppresses Remove and shows reason
  const eligibleBroken = node.querySelector<HTMLElement>(
    '[data-testid="integrity-broken-entry-eligible"]'
  )!;
  expect(eligibleBroken.querySelector('[data-testid="remove-broken-entry-eligible"]')).not.toBeNull();

  const protectedBroken = node.querySelector<HTMLElement>(
    '[data-testid="integrity-broken-entry-protected"]'
  )!;
  expect(protectedBroken.querySelector('[data-testid="remove-broken-entry-protected"]')).toBeNull();
  expect(
    protectedBroken.querySelector('[data-testid="broken-link-blocked-reason"]')?.textContent
  ).toContain("Protected by Hermes .bundled_manifest");

  // Tracked broken link with can_relink=true invokes relink_tracked_deployment with expectBrokenLink=true
  const relinkBrokenBtn = node.querySelector<HTMLButtonElement>(
    '[data-testid="relink-broken-dep-tracked-broken"]'
  )!;
  expect(relinkBrokenBtn).not.toBeNull();
  await click(relinkBrokenBtn);
  expect(calls("relink_tracked_deployment")).toContainEqual({
    deploymentId: "dep-tracked-broken",
    expectedLinkTarget: "/missing/tracked",
    expectBrokenLink: true,
  });

  // Pointer reconciliation with skipped_targets / unverified_warnings emits warning toast instead of success
  toast.success.mockClear();
  toast.warning.mockClear();
  await click(node.querySelector<HTMLButtonElement>('[data-testid="health-reconcile-pointers-btn"]')!);
  expect(toast.success).not.toHaveBeenCalled();
  expect(toast.warning).toHaveBeenCalledWith(expect.stringContaining("Hermes (ubuntu)"));
  expect(toast.warning).toHaveBeenCalledWith(expect.stringContaining("wsl_distro_stopped"));
});

it("renders PresetDriftCard owner diagnostics in Headline and supports quiet drifted target Sync & Effective Load", async () => {
  const withPresetDrift: HealthReport = {
    ...healthy,
    needs_owner: true,
    preset_drift: {
      bound_targets_count: 2,
      drifted_targets_count: 1,
      missing_count: 2,
      excluded_present_count: 1,
      blocked_count: 0,
      inspection_error: "Could not read fork-preset-includes.json",
      composition_diagnostics: [
        {
          preset_id: "p-work",
          included_preset_id: "p-missing",
          kind: "dangling_preset",
          message: "Included preset p-missing does not exist",
        },
      ],
      drifted_targets: [
        {
          target_id: "global:codex",
          target_display_name: "Codex Global",
          target_kind: "global_agent",
          reachability: "online",
          bound_preset_count: 1,
          in_sync_count: 3,
          missing_count: 2,
          excluded_present_count: 1,
          blocked_count: 0,
          ad_hoc_extra_count: 1,
        },
      ],
    },
  };

  invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "get_health_report") return withPresetDrift;
    if (cmd === "reconcile_target_presets") {
      return {
        ok: true,
        dry_run: false,
        target_id: "global:codex",
        target_display_name: "Codex Global",
        status: "reconciled",
        deployed: [{ skill_id: "s1", skill_name: "s1", action: "deploy" }],
        undeployed: [],
        pruned: [],
        blocked: [],
        failed: [],
      };
    }
    return null;
  });

  const node = mount(
    <MemoryRouter initialEntries={["/health"]}>
      <Routes>
        <Route path="/health" element={<Health />} />
        <Route path="/effective-load" element={<div data-testid="effective-load-dest">effective-load</div>} />
      </Routes>
    </MemoryRouter>
  );
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });

  expect(node.textContent).toContain("health.needsOwnerPresetDiagnostics");
  expect(node.textContent).toContain("health.needsOwnerPresetInspection");
  expect(node.querySelector('[data-testid="health-preset-drift-card"]')).not.toBeNull();
  expect(node.querySelector('[data-testid="preset-drift-owner-badge"]')).not.toBeNull();
  expect(node.querySelector('[data-testid="preset-drift-inspection-error"]')?.textContent).toContain(
    "Could not read fork-preset-includes.json"
  );
  expect(node.querySelector('[data-testid="preset-drift-composition-diagnostics"]')?.textContent).toContain(
    "Included preset p-missing does not exist"
  );

  // Per-target Sync calls reconcile_target_presets with pruneExtras: false
  const syncBtn = node.querySelector<HTMLButtonElement>(
    '[data-testid="health-sync-target-global:codex"]'
  )!;
  await act(async () => syncBtn.click());
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
  expect(invoke).toHaveBeenCalledWith("reconcile_target_presets", {
    targetId: "global:codex",
    pruneExtras: false,
    allowDiscardCopyEdits: false,
    dryRun: false,
  });

  // Inspect Effective Load navigates cleanly
  const inspectBtn = node.querySelector<HTMLButtonElement>(
    '[data-testid="health-effective-load-target-global:codex"]'
  )!;
  await act(async () => inspectBtn.click());
  expect(node.querySelector('[data-testid="effective-load-dest"]')).not.toBeNull();
});

it("warns on ok:false PresetDriftCard reconcile and routes drifted project targets with ?target= query", async () => {
  const withProjectDrift: HealthReport = {
    ...healthy,
    needs_owner: false,
    preset_drift: {
      bound_targets_count: 1,
      drifted_targets_count: 1,
      missing_count: 1,
      excluded_present_count: 0,
      blocked_count: 0,
      inspection_error: null,
      composition_diagnostics: [],
      drifted_targets: [
        {
          target_id: "project:proj-1:.freehand/skills",
          target_display_name: "WebApp (.freehand/skills)",
          target_kind: "project_dir",
          reachability: "online",
          bound_preset_count: 1,
          in_sync_count: 1,
          missing_count: 1,
          excluded_present_count: 0,
          blocked_count: 0,
          ad_hoc_extra_count: 0,
        },
      ],
    },
  };

  invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "get_health_report") return withProjectDrift;
    if (cmd === "reconcile_target_presets") {
      return {
        ok: false,
        dry_run: false,
        target_id: "project:proj-1:.freehand/skills",
        target_display_name: "WebApp (.freehand/skills)",
        status: "target_disabled",
        status_reason: "Target is paused",
        deployed: [],
        undeployed: [],
        pruned: [],
        blocked: [],
        failed: [],
      };
    }
    return null;
  });

  function ProjectLocationEcho() {
    const loc = useLocation();
    return <div data-testid="project-dest">{`${loc.pathname}${loc.search}`}</div>;
  }

  const node = mount(
    <MemoryRouter initialEntries={["/health"]}>
      <Routes>
        <Route path="/health" element={<Health />} />
        <Route path="/project/:id" element={<ProjectLocationEcho />} />
      </Routes>
    </MemoryRouter>
  );
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });

  toast.success.mockClear();
  toast.warning.mockClear();
  await act(async () => {
    node
      .querySelector<HTMLButtonElement>(
        '[data-testid="health-sync-target-project:proj-1:.freehand/skills"]'
      )!
      .click();
  });
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });

  expect(toast.success).not.toHaveBeenCalled();
  expect(toast.warning).toHaveBeenCalledWith(expect.stringContaining("Target is paused"));

  await act(async () => {
    node
      .querySelector<HTMLButtonElement>(
        '[data-testid="health-effective-load-target-project:proj-1:.freehand/skills"]'
      )!
      .click();
  });
  expect(node.querySelector('[data-testid="project-dest"]')?.textContent).toBe(
    "/project/proj-1?target=project%3Aproj-1%3A.freehand%2Fskills"
  );
});
