import type { TFunction } from "i18next";
import { describe, expect, it } from "vitest";
import { mapGitErrorMessage } from "./gitErrors";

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
    expect(mapGitErrorMessage({ kind: "git", message: "sync blocked: a.md" }, t)).toBe(
      "settings.gitErrorGeneric (sync blocked: a.md)",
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
      "none, the request carried no credential",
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
