// @vitest-environment jsdom
// sm-0su: a backup error that names paths stays on screen long enough to read
// them, and never opens the recovery dialog or the two-device message, whatever
// words its paths contain.
import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { GitBackupStatus, GitBackupVersion, PendingConflict } from "../lib/tauri";
import { Backup } from "./Backup";

const { invoke, toast, refreshManagedSkills, refreshPresets, listeners } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), error: vi.fn(), info: vi.fn(), warning: vi.fn() },
  refreshManagedSkills: vi.fn(async () => {}),
  refreshPresets: vi.fn(async () => {}),
  listeners: new Map<string, (event: { payload: unknown }) => void>(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => {
    listeners.set(name, handler);
    return () => listeners.delete(name);
  }),
}));
vi.mock("@tauri-apps/plugin-clipboard-manager", () => ({ writeText: vi.fn(async () => {}) }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn(async () => {}) }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => ({
  useApp: () => ({ managedSkills: [], refreshManagedSkills, refreshPresets }),
}));
vi.mock("react-i18next", () => {
  // `key` alone, or `key(value, …)` with the values it interpolates.
  const t = (key: string, options?: Record<string, unknown>) =>
    options ? `${key}(${Object.values(options).join(", ")})` : key;
  return { useTranslation: () => ({ t }) };
});

const REMOTE = "https://git.test/me/backup.git";

const connected: GitBackupStatus = {
  is_repo: true, remote_url: REMOTE, branch: "main", has_changes: true, changed_skill_count: 1,
  ahead: 0, behind: 0, last_commit: null, last_commit_time: null, current_snapshot_tag: null,
  restored_from_tag: null, upstream_health: "healthy", commits_waiting: null,
  last_push_success_at: null, last_push_failure_at: null, consecutive_push_failures: 0,
  last_push_error: null, last_auto_error: null, last_remote_contact: null,
};

const version: GitBackupVersion = {
  tag: "sm-v-20261201-120000-abcd", commit: "abc1234", message: "backup",
  committed_at: "2026-12-01T12:00:00Z", author: "",
};

const conflict: PendingConflict = {
  skill_id: "skill-1", theirs_commit: "def5678", theirs_path: "alpha", detected_at: 1,
};

// The backend's own words: src-tauri/src/core/merge/apply.rs and local_only_files.rs.
const blockedByFiles = (paths: string[]) =>
  `sync blocked: untracked or ignored files are in the way of incoming skills: ${paths.join(", ")} — move or delete them and sync again`;
const restoreStopped =
  "Restore stopped: it would replace files that no backup holds: alpha/notes.md — move them out of the library, then try again";
const useRemoteStopped =
  '"Use remote" stopped: it would delete files that no backup holds: alpha/.env — move them out of the library, then try again, or keep the local version with "Keep mine" or "Keep both"';

const PATH_TOAST = { duration: 12000 };

/** A command answer that fails the way Tauri does, with the backend's `AppError`. */
const failing = (message: string, kind = "git") => () => Promise.reject({ kind, message });

/** Answer each command as `answers` says, on top of a connected backup with
 *  one snapshot and one pending conflict. An answer may be a function of the
 *  command's arguments. */
function answering(answers: Record<string, unknown> = {}) {
  const all: Record<string, unknown> = {
    get_settings: ({ key }: { key: string }) => (key === "git_backup_remote_url" ? REMOTE : null),
    backup_device_name: "This device",
    git_backup_status: connected,
    git_backup_list_versions: [version],
    git_backup_pending_conflicts: [conflict],
    git_backup_size_report: { total_bytes: 0, oversized: [], skill_limit_bytes: 1, repo_warn_bytes: 1 },
    ...answers,
  };
  invoke.mockImplementation(async (command: string, args: unknown) => {
    const given = all[command];
    return typeof given === "function" ? given(args) : (given ?? null);
  });
}

let node: HTMLDivElement;

async function render(answers: Record<string, unknown> = {}) {
  answering(answers);
  node = mount(<Backup />);
  await act(async () => {});
}

/** The last button reading `label`: a dialog's buttons come after the page's. */
function button(label: string): HTMLButtonElement {
  const found = [...node.querySelectorAll("button")].filter((candidate) => candidate.textContent === label);
  if (found.length === 0) throw new Error(`no button ${label} in ${node.textContent}`);
  return found[found.length - 1];
}

async function click(label: string) {
  await act(async () => button(label).click());
  await act(async () => {});
}

function recoveryDialogIsOpen() {
  return node.textContent?.includes("settings.gitRecoverySubtitle") ?? false;
}

