import type { TFunction } from "i18next";
import { describe, expect, it } from "vitest";
import { gitErrorToast, isPathBearingGitError, mapGitErrorMessage } from "./gitErrors";

const t = ((key: string) => key) as unknown as TFunction;

// The backend's own words: src-tauri/src/core/local_only_files.rs.
const restoreStopped =
  "Restore stopped: it would replace files that no backup holds: merge-conflicts/notes.md, my-skill/state/ and 2 more — move them out of the library, then try again";
const useRemoteStopped =
  '"Use remote" stopped: it would delete files that no backup holds: failed to connect/.env — move them out of the library, then try again, or keep the local version with "Keep mine" or "Keep both"';

describe("an operation that stopped for local-only files", () => {
  it("shows the message with its paths, whatever words a path contains", () => {
    expect(mapGitErrorMessage({ kind: "git", message: restoreStopped }, t)).toBe(restoreStopped);
  });

  it("shows it as well when the backend took a path for a network error", () => {
    expect(mapGitErrorMessage({ kind: "network", message: useRemoteStopped }, t)).toBe(
      useRemoteStopped,
    );
  });

  it("leaves the other messages as they were", () => {
    expect(mapGitErrorMessage({ kind: "git", message: "CONFLICT in a file" }, t)).toBe(
      "settings.gitErrorConflict",
    );
  });
});

// The backend's own words for sm-clv and sm-wm7: src-tauri/src/core/local_only_files.
const ignoreRulesStopped =
  "Restore stopped: the snapshot's ignore rules would let files that no backup holds into the backup: skill-a/.env — move them out of the library, then try again";
const lateFilesKeptAside =
  '"Use remote" finished, but files that no backup holds were written into the local copy while it ran: skill-a/draft.md — kept at C:\\Users\\me\\.skills-manager\\.sm-use-remote-recovery\\123\\parked\\skill-a';
const remoteCopyKeptAside =
  '"Use remote" was undone, but the remote copy was kept at C:\\Users\\me\\.skills-manager\\.sm-use-remote-recovery\\123\\placed\\skill-a';

describe("a restore or \"Use remote\" that stopped or left files aside", () => {
  it("shows the message with its paths", () => {
    expect(mapGitErrorMessage({ kind: "git", message: ignoreRulesStopped }, t)).toBe(ignoreRulesStopped);
    expect(mapGitErrorMessage({ kind: "git", message: lateFilesKeptAside }, t)).toBe(lateFilesKeptAside);
    expect(mapGitErrorMessage({ kind: "git", message: remoteCopyKeptAside }, t)).toBe(
      `settings.gitErrorFilesKeptAside (${remoteCopyKeptAside})`,
    );
  });

  it("names paths, so its toast stays up with every path in it", () => {
    for (const message of [ignoreRulesStopped, lateFilesKeptAside, remoteCopyKeptAside]) {
      const error = { kind: "git", message };
      expect(isPathBearingGitError(error)).toBe(true);
      expect(gitErrorToast(error, t)).toEqual({
        message: mapGitErrorMessage(error, t),
        options: { duration: 12000 },
      });
    }
  });
});

// The backend's own words: src-tauri/src/core/merge/apply.rs.
const blockedByFiles = (paths: string[]) =>
  `sync blocked: untracked or ignored files are in the way of incoming skills: ${paths.join(", ")} — move or delete them and sync again`;
const blockedByMarkers = (paths: string[]) =>
  `sync blocked: conflict markers found in local (written by an old version): ${paths.join(", ")}`;

/** Paths holding the phrases that mark a conflict, a missing upstream and a
 *  network failure. */
const pathsWithTriggerWords = ["CONFLICT-notes/SKILL.md", "no upstream/README.md", "Failed to connect/.env"];

describe("a sync that stopped on paths in its way", () => {
  it("shows every blocked path, whatever words a path contains", () => {
    for (const message of [blockedByFiles(pathsWithTriggerWords), blockedByMarkers(pathsWithTriggerWords)]) {
      expect(mapGitErrorMessage({ kind: "git", message }, t)).toBe(message);
    }
  });

  it("shows them as well when the backend took a path for a network error", () => {
    const message = blockedByFiles(pathsWithTriggerWords);
    expect(mapGitErrorMessage({ kind: "network", message }, t)).toBe(message);
  });
});

