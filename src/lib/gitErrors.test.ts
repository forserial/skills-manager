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
