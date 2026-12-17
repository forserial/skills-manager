import type { TFunction } from "i18next";
import { getErrorKind, getErrorMessage } from "./error";

/** How the backend begins its explanation of a "repository not found"
 *  (src-tauri/src/core/backup_identity.rs), which names the credential used. */
const REPOSITORY_NOT_FOUND_HINT = 'Hosts also answer "repository not found"';

/** Names files that only exist in the library (src-tauri/src/core/local_only_files.rs). */
const LOCAL_ONLY_FILES = "files that no backup holds";
/** Begins each stop of a sync's merge that names what is in its way
 *  (src-tauri/src/core/merge/apply.rs). */
const SYNC_BLOCKED = "sync blocked:";
/** Says where a clone or re-clone left the user's files or old history. */
const KEPT_ASIDE = "kept at";

/** The two "sync blocked:" stops that list paths: the words before the list,
 *  the list itself, and the advice after it (src-tauri/src/core/merge/apply.rs). */
const SYNC_BLOCKED_PATH_LIST =
  /^(.*?sync blocked: (?:untracked or ignored files are in the way of incoming skills|conflict markers found in \w+ \(written by an old version\)): )(.+?)( — move or delete them and sync again)?$/s;
/** One path of such a list and the ", " after it. The backend quotes a path
 *  that holds ", " itself, escaping quotes and backslashes inside it
 *  (`path_list` in apply.rs). */
const LISTED_PATH = /("(?:[^"\\]|\\.)*"|(?:(?!, ).)+)(?:, |$)/gsy;
/** As many paths as the backend names before it counts the rest
 *  (src-tauri/src/core/local_only_files.rs). */
const TOAST_PATH_LIMIT = 5;
/** Long enough to read a few paths and what to do about them. */
const PATH_ERROR_TOAST_DURATION_MS = 12000;

/**
 * Map a git backup error to the plain-language copy under `settings.gitError*`.
 * Shared by the Backup page and the first-run restore dialog.
 */
export function mapGitErrorMessage(error: unknown, t: TFunction): string {
  const kind = getErrorKind(error);
  const message = getErrorMessage(error, "");

  // Names the paths in the way and what to do about them. A path can contain
  // any phrase checked below, and the generic copy's advice does not apply here.
  if (message.includes(LOCAL_ONLY_FILES) || message.includes(SYNC_BLOCKED)) {
    return message.trim();
  }
  // A clone or re-clone that left the user's files (or old history) beside
  // the library says where; no category message may hide that, network
  // included.
  if (message.includes(KEPT_ASIDE)) {
    return `${t("settings.gitErrorFilesKeptAside")} (${message.trim()})`;
  }
  // Before the phrase checks below: the skill names it lists could match them.
  const differing = differingSkillNames(error);
  if (differing) {
    return t("settings.gitErrorCloneLocalDiffers", { names: differing.join(", ") });
  }

  // The explanation and the credential it names are what the user needs: an
  // auth or network label would hide them, compound messages included.
  if (message.includes(REPOSITORY_NOT_FOUND_HINT)) {
    return `${t("settings.gitErrorGeneric")} (${message.trim()})`;
  }

  if (kind === "network") return t("settings.gitErrorNetwork");
  if (
    message.includes("Authentication failed")
    || message.includes("Permission denied")
    || message.includes("could not read Username")
  ) {
    return t("settings.gitErrorAuth");
  }
  if (
    message.includes("Could not resolve host")
    || message.includes("Failed to connect")
    || message.includes("Connection timed out")
    || /connection\s+refused/i.test(message)
  ) {
    return t("settings.gitErrorNetwork");
  }
  if (message.includes("unrelated histories") || message.includes("refusing to merge")) {
    return t("settings.gitErrorUnrelatedHistories");
  }
  if (
    message.includes("[rejected]")
    || message.includes("non-fast-forward")
    || message.includes("fetch first")
    || message.includes("failed to push some refs")
  ) {
    return t("settings.gitErrorRejected");
  }
  if (message.includes("no upstream") || message.includes("has no upstream branch")) {
    return t("settings.gitErrorNoUpstream");
  }
  if (message.includes("CONFLICT") || message.includes("conflict")) {
    return t("settings.gitErrorConflict");
  }
  if (message.includes("not a git repository")) {
    return t("settings.gitErrorNotRepo");
  }
  const detail = message.trim();
  return detail && detail !== "Error"
    ? `${t("settings.gitErrorGeneric")} (${detail})`
    : t("settings.gitErrorGeneric");
}

/** Whether a backup error names the paths it stopped on or left behind. Such
 *  an error is never a conflict, a network failure or a broken setup, whatever
 *  words its paths contain. */
export function isPathBearingGitError(error: unknown): boolean {
  const message = getErrorMessage(error, "");
  return [LOCAL_ONLY_FILES, SYNC_BLOCKED, KEPT_ASIDE].some((phrase) => message.includes(phrase));
}

/**
 * A backup error as a toast. One that names paths stays up long enough to read
 * them, and names at most five of the paths a sync stopped on: the Backup
 * page's status card keeps the full list.
 */
export function gitErrorToast(
  error: unknown,
  t: TFunction,
): { message: string; options?: { duration: number } } {
  const message = mapGitErrorMessage(error, t);
  if (!isPathBearingGitError(error)) return { message };
  return {
    message: capSyncBlockedPaths(message),
    options: { duration: PATH_ERROR_TOAST_DURATION_MS },
  };
}

/** `message` with a long "sync blocked:" path list cut to its first paths and
 *  a count of the rest. */
function capSyncBlockedPaths(message: string): string {
  const match = SYNC_BLOCKED_PATH_LIST.exec(message);
  if (!match) return message;

  const [, lead, list, advice = ""] = match;
  const paths = [...list.matchAll(LISTED_PATH)].map(([, path]) => path);
  if (paths.length <= TOAST_PATH_LIMIT) return message;

  const shown = paths.slice(0, TOAST_PATH_LIMIT).join(", ");
  return `${lead}${shown} and ${paths.length - TOAST_PATH_LIMIT} more${advice}`;
}

/** The skills a clone or re-clone stopped on because their local versions
 *  differ from the remote's (`CLONE_LOCAL_DIFFERS`); `null` for any other
 *  error, including one that left files beside the library. */
export function differingSkillNames(error: unknown): string[] | null {
  const message = getErrorMessage(error, "");
  if (message.includes(KEPT_ASIDE)) return null;
  // One name per line, so a comma in a name cannot split it.
  const match = /CLONE_LOCAL_DIFFERS: .*?copies:\n(.+)$/s.exec(message);
  return match ? match[1].split("\n") : null;
}