describe("a backup error as a toast", () => {
  const sevenPaths = ["s/1.md", "s/2.md", "s/3.md", "s/4.md", "s/5.md", "s/6.md", "s/7.md"];

  it("stays up longer when it names paths", () => {
    for (const message of [
      restoreStopped,
      blockedByFiles(["a.md"]),
      "cloned, with the previous .git history kept at /home/me/.skills-manager/skills.git-old: checkout failed",
    ]) {
      expect(gitErrorToast({ kind: "git", message }, t).options).toEqual({ duration: 12000 });
    }
  });

  it("keeps the default duration for a routine error", () => {
    expect(gitErrorToast({ kind: "git", message: "fatal: Authentication failed for 'x'" }, t)).toEqual({
      message: "settings.gitErrorAuth",
    });
  });

  it("names the first five paths a sync stopped on and counts the rest", () => {
    expect(gitErrorToast({ kind: "git", message: blockedByFiles(sevenPaths) }, t).message).toBe(
      "sync blocked: untracked or ignored files are in the way of incoming skills: s/1.md, s/2.md, s/3.md, s/4.md, s/5.md and 2 more — move or delete them and sync again",
    );
    expect(gitErrorToast({ kind: "git", message: blockedByMarkers(sevenPaths) }, t).message).toBe(
      "sync blocked: conflict markers found in local (written by an old version): s/1.md, s/2.md, s/3.md, s/4.md, s/5.md and 2 more",
    );
  });

  it("names all of them when there are five or fewer", () => {
    const message = blockedByFiles(sevenPaths.slice(0, 5));
    expect(gitErrorToast({ kind: "git", message }, t).message).toBe(message);
  });

  // The backend quotes a path that holds ", " (path_list in apply.rs).
  it("counts a quoted path with a comma in it as one path", () => {
    const withComma = '"s/hello, world.md"';
    const sixPaths = ["s/1.md", withComma, "s/3.md", "s/4.md", "s/5.md", "s/6.md"];

    expect(gitErrorToast({ kind: "git", message: blockedByFiles(sixPaths) }, t).message).toBe(
      'sync blocked: untracked or ignored files are in the way of incoming skills: s/1.md, "s/hello, world.md", s/3.md, s/4.md, s/5.md and 1 more — move or delete them and sync again',
    );
    const fiveListed = blockedByMarkers(sixPaths.slice(0, 5));
    expect(gitErrorToast({ kind: "git", message: fiveListed }, t).message).toBe(fiveListed);
  });

  it("keeps a quoted path whole when it holds an escaped quote", () => {
    const sixPaths = ["s/1.md", "s/2.md", "s/3.md", "s/4.md", '"s/say \\"hi, there\\".md"', "s/6.md"];

    expect(gitErrorToast({ kind: "git", message: blockedByFiles(sixPaths) }, t).message).toBe(
      'sync blocked: untracked or ignored files are in the way of incoming skills: s/1.md, s/2.md, s/3.md, s/4.md, "s/say \\"hi, there\\".md" and 1 more — move or delete them and sync again',
    );
  });
});

// The backend's own words: src-tauri/src/core/backup_identity.rs.
const notFoundHint =
  'Hosts also answer "repository not found" when the account that signed in has no access to the repository.';

describe("a repository the host says it cannot find", () => {
  it("shows the explanation and the credential used, whichever source it names", () => {
    for (const source of [
      "the token stored in Skills Manager",
      "the system git credential helper",
      "an SSH key",
      "none seen answering",
    ]) {
      const message = `fatal: repository 'https://github.com/o/r.git/' not found\n${notFoundHint} Credential used: ${source}.`;
      expect(mapGitErrorMessage({ kind: "git", message }, t)).toBe(`settings.gitErrorGeneric (${message})`);
    }
  });

  it("keeps the explanation when the message also reads as an auth or network failure", () => {
    const explanation = `${notFoundHint} Credential used: the token stored in Skills Manager, then the system git credential helper.`;
    for (const [kind, failure] of [
      ["git", "git2 fetch failed: Authentication failed: unexpected http status code: 404"],
      ["git", "fatal: Authentication failed for 'https://h.invalid/r.git/'\nremote: Repository not found."],
      ["network", "remote: Repository not found.\nfatal: unable to access the remote: Failed to connect"],
    ]) {
      const message = `${failure}\n${explanation}`;
      expect(mapGitErrorMessage({ kind, message }, t)).toBe(`settings.gitErrorGeneric (${message})`);
    }
    // Without the explanation the usual labels still apply.
    expect(
      mapGitErrorMessage({ kind: "git", message: "fatal: Authentication failed for 'x'" }, t),
    ).toBe("settings.gitErrorAuth");
  });
});