/** The text under the status card's title. */
function statusCard(): string {
  return node.querySelector("section h2")?.nextElementSibling?.textContent ?? "";
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("a stop that names paths", () => {
  it("stays up when a sync stops, naming five paths there and all of them on the status card", async () => {
    const paths = ["s/1.md", "s/2.md", "s/3.md", "s/4.md", "s/5.md", "s/6.md", "s/7.md"];
    await render({ git_backup_sync: failing(blockedByFiles(paths)) });

    await click("backup.actions.backupNow");

    expect(toast.error).toHaveBeenCalledWith(
      "sync blocked: untracked or ignored files are in the way of incoming skills: s/1.md, s/2.md, s/3.md, s/4.md, s/5.md and 2 more — move or delete them and sync again",
      PATH_TOAST,
    );
    expect(node.textContent).toContain(blockedByFiles(paths));
    expect(recoveryDialogIsOpen()).toBe(false);
  });

  it("stays up when restoring a snapshot stops", async () => {
    await render({ git_backup_restore_version: failing(restoreStopped) });

    await click("mySkills.gitVersionRestore");
    await click("mySkills.gitVersionRestore");

    expect(toast.error).toHaveBeenCalledWith(restoreStopped, PATH_TOAST);
  });

  it('stays up when "Use remote" stops', async () => {
    await render({ git_backup_resolve_conflict: failing(useRemoteStopped) });

    await click("backup.conflicts.useRemote");

    expect(toast.error).toHaveBeenCalledWith(useRemoteStopped, PATH_TOAST);
  });

  it("stays up when a clone left the local versions beside the library", async () => {
    const keptAside =
      "cloned, with local versions of differing skills kept at /home/me/skills-local-copies: checkout failed";
    await render({
      git_backup_status: { ...connected, is_repo: false },
      git_backup_clone: ({ setAside }: { setAside: string[] }) =>
        setAside.length === 0
          ? failing("CLONE_LOCAL_DIFFERS: the clone was stopped because these local items differ from the remote backup's copies:\nalpha")()
          : failing(keptAside)(),
    });

    await click("settings.gitStartBackup");
    await click("settings.gitSetupConfirm");
    await click("settings.gitSetAsideConfirm");

    expect(toast.error).toHaveBeenCalledWith(`settings.gitErrorFilesKeptAside (${keptAside})`, PATH_TOAST);
  });

  it.each([
    ["a conflict", blockedByFiles(["CONFLICT-notes/SKILL.md"])],
    ["a missing upstream", blockedByFiles(["no upstream/SKILL.md"])],
    ["a conflict on both devices", blockedByFiles(["pending on both devices/SKILL.md"])],
    [
      "a conflict of either kind",
      "Restore stopped: it would replace files that no backup holds: CONFLICT/pending on both devices.md — move them out of the library, then try again",
    ],
  ])("is not taken for %s when a path says so", async (_, message) => {
    await render({ git_backup_sync: failing(message) });

    await click("backup.actions.backupNow");

    expect(recoveryDialogIsOpen()).toBe(false);
    expect(toast.error).toHaveBeenCalledTimes(1);
    expect(toast.error).toHaveBeenCalledWith(message, PATH_TOAST);
  });
});

describe("the status card", () => {
  const sevenPaths = ["s/1.md", "s/2.md", "s/3.md", "s/4.md", "s/5.md", "s/6.md", "s/7.md"];
  // Left by an earlier push and an earlier automatic round.
  const olderErrors = {
    ...connected,
    upstream_health: "push_failed" as const,
    last_push_error: "fatal: unable to access 'https://git.test/me/backup.git/': Could not resolve host: git.test",
    last_auto_error: "auto backup: commit refused by policy",
  };

  it("shows every path of the sync that just stopped, over older stored errors", async () => {
    await render({ git_backup_status: olderErrors, git_backup_sync: failing(blockedByFiles(sevenPaths)) });
    expect(statusCard()).toBe("settings.gitErrorNetwork");

    await click("backup.actions.retry");

    expect(toast.error).toHaveBeenCalledWith(
      "sync blocked: untracked or ignored files are in the way of incoming skills: s/1.md, s/2.md, s/3.md, s/4.md, s/5.md and 2 more — move or delete them and sync again",
      PATH_TOAST,
    );
    expect(statusCard()).toBe(blockedByFiles(sevenPaths));
  });

  it("gives way to an automatic round that finishes later", async () => {
    await render({ git_backup_sync: failing(blockedByFiles(sevenPaths)) });
    await click("backup.actions.backupNow");
    expect(statusCard()).toBe(blockedByFiles(sevenPaths));

    answering({ git_backup_status: { ...connected, last_auto_error: "auto backup: a newer failure" } });
    await act(async () =>
      listeners.get("backup-auto-completed")?.({
        payload: { ok: false, pending: false, error: "auto backup: a newer failure" },
      }),
    );
    await act(async () => {});

    expect(statusCard()).toBe("settings.gitErrorGeneric (auto backup: a newer failure)");
  });
});

describe("an error that names no paths", () => {
  it("keeps the default duration", async () => {
    await render({
      git_backup_sync: failing("fatal: Authentication failed for 'https://git.test/me/backup.git/'"),
      git_backup_restore_version: failing("database is locked", "database"),
    });

    await click("backup.actions.backupNow");
    await click("mySkills.gitVersionRestore");
    await click("mySkills.gitVersionRestore");

    const shown = toast.error.mock.calls.map(([message, options]) => ({ message, duration: options?.duration }));
    expect(shown).toEqual([
      { message: "settings.gitErrorAuth", duration: undefined },
      { message: "settings.gitErrorGeneric (database is locked)", duration: undefined },
    ]);
  });

  it("still opens the recovery dialog for a real conflict", async () => {
    await render({ git_backup_sync: failing("CONFLICT (content): Merge conflict in alpha/SKILL.md") });

    await click("backup.actions.backupNow");

    expect(recoveryDialogIsOpen()).toBe(true);
  });

  it("still names the two-device block", async () => {
    await render({
      git_backup_sync: failing(
        "SYNC_CONFLICT: skill(s) skill-1 are pending on both devices with different versions; resolve the conflict on one device first",
      ),
    });

    await click("backup.actions.backupNow");

    expect(toast.error).toHaveBeenCalledWith("backup.conflicts.blockedBothDevices", { duration: 12000 });
    expect(recoveryDialogIsOpen()).toBe(false);
  });
});
