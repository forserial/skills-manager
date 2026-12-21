---
name: manage-skills
description: Manage the user's shared agent-skill library via skills-manager-cli — install, update, remove, deploy or undeploy skills per agent or into a project's own agent directories, manage presets, organize tags, search, and adopt existing skills. Use this whenever the user wants Claude Code, Codex, Cursor, or another agent to gain or lose a skill (globally or in one repo), wants to organize the central library, or asks what is installed or deployed. Prefer this over direct agent-folder installs because Skills Manager preserves source metadata, preset membership, updates, and cross-agent deployment state.
---

## Before doing anything

1. **Resolve the CLI first, then use the path it prints.** Run this once (POSIX
   shell):

   ```bash
   D="$HOME/.skills-manager/bin"
   B="$D/skills-manager-cli"; [ -e "$B" ] || B="$B.exe"   # .exe on Windows
   if [ -s "$D/.version" ] && [ -x "$B" ]; then
     echo "$B"
   elif [ -s "$D/.version" ] || [ -e "$B" ]; then
     echo BRIDGE_BROKEN
   else
     P="$(command -v skills-manager-cli 2>/dev/null || true)"
     [ -x "$P" ] && echo "$P"
   fi
   ```

   **Substitute the printed path into every command below**, wherever the
   examples write `$SM`. Do not carry `$SM` as a shell variable: each command
   you run is a new shell, so an assignment made here is gone by the next one.

   The three outcomes:

   - **A path under `~/.skills-manager/bin`** — the desktop app published this
     copy, and the `.version` stamp appears only after it has been verified, so
     it always matches the app the user is running. Use it.
   - **`BRIDGE_BROKEN`** — something the app left behind is here but does not
     add up: an unstamped binary, or a stamp with no binary beside it. Either is
     what a copy that failed half-way leaves. **Stop.** Do not go looking
     for another CLI: that binary may predate a safety fix, and the machine has
     a desktop app whose version nothing here can match. Ask the user to open
     the Skills Manager app once, which republishes it.
   - **A path from PATH** — nothing was ever published here, so there is no
     stale copy to worry about: this is a CLI-only machine (a server install, a
     standalone download, a hand-built binary). Use it, but note it can be
     older than a desktop app if one is also installed.

   If nothing is printed at all, this skill doesn't apply — fall back to
   find-skills, or tell the user to install Skills Manager.
2. **Always pass `--json` when you parse output yourself.** Pretty-printed output is for the user; JSON is for you. Errors include `ok=false`, a stable `code`, and `message` on stderr with a non-zero exit code.

```bash
"$SM" --json skills list
```

### When a deployment is refused

A deploy that would overwrite something that is not ours is refused outright —
nothing at those paths is deleted, and nothing else in the batch is applied.
That failure is machine-readable, so report the actual paths rather than the
sentence:

```json
{"ok": false, "code": "TARGET_CONFLICT", "kind": "target_conflict",
 "message": "Refusing to deploy: 1 of 2 target(s) …",
 "details": {"conflicts": [{"path": "/Users/me/.claude/skills/db",
                            "reason": "is not a managed deployment"}]}}
```

Tell the user which path is in the way, that its contents are untouched, and
offer the two ways out: adopt it into the library (`skills adopt`), or move it
aside and retry. Never delete it for them.

The project commands refuse the same way, with these `reason`s:

| reason | from | what to tell the user |
|---|---|---|
| `exists and is not this library skill` | `projects deploy` | that directory holds something else; it was left alone and nothing in the batch was written |
| `skills "…" (…) and "…" (…) would both be written here` | `projects deploy` | two library skills have the same directory name and only one can live there; ask the user which one, then deploy just that one |
| `has content not in the library (…)` | `projects undeploy` | the project copy may have edits, extra files (`.gitignore`, `.git`, links) or be a link the user made to somewhere else; `projects import` it first, or remove it with `--force` only if they say it can go |
| `library copy differs from the project copy` | `projects import` | importing would overwrite the library version; `--force` only if they want the project version to win |
| `another copy of this skill also differs from the library` | `projects import` | several agents' copies were edited differently; they must pick one by hand |

Never add `--force` on your own.

## Mental model

There's **one central library** at `~/.skills-manager/skills/` that all agents share. Each skill has source metadata, preset membership, tags, and zero or more real deployments in agent directories. A **preset** is a reusable group; several presets may be deployed at the same time.

Keep these three states separate:
- **Library**: install/remove controls whether Skills Manager owns the skill.
- **Preset membership**: `presets add-skill/remove-skill` organizes the library only.
- **Deployment**: `skills deploy/undeploy` and `presets deploy/undeploy` control what an agent can actually see.

**Project deployments are tracked alongside global and instance deployments.** `projects deploy` puts a library skill into one project's agent directory (e.g. `<repo>/.claude/skills`). Legacy `deployed_to` on `skills list` remains global-only for compatibility, while `skills list --scope project` / `--deployed-to <project>`, `targets list --kind project`, and `projects show` expose project deployments (`deployment_id`, `exact_sync_state`, `overlaps`, `name_collisions`). Deploying a preset into a project copies its current members once and makes no lasting link.

Internally, presets are still stored as scenarios for backward-compatible Git Backup. The CLI and UI call them presets.

## Install

```bash
# From skills.sh marketplace
"$SM" skills install vercel-labs/agent-skills@react-best-practices

# Any git URL. A repository whose root is the skill installs as is;
# point at the skill's folder with the /tree/branch/subpath form otherwise
"$SM" skills install https://github.com/foo/single-skill.git
"$SM" skills install https://github.com/anthropics/skills/tree/main/skills/pdf

# Local folder (the skill itself, or a folder holding exactly one skill)
"$SM" skills install ./my-skill

# Local .zip or .skill archive holding exactly one skill
"$SM" skills install ./my-skill.zip

# Force a source type when the ref is ambiguous
"$SM" skills install foo/bar --skillssh
"$SM" skills install ./looks-like/owner-repo --local
```

`skills install` takes exactly one skill, from a Git repository, a local
folder or a local `.zip`/`.skill` archive alike. It looks where the app's
installer looks: the folder a tree URL or local path points at, otherwise the
repository root, else its `skills/` folder; an archive from its root. When
that place holds several skills — a repository that groups them under
`skills/`, a folder or archive of skills — it is refused with
`code: "MULTIPLE_SKILLS_FOUND"`, and nothing is installed.
`details.candidates` lists each one as `{path, name}`, `path` relative to the
repository root (or the given folder, or the archive's root). Show the user the
names, then install the chosen ones one at a time: on GitHub,
`<repo>/tree/<branch>/<path>`; locally, `<folder>/<path>`; from an archive,
the chosen folder once extracted. A source with no `SKILL.md` anywhere is
refused with `code: "SKILL_NOT_FOUND"`, `--name` or not.

```json
{"ok": false, "code": "MULTIPLE_SKILLS_FOUND",
 "message": "the source holds 2 skills; install one at a time …",
 "details": {"candidates": [{"path": "skills/pdf", "name": "pdf"},
                            {"path": "skills/xlsx", "name": "xlsx"}]}}
```

**Default is library-only** — the skill enters the DB but doesn't appear in any agent yet. Prefer an explicit follow-up deployment so scope is unambiguous:

```bash
"$SM" skills deploy <skill> --agent claude_code --agent codex
```

`--sync` and `--sync-preset` remain legacy shortcuts for the exclusive active-preset workflow.
`--sync` needs an active preset: with none it fails before installing anything
and asks for `--sync-preset <preset>` instead.

**Ref resolution** is deterministic, no path-existence guessing:
1. Starts with `./`, `../`, `/`, or `~/` → local path
2. Contains `://`, ends in `.git`, or starts with `git@` → git URL
3. Matches `owner/repo`, `owner/repo/skill`, or `owner/repo@skill` → skillssh
4. Otherwise → error; pass `--local` / `--git` / `--skillssh` to disambiguate

**Always verify after install** with `skills list` or `skills show <name>` so you can confirm the skill landed and report the preset / sync state back to the user.

## Search

```bash
"$SM" --json skills search "react performance" --limit 5
```

Each result has `install_ref` (paste straight into `skills install`), `installs` (popularity proxy), and `skills_sh_url`. Show the top 1–3 with install counts before installing — anything with 10K+ installs is battle-tested; anything under 100 needs a careful look at the source repo.

## Update / Check

```bash
# Re-fetch one skill (git/skillssh re-clones, local/import re-imports source dir)
"$SM" skills update <skill-name-or-id>

# Re-fetch all eligible skills. Website snapshots are reported as skipped.
"$SM" skills update --all

# Just probe remote revisions, don't touch files
"$SM" skills check --all
```

`check` is the dry-run partner of `update`. A skill installed from a local folder is compared with that folder, not with any Git remote: `update_available` means the folder changed since it was imported, and `source_missing` means the folder is gone. This check always runs; the cache that spares Git remotes a round-trip within an hour (bypass it with `--force`) does not apply to it. Website skills, and local skills with no source folder (kept as local, see below), have nothing to compare against and come back `skipped: true`.

`skills update` never replaces a file the user changed without asking, and never
silently deletes a file the new version no longer ships. When it would, it
changes nothing and reports why: see [Reading an update report](#reading-an-update-report).

## Adapted skills: local changes that survive updates

A git or skills.sh skill can be edited in the library and still be updated
from upstream. Skills Manager records a **baseline** for each such skill: the
upstream revision its files came from, with a per-file manifest of what
upstream shipped there. Comparing the library with the baseline tells the
user's changes apart from upstream's, so an update can keep the first and take
the second. Line-ending differences are never a change.

The baseline is recorded on install, update, merge and `set-source`. A skill
installed before baselines existed, or by a build of Skills Manager without
them, has none until it is backfilled (see [Baselines](#baselines-and-backfill)).

### What an update does with local changes

`skills update <skill>`, for **one named skill**, merges file by file against
the baseline:

- a file changed on one side only takes that side's bytes, line endings
  included;
- a file only the library has (the user or the skill wrote it) is kept and
  needs no approval;
- a text file changed on both sides is merged three-way; the library file's
  CRLF endings are kept. When the edits clash it is a conflict;
- a binary file changed on both sides, a file changed on one side and deleted
  on the other, and a file both sides added differently are conflicts;
- a file deleted upstream and unchanged locally is a removal, held for
  approval.

A clean merge applies and moves the baseline to the new revision (origin
`merge`); the edits stay local changes against it. With any conflict nothing
is changed and the update is held (see [Resolving a held merge](#resolving-a-held-merge)).

**Merging needs a person.** `skills update --all`, the app's "update all" and
"update selected", and the automatic updater (even with apply on) never merge.
They update a skill only when it has no local changes, or when upstream has not
moved since the baseline (then there is nothing to take, and they report
nothing). A locally changed skill whose upstream moved is held, not merged.
A skill whose baseline is unknown or suspect is never merged by anyone: every
file the update would change is held.

### Reading an update report

`skills update --json` writes an array to stdout, including for a single
named skill. Read each row's `outcome` before deciding what to do.

| Outcome | Meaning and owner action |
| --- | --- |
| `applied` | The Git update installed new content, or the local source was reimported. No action is needed. |
| `merged` | A named update combined upstream with local work. Review the result if desired. |
| `unchanged` | The update had no new skill content to apply. No action is needed. |
| `skipped` | `--all` passed over a source it cannot refresh, such as a website snapshot, or the update met a local skill with no source folder (kept as local); a named update of one says so in `error`. Leave it as recorded or choose a refreshable source. |
| `pinned` | The owner chose to keep this revision. Leave the pin in place unless the owner asks to unpin and update. A named request retains its explanatory `error` message. |
| `held_removals` | Updating would delete listed paths. Review or rescue them before approving removals in the app. |
| `held_overwrites` | Updating would replace local edits or files whose baseline is uncertain. Review the paths and `held_back_reason` below. |
| `held_merge_conflict` | A named update left conflicts for the owner. Use `skills merge status`, then `resolve` and `apply` after reviewing the choices. |
| `source_gone` | The repository was fetched and no longer has the skill at its path. The library copy, its local edits, its baseline and its source binding are kept. Point the skill at a replacement with `skills set-source` (see `suggested_sources`), keep the copy as a local skill with `skills set-source <skill> --local`, or retry `skills update <skill>` once upstream restores it. |
| `source_unreachable` | The repository did not answer: a network failure, a refused credential, a host's "not found" (which a private or renamed repository also gives), or a network clone that timed out. Its `error` holds the answer. Check the URL, credentials and connection, then retry `skills update <skill>`, use `skills set-source`, or keep the copy with `skills set-source <skill> --local`. |
| `failed` | This skill could not be refreshed. Read its `error` and correct the cause. Naming a website snapshot explicitly produces this outcome. |

The exit code describes the whole invocation.

| Exit | Meaning |
| --- | --- |
| `0` | Every requested skill was applied, merged, unchanged, skipped or pinned. |
| `1` | The command could not run, for example because the named skill was unknown. |
| `2` | The CLI rejected an argument or flag. Check the command's help. |
| `3` | At least one skill needs the owner. The full report array is already on stdout, including successful updates. |

Upstream exits `1` on failed skill updates. This fork uses `3` for per-skill
failures and holds, and keeps `1` for command-level errors.

`held_removals` takes precedence when an update would both remove and
overwrite files. Review both path lists before approving.

`skipped` is always present and is true only for a skill passed over: by
`--all`, an unrefreshable source or a skill already in a source state; named or
not, a local skill with no source folder.

**Source states persist.** Every row carries `update_status`, the skill's state
once the attempt is over; read it rather than inferring "up to date" from
`refreshed: false`. `source_gone` and `source_unreachable` stay until the owner
acts: a named `skills update <skill>` (it runs the full lookup again and ends the
state when it succeeds), `skills set-source`, or `skills set-source --local`. A
named update that fails for another reason (`failed`) keeps the state; only a
new answer about the source replaces it. Automatic update rounds skip a skill
already in a source state before contacting anything, and their log line counts
only the states the round itself finds (`source_gone=`, `source_unreachable=`).
`skills check` (`--force` included) and `update --all` print a row for every
skill: a pinned skill's row reports the pin (`outcome: "pinned"` from
`update --all`, `pinned: true` from `check`), and an unpinned skill already in a
source state is passed over with `skipped: true` (in `update --all` its
`outcome` names the state, so the run still exits `3`). A `skills check` that
cannot reach the repository reports `update_status: "source_unreachable"`. Only a complete inspection of the fetched
Git tree proves `source_gone`. A skill moved anywhere in it (at any depth), a
`SKILL.md` that cannot be read or is a symlink, any symlink when the skill is
found by its skills.sh id, a stored subpath that is not a plain relative path,
or a walk that could not finish all stay an ordinary, retryable `failed`. A
host's "not found" is `source_unreachable`. An update that started before
something else took the skill over (`set-source`, `--local`, a newer held
merge, or a newer update that recorded any answer, even at the same revision,
whether the app or the CLI ran it) records nothing and changes no file
(`failed`). A
pinned skill whose source is gone reports `outcome: "pinned"` with
`update_status: "source_gone"`. For a gone skill, `suggested_sources` lists the
watched upstreams (`skills watch`) it could be pointed at: `skills set-source
<skill> --git-url <git_url> --subpath <subpath>` (add `--branch <branch>` when
it has one). The gone location itself, however its URL or path is spelled, and
watches `set-source` would refuse (a local path or `file://` URL) are left out;
the same location on another branch is a suggestion.

The following row excerpts show how the existing fields identify affected
paths and reasons.

```jsonc
{ "name": "a", "outcome": "merged", "refreshed": true, "merged": ["SKILL.md"] }
{ "name": "b", "outcome": "pinned", "refreshed": false, "pinned": true }
{ "name": "c", "outcome": "held_removals", "refreshed": false, "held_back_removals": ["library: templates/mine.pptx"] }
{ "name": "d", "outcome": "held_overwrites", "refreshed": false, "held_back_overwrites": ["library: SKILL.md"],
  "held_back_reason": "local_changes" }
{ "name": "e", "outcome": "held_merge_conflict", "refreshed": false, "merge_conflicts": [{ "path": "SKILL.md", "kind": "text" }] }
{ "name": "f", "outcome": "source_gone", "update_status": "source_gone", "refreshed": false, "error": null,
  "suggested_sources": [{ "git_url": "https://github.com/you/fork.git", "subpath": "skills/f", "branch": null }] }
{ "name": "g", "outcome": "source_unreachable", "update_status": "source_unreachable", "refreshed": false,
  "error": "fatal: unable to access 'https://github.com/o/r.git/': The requested URL returned error: 403" }
```

- A held row (`held_back_removals`, `held_back_overwrites`, `merge_conflicts`)
  or a `pinned` row is **not a failure and not something to retry**: the skill
  is untouched and still on its old version. Show the user the paths and why.
- `held_back_removals`: the new version drops these paths (prefixed with where
  they live: `library`, or an agent key for a copy-mode deployment). Only the
  app can approve deleting them; there is no CLI flag, because only a person
  can say they are expendable.
- `held_back_overwrites`: the update would replace these locally changed
  files. `held_back_reason` is `local_changes` (`--all` or the automatic
  updater met a locally changed skill: offer `skills update <skill>`, which
  merges), `baseline_not_backfilled` (no baseline yet: `skills baseline
  rebuild <skill>` narrows the list to the real edits),
  `baseline_unrecoverable` (no baseline, and its revision is gone upstream, so
  a rebuild cannot help) or `baseline_suspect` (a library sync conflict on the
  skill is pending: resolve it first). For the last three every file the
  update would change is listed. Approving in the app takes upstream's version
  of those files once and records a new baseline; there is no CLI flag.
- `merge_conflicts`: see the next section.

### Resolving a held merge

The pending merge is kept outside the library (`<app data>/pending-merges/<id>/`,
not synced). Show the user each conflict and ask; never pick a side for them.

```bash
"$SM" --json skills merge status <skill>      # conflicts, choices so far, versions_dir per file
"$SM" --json skills merge resolve <skill> SKILL.md --take local      # keep mine
"$SM" --json skills merge resolve <skill> notes.md --take upstream   # take theirs
"$SM" --json skills merge resolve <skill> notes.md --file fixed.md   # supply resolved content
"$SM" --json skills merge apply <skill>       # finish the update with those choices
"$SM" --json skills merge abort <skill>       # drop it; the library was never touched
```

- `kind` is `text`, `binary`, `deleted_upstream`, `deleted_locally`,
  `added_both`, `base_gone` (the baseline revision is gone upstream, so its
  content cannot be had: choose a version) or `base_unavailable` (the baseline
  content could not be fetched now: update again later, or choose).
- `versions_dir` holds `<name>.mine.<ext>`, `<name>.theirs.<ext>` and, when
  known, `<name>.base.<ext>`. To hand-merge, edit a copy and pass it with
  `--file`; content that still has conflict markers is refused.
- A choice binds the exact two versions it was made for. If upstream moved or
  the library file was edited since, `merge apply` holds again and asks only
  about what changed.
- The app shows "N files merged automatically, M need a decision", with keep
  mine, take theirs, or open both versions for each file.

### Local changes

Against its baseline, every skill reads one of: `clean`, `changed`,
`baseline_unknown` (a git skill with no baseline yet), `baseline_suspect` (a
library sync conflict on it is pending, so its baseline may describe the other
device's content) or `untracked` (a local skill: no upstream, no baseline).
Treat `baseline_suspect` like `baseline_unknown`.

```bash
"$SM" --json skills status <skill>              # compact: deployed or installed+enabled agents + agents_omitted_count;
                                                # baseline {revision, origin, recorded_at, file_count};
                                                # local_changes {state, baseline_revision, files: [{path, state}]}
"$SM" --json skills status <skill> --all-agents # full agent table (agents_omitted_count: 0)
"$SM" --json skills list --modified    # only edited skills; rows gain local_change_count,
                                       # baseline_known and local_state
"$SM" --json skills diff <skill> --local   # the library copy against its baseline, file by file
```

- File states are `modified`, `added` (not in the baseline) and `deleted` (in
  the baseline, gone from the library).
- `local_change_count` is `null` when the baseline is not known: an unknown
  baseline is not "no changes".
- `diff --local` takes the baseline content from this device's cache, else
  fetches the baseline revision. When neither works, `entries` is `null` and
  `files` still lists the changed paths, with the reason in `message`.
- The app shows the same: a "Your changes" section in the detail panel, an
  "Edited" marker on the card, and a quieter "Baseline unknown" marker.

### Baselines and backfill

```bash
"$SM" --json skills baseline rebuild --all       # skills without a baseline
"$SM" --json skills baseline rebuild <skill>     # one skill, even if it has one
```

- Backfill fetches each skill's recorded source revision and rebuilds the
  manifest. It writes only the baseline files. The report counts `rebuilt`,
  `skipped`, `unreachable` and `failed`, and exits zero when some are
  unreachable. `unreachable` means the server no longer has that revision
  ("not our ref"): retrying will not help. `failed` is any other failure:
  retry later.
- `skipped` covers skills with no recorded source revision. After a backup
  clone every skill on the new device has none, so **run backfill on the
  original device**; the baseline files then travel with the library.
- Each rebuilt skill reports `differing_files`. Backfill trusts the recorded
  revision, which can be older than the content when another device updated
  the skill, so a large count is worth a look.

### Pin and review

**Pin** a git or skills.sh skill to hold it at the revision the user reviewed.
A pinned skill is still checked, but nothing moves it: `skills update <skill>`
refuses with a message naming `skills unpin`, and `--all`, the app's update
buttons and the automatic updater skip it and report it.

```bash
"$SM" --json skills pin <skill> --note "reviewed 2026-11"   # note is optional
"$SM" --json skills unpin <skill>
"$SM" --json skills list --pinned
"$SM" --json skills diff <skill>             # library copy against the latest source (= --upstream)
"$SM" --json skills diff <skill> --commits   # upstream commits since the baseline that touch the skill
```

- `status` reports `pin: { pinned, revision, pinned_at, note }` or `null`.
  `check` carries `pinned: true`; with `update_status: "update_available"` that
  reads "update available (pinned)".
- After `unpin` the next update is an ordinary one. Local and website skills
  have no upstream revision and cannot be pinned.
- `--upstream` returns `{ revision, entries: [{ relative_path, status,
  content_kind, original_text, updated_text, ... }] }`; `original_text` is the
  library copy.
- `--commits` returns `{ base_revision, base_from, remote_revision, subpath,
  reachable, message, commits: [{ sha, date, author, subject }], truncated }`,
  newest first, starting at the baseline revision (`base_from: "baseline"`),
  or the recorded source revision without one. `reachable: false` means the
  base revision is gone or no longer an ancestor; `message` says which. Not an
  error to retry.

### Change notes and patch export

Each locally changed file can carry a one-line reason. When the user asks why
a file was changed, or to record why, use these instead of a side file.

```bash
"$SM" --json skills changes <skill>     # files: [{ path, state, note, note_updated_at }]
"$SM" --json skills changes note <skill> refs/a.md "Windows paths"
"$SM" --json skills changes note <skill> refs/a.md --clear
"$SM" skills changes export <skill> > local.patch
"$SM" --json skills changes export <skill> --output local.patch   # prints a summary
```

- Only a file that differs from a known baseline takes a note. While the
  baseline is unknown or suspect, `note` is refused and stored notes are kept
  under `held_notes`.
- A note drops by itself once its file no longer differs from the baseline
  (reverted, or upstream caught up). It survives merges while the file still
  differs.
- The patch covers changed files only. Its paths start at the upstream
  repository root (`path_prefix` is the skill's directory there), so `git
  apply local.patch` works at the root of a checkout of `baseline_revision`.
  Each note is a `# <path>: <note>` line above its file's `diff --git` header.
- Export needs the baseline content (this device's cache, else a fetch). It
  fails with a message when neither works, when the baseline is unknown or
  suspect, or when there is nothing to export. Don't retry "revision is gone
  upstream".
- In the app: a note button per file in "Your changes", and "Export patch".

### Borrowed skills: watched upstreams and fork

For a skill that will never merge with a source again (a rewrite, or the
user's own skill that borrowed an idea), record where it came from as a
**watched upstream**. It is only checked for movement: nothing is fetched into
the library and nothing is merged. It works for any source type and does not
change the skill's own source.

```bash
"$SM" --json skills watch add <skill> --git-url owner/repo --subpath skills/x --note "lifted the retry loop"
"$SM" --json skills watch add <skill> --git-url https://github.com/o/r/tree/main/skills/x --revision <sha>
"$SM" --json skills watch list <skill> --check      # `moved` per entry; --check resolves the remotes first
"$SM" --json skills watch list --all [--moved]     # all watched skills across the library (read-only)
"$SM" --json skills watch seen <skill> <watch-id>   # "I have looked": moved clears
"$SM" --json skills watch remove <skill> <watch-id>
"$SM" --json skills fork <skill> --as <new-name>    # a local copy watching the original's git source
```

- Without `--revision`, `watch add` counts the current head as seen. With
  `--subpath`, only commits that change that directory count as movement. An
  unreachable upstream is reported in its entry's `check_error`.
- `--revision` is stored as the full lowercase commit id. A full id (40 or 64
  hex characters, any case) needs no lookup, so it also works while the
  upstream is unreachable. An abbreviated id is expanded against the commits
  the upstream's branches and tags point at, and refused when it names none of
  them or several: for an older commit pass the full id (`git rev-parse <sha>`
  in a clone prints it).
- `skills check` carries `watched_moved` for every skill (and `watched` when it
  watches something), so one `skills check --all` covers updates and borrowed
  sources.
- In the app, "Check all", a single skill's "Check for update" and the
  background auto-updater check watched upstreams too, and a skill card shows
  "Upstream moved" until the user marks it seen. An unreachable upstream never
  fails those checks. The detail panel's "Borrowed from" section can add and
  remove watches (adding needs the location reachable, since its current head
  counts as seen; use the CLI's `--revision` otherwise).
- `fork` refuses a name that is taken. The new skill is `local` with no source
  folder, tags, presets or deployments; the original is untouched. Content is
  copied byte for byte except the `name:` line of the `SKILL.md` frontmatter.
  The watch starts at the original's baseline revision (else its source
  revision); a local, imported or website original has no git source, so its
  fork watches nothing. `skills update --all` reports a fork with an error
  (`missing its original source path`), like any local skill with no source
  folder; that is expected.

### Local checkpoints and safe revert

`local` and `import` skills use checkpoint baselines (`fork-checkpoint.<skill_id>.json`) to track local edits, notes, patch export, and revert without touching git/skills.sh upstream baselines.

```bash
"$SM" --json skills checkpoint <skill> --dry-run
"$SM" --json skills checkpoint <skill> --note "reviewed local edits"
"$SM" --json skills checkpoint --seed-missing --dry-run
"$SM" --json skills checkpoint --seed-missing

"$SM" --json skills revert <skill> --dry-run
"$SM" --json skills revert <skill> --file SKILL.md --file refs/guide.md
"$SM" --json skills revert <skill>
```

- `skills checkpoint` refuses `git` and `skillssh` skills so their upstream 3-way merge baseline stays intact. `--seed-missing` initializes checkpoints for legacy `local`/`import` skills that do not have one yet.
- `skills revert` works for both checkpointed `local`/`import` skills (restoring the last checkpoint) and `git`/`skillssh` skills (restoring the upstream baseline). Always run `--dry-run` first and confirm before reverting. In-sync copy targets refresh automatically; diverged copy targets are skipped and reported in `skipped_diverged_targets` (omitted from JSON when empty).

### Across devices, and known limitations

Baselines, pins, watched upstreams and notes live in
`.skills-manager/fork-<baseline|pin|watch|notes>.<skill_id>.json` and travel
with the library through Git backup. Nothing is written inside a skill folder.
Never edit or delete these files by hand; removing a skill removes them.

- An edit made on one device survives an update on another: the second device
  reads the baseline from the synced file and fetches the base content it needs.
  On a device that received the library by clone, `skills check` reports
  `unknown` for a skill until it is updated there, because the recorded source
  revision does not sync (the baseline's does).
- When two devices change the same skill's pin, watches or notes at once, the
  later commit wins.
- When one device edits a skill while another updates it, the library sync
  reports a conflict, and until it is resolved the skill reads
  `baseline_suspect`: every update holds and notes are refused. Resolving it
  sets the baseline to match the content kept (keep local: this device's
  earlier baseline; use remote: the other device's; when that cannot be found,
  the baseline is dropped and reads unknown). The next update then neither
  loses the edit nor keeps stale upstream content.
- Pending merges (`<app data>/pending-merges/`) and the base-content cache are
  per device and do not sync.
- **A device running an upstream build of Skills Manager** keeps the fork files
  untouched, but its updates overwrite local edits and ignore pins, and a sync
  then carries the overwrite to the other devices (inferred). Its updates leave
  baselines stale, so upstream's changes read as local changes here until the
  next update on this build. Keep such devices out of a sync group that holds
  adapted skills.
- **First connect by clone.** When an existing library first clones a backup
  remote (or re-clones it), the remote's metadata stays and what only the local
  library has is merged in, file by file. A skill only the local library has
  keeps its library record, source, tags, baseline, pin, notes and watches. A
  local-only preset is kept, and a local preset whose name the remote already
  uses is merged into the remote's. Memberships that involve a local-only skill
  or preset come along. A skill present on both sides ends with the remote's
  record and state (a local baseline, pin, note or watch for it is not
  carried). One whose content differs stops the clone until the app sets the
  local copy aside. Local metadata that cannot be read stops the clone and
  leaves the library as it was. **An upstream build of Skills Manager still
  drops local-only skills on first connect:** their folders stay but lose
  their records. Connect such a device by cloning into an empty library.

## Remove

```bash
# Always preview first when removing more than one
"$SM" skills remove <skill> --dry-run

# --yes is required for the actual delete; --json mode does NOT auto-confirm
"$SM" skills remove <skill> --yes
```

Remove deletes the central-library copy, all synced targets across agents, and the DB row. It's not reversible without re-installing.

`--dry-run` fails where the real run fails: a ref that matches no skill, or more than one, makes the preview exit non-zero too, naming each ref it could not resolve.

## Deploy / Undeploy

```bash
"$SM" skills deploy <skill> --agent claude_code
"$SM" skills undeploy <skill> --agent codex
"$SM" skills deploy <skill-a> <skill-b> --agent codex --dry-run
"$SM" skills deploy <skill> --agent claude_code --agent codex
"$SM" --json skills status <skill>              # compact: deployed or installed+enabled agents + agents_omitted_count
"$SM" --json skills status <skill> --all-agents # full agent table (agents_omitted_count: 0)

# Unified targets: shared:user_agents (~/.agents/skills), Hermes profiles, WSL targets, projects
"$SM" skills deploy <skill>... --target shared:user_agents [--dry-run]
"$SM" skills deploy <skill>... --target <ref1> --target <ref2> [--category <rel_dir>] [--mode copy|symlink] [--force-overwrite-diverged] [--dry-run]
"$SM" skills undeploy <skill>... --target <ref1> --target <ref2> [--discard-unpushed-copy-edits] [--dry-run]
```

These commands change real managed deployments without deleting the central-library copy or changing preset membership. `skills enable/disable` are deprecated compatibility commands and do not change deployment; never use them.

`skills deploy` and `skills undeploy` require at least one explicit `--agent` or `--target` (`global:*`, `shared:user_agents` / `shared`, `instance:*`, `project:*`, `<agent>:<instance>`, or unique display name). `--category <rel_dir>` places skills inside a POSIX subdirectory on recursive targets (e.g. Hermes `mlops/evaluation`). On `--target`, deploying returns non-blocking `identity_warnings` when another skill on that target shares the same frontmatter `name:`; never pass `--force-overwrite-diverged` or `--discard-unpushed-copy-edits` without asking the user first. `skills status` also reports target rows left by a custom agent that is no longer registered, so stale deployments stay visible and can be cleaned with an explicit undeploy while the row exists.

### Audit skill identity collisions

```bash
"$SM" --json skills identity [--collisions-only]
```

Read-only audit of library-wide frontmatter `name:` collisions and folder-slug mismatches (`--collisions-only` retains duplicate frontmatter `name:` groups and clears `slug_name_mismatches` to an empty list).

## Legacy exclusive sync

```bash
# Sync current active preset to all enabled agents
"$SM" skills sync

# Preview the target list — safe, no writes
"$SM" skills sync --dry-run

# Switch the one legacy active preset, then sync
"$SM" skills sync --preset "Web Dev"

# Only sync to a single agent (useful when one agent's directory got out of sync)
"$SM" skills sync --tool claude_code
```

## Adopt skills installed elsewhere

When skills already live in an agent's directory (e.g. installed via `npx skills add` or manual `git clone`) but aren't in the central library, pull them in:

```bash
# Dry-run scan first — lists candidates without writing
"$SM" skills adopt ~/.claude/skills --dry-run

# Adopt everything found — each becomes source_type=local (can't auto-update from git)
"$SM" skills adopt ~/.claude/skills

# Adopt a single skill and pin it to a git source so `update` works later
"$SM" skills adopt ~/.claude/skills/react-best-practices \
  --git-url https://github.com/vercel-labs/agent-skills/tree/main/react-best-practices

# Or pass --git-subpath explicitly when the URL is just the repo root
"$SM" skills adopt ~/.claude/skills/react-best-practices \
  --git-url https://github.com/vercel-labs/agent-skills \
  --git-subpath react-best-practices

# Skill lives at the repo root? Pass an empty subpath
"$SM" skills adopt ~/.claude/skills/my-skill \
  --git-url https://github.com/me/my-skill --git-subpath ""
```

`adopt` auto-excludes anything already in the DB or already a sync target, so it's safe to re-run. `--git-url` requires either a URL with a subpath (`/tree/branch/path`) or an explicit `--git-subpath` — without that, future `update` would re-clone the wrong directory, so the CLI refuses to guess.

`--git-url` only applies at the moment of adoption, while the directory is still unmanaged. Once a skill is in the library, use `set-source` below.

## Re-point a skill at a git source

```bash
# Preview: resolves the source and reports whether content differs. It clones to
# a temp dir, but writes nothing to the library or the DB.
"$SM" --json skills set-source <skill> --git-url you/skills --subpath my-skill --dry-run

# A GitHub /tree/ URL carries the branch and subpath already
"$SM" skills set-source <skill> --git-url https://github.com/you/skills/tree/main/my-skill
```

This is how a `local` skill becomes git-backed so `update` works, and how a
skill pointed at the wrong repo gets corrected. It updates the row **in place**,
so the skill id survives and the tags, preset membership and per-agent
deployments keyed to it all stay intact.

- The flag is `--subpath` here, not `--git-subpath` — that one belongs to `adopt`. Pass `--subpath ""` when the skill is at the repo root, which must itself hold a `SKILL.md`.
- `--branch` overrides a branch encoded in the URL.
- The report carries `content_changed` — a single boolean, **not** a file list. It compares the new source against the hash currently recorded for the library copy, not a fresh hash of the directory on disk, so edits made inside the central copy afterwards do not register as a difference. When it is `false` the library copy is left untouched and those edits survive; copy-mode deployments are re-synced either way.

**`--force` is destructive, and nothing stands between it and the user's files.**
A content difference is refused without it. With it, the whole skill directory is
replaced — staged, swapped in, and the old copy deleted — so anything in the
library copy that the new source does not ship is gone. Unlike `skills update`,
this path has **no** `held_back_removals` or local-change check and never
merges: edited files are replaced too, nothing is withheld, and nothing asks. `--dry-run` cannot tell you which files are at stake, only that something
differs. Never pass `--force` on the user's behalf — report `content_changed:
true`, say that proceeding overwrites the library copy wholesale, and let them
decide.

### Keep the library copy as a local skill

```bash
"$SM" --json skills set-source <skill> --local --dry-run   # report only
"$SM" --json skills set-source <skill> --local
```

This is the way out of `source_gone` or `source_unreachable` when no other
source will do; the app's "Keep as local skill" button does the same. It works
on any git or skills.sh skill, in place: the id, name, library folder and its
files, deployments, presets, tags, notes and watched upstreams stay. What only
meant something against the old source goes: the source URL, branch, subpath
and revisions, the update status (now `local_only`), a held merge, the
baseline, and a pin (a pin holds a revision of that source). Nothing is fetched
and no file in the library copy changes. `--local` cannot be combined with
`--git-url`, `--subpath`, `--branch` or `--force`. The report carries
`previous_source_type`, `previous_source_ref` (without credentials, query or
fragment) and `previous_update_status`, so the old source can be restored with
`skills set-source --git-url` later.

The held merge, baseline and pin are removed only after the skill is saved as
local, first in the database and then in the library's synced metadata. If
the change cannot be saved, they were never touched and the skill stays the
git skill it was; run the command again. If the process is killed partway,
the next start of the app or the CLI picks it up. A skill the database
already saved as local reads as local meanwhile (unpinned, no held merge);
the start writes its synced record to match, and only then removes the files
left behind. A skill the database did not save stays the git skill it was. A
local skill whose synced record still names a source keeps those files,
because opening the library gives it that source back. Run on a skill an earlier
`--local` already made local, it finishes any cleanup that run left and
reports `previous_source_type: "local"`, instead of refusing. A skill kept
as local has no source folder: `check` and `update` pass it over
(`skipped: true`, `update_status: "local_only"`), and a device that syncs the
library takes it as local too, without the old URL.

## Unmanaged folders in the library

A folder at the library root that no skill record points at is invisible: not
listed, not updated, not deployed. It happens after a first connect by clone on
an older or upstream build, with a folder copied in by hand, or when a metadata
file was lost. `skills orphans` finds them; it only reads.

```bash
# Folders with no record, and nothing else. Never moves, deletes or writes anything.
"$SM" --json skills orphans

# Give one a record in place, as a new local skill (its files are not changed)
"$SM" --json skills orphans adopt <dir_name>

# Every listed folder that has a SKILL.md
"$SM" --json skills orphans adopt --all
```

- Left out of the list: `.git`, `.skills-manager`, every other dot-folder, the
  clone's set-aside folders and whatever the library's `.gitignore` ignores at
  the root. Folders the backup keeps out for their size are still listed.
- A folder without a `SKILL.md` is listed (`has_skill_md: false`) but adoption
  refuses it; add a `SKILL.md` or move it out of the library.
- The skill is named from its `SKILL.md` `name:`, else the folder name — the
  same rule the startup reindex uses, so the name sticks.
- This is not `skills adopt`: that copies skills in from agent directories;
  `orphans adopt` registers a folder already in the library, where it is.
- Each entry has a `kind`. `unmanaged` is the folder above. `staged`
  (`.X.staged-<uuid>`) and `backup` (`.X.backup-<uuid>`) are hidden copies an
  interrupted install or update left, with a `note` saying what to do; they are
  never adopted. Every start of the app or CLI first puts the only backup of a
  missing skill that has a record back as `X` (so the record survives), and
  removes staged folders and backups beside a live `X` once nothing in them
  has changed for an hour. Listed are the ones it would not decide: still
  recent, several backups of one missing skill, a backup no record names, or a
  folder it could not move or remove (a locked file). Never pick between
  several backups for the user: show them and let them say which is current.

**Say plainly what cannot be recovered.** The adopted skill gets a new id. The
folder's old id, source, baseline, pin, change notes and watched upstreams are
gone for good, and it starts with no tags, presets or deployments (an agent
directory may still hold an old copy or link of it). The adopt report carries
this as `cannot_recover`. To link it to git again use `skills set-source`
(above): the baseline is then upstream's **current** revision, not the one the
folder came from, so which changes were local can no longer be told apart.
set-source refuses when the folder differs from upstream and `--force`
replaces the folder with upstream's copy, so run it with `--dry-run` first and
let the user decide. Afterwards, `skills diff --upstream <skill>` compares the
skill with upstream.

In the app, the skills view shows "N folders in the library are not managed"
when there are any, with a list that adopts one at a time and the same warning.

## Tag

```bash
"$SM" skills tag add <skill> web frontend
"$SM" skills tag remove <skill> frontend
"$SM" skills tag set <skill> web frontend
"$SM" skills tag rename frontend web
"$SM" skills tag delete obsolete --dry-run
"$SM" skills tag delete obsolete --yes
"$SM" skills tag list <skill>   # tags on one skill
"$SM" skills tag list           # all distinct tags
"$SM" --json skills tag migrate-facets --dry-run                    # preview facet:value migration + redundant source-pack drops
"$SM" --json skills tag migrate-facets [--drop-profile-tags]        # apply atomically under RepoLock
```

Useful organization & curation queries (all read-only, zero-footprint):

```bash
"$SM" --json skills list --untagged
"$SM" --json skills list --no-preset
"$SM" --json skills list --dormant              # 0 active deployments across all target kinds AND 0 presets
"$SM" --json skills list --pack <pack-key>      # canonical pack_key or unique pack label
"$SM" --json skills list --grade <A|B|C|D|F|ungraded|stale>
"$SM" --json skills list --watched              # has watched upstream(s)
"$SM" --json skills list --watched-moved        # watched upstream moved
"$SM" --json skills list --facet <domain|workflow|origin|custom|unfaceted|facet:value>
"$SM" --json skills list --sort <name|updated|grade|hermes-used|dormant>
"$SM" --json skills list --tag frontend
"$SM" --json skills list --preset "Web Dev"
"$SM" --json skills list --scope all          # all | global | instance | project
"$SM" --json skills list --uncheckpointed     # local/import skills unseeded or with uncheckpointed edits
"$SM" --json skills list --deployed-to codex  # agent key, target id, hermes:profile:<name>, or project
```

Each `skills list` and `skills status` JSON entry includes `pack_key`, `pack_label`, `pack_kind`, `dormant`, `in_any_preset`, `curation_note`, `evaluation` / `evaluation_summary`, `watch`, and read-only `hermes_usage`. `skills status` defaults to compact agent output (`deployed || (installed && globally_enabled)`) with `agents_omitted_count`; pass `--all-agents` for all agents.

## Packs & Curation Notes

Canonical **packs** group library skills by normalized source (`repo:<host>/<owner>/<repo>`, `site:<host[:port]>`, `path:<dir>`, `local:import`, `local:folder`, `unknown`). Portable **curation notes** live as flat residual files in `.skills-manager/` (`fork-curation-note.<skill_id>.json`, `fork-pack-note.<hash>.json`, `fork-preset-note.<preset_id>.json`), separate from local-diff change notes (`fork-notes.*`).

```bash
# Inspect, deploy, and clean up canonical packs
"$SM" --json packs list [--dormant-only]
"$SM" --json packs show <pack-key>
"$SM" --json packs deploy <pack-key> --target <target-ref>... [--mode auto|symlink|junction|copy] [--category <rel-dir>] [--force-overwrite-diverged] [--dry-run]
"$SM" --json packs remove-dormant <pack-key> [--dry-run]   # skips deployed, in-preset, and pinned skills; preserves fork-pack-note

# Portable curation notes (1..=4000 chars)
"$SM" --json notes list [--scope skill|pack|preset]
"$SM" --json notes get <skill|pack|preset> <ref>
"$SM" --json notes set <skill|pack|preset> <ref> "<text>" [--dry-run]
"$SM" --json notes clear <skill|pack|preset> <ref> [--dry-run]
"$SM" --json notes prune-packs [--dry-run]                 # remove pack notes whose pack has 0 live skills
```

Always pass `--dry-run` first for `packs deploy`, `packs remove-dormant`, `notes prune-packs`, and `skills tag migrate-facets` — the library inspection verbs (`skills list/status/show/identity`, `skills watch list` without `--check`, `targets list/effective-load`, `presets list/tree/drift/suggest-bindings`, `packs list/show`, `notes list/get`) and `--dry-run` previews open the selected library read-only with zero writes to it (non-library commands such as `repo status` use the standard app base initializer).

Evaluate: `skills evaluate <skill> [--evaluator skill-judge] [--agent claude_code|codex] [--model <m>]` runs a paid agent review (about $1, a few minutes; ask first), and `skills evaluations <skill>` lists stored runs newest first with `stale: true` once the skill changed. When using `--agent codex`, Skills Manager runs `codex exec` with `--ephemeral --ignore-rules --ignore-user-config --disable apps` so user MCP servers, plugins, and hooks stay isolated; it forwards an OpenAI top-level `model` from `$CODEX_HOME/config.toml` when `--model` is omitted (and `[windows] sandbox` on Windows), and fails closed if `$CODEX_HOME/config.toml` sets a non-default custom `model_provider` (which cannot be loaded under `--ignore-user-config`).

Each run records the upstream revision it judged: `source_revision` (the commit its files came from), `baseline_revision` (the skill's baseline then) and `upstream_revision` (where upstream is now; it differs from `source_revision` once the skill has moved on). `subject` is `library` for the library copy and `incoming` for an update evaluated before applying it.

Evaluate an update before applying it: `skills evaluate <skill> --incoming` judges the version `skills update <skill>` would install (upstream's head, with local changes merged as the update would merge them), staged outside the library and removed afterwards. The library, its git status and the skill's record do not change. It prints the run (the v1 `result`, `subject: "incoming"`, `source_revision` = the incoming commit) plus `incoming` (`revision`, `installed_revision`, `merged`, `kept_local`, `conflicts`: files an update would hold, judged as upstream ships them) and `latest_library`, the newest successful run of the current copy, to compare with. It is a paid run like any other: ask first. The run is kept in `skills evaluations` but never becomes the skill's badge; once the update is applied it stops reading `stale`.

## Presets

Presets are composable (`preset_includes` monotonic DAG, cycle-checked, portable across devices in `.skills-manager/fork-preset-includes.<id>.json`) and can be declaratively bound to any deployment target (`global:<agent>`, `shared:user_agents`, Hermes named profiles, WSL instances, or registered project directories) with per-target skill exclusions (strictly device-local in SQLite).

```bash
# Inspect presets & composition DAG (read-only)
"$SM" --json presets list
"$SM" --json presets show "Web Dev"              # direct_skills, inherited_skills + provenance, bound_targets
"$SM" presets tree                               # full composition DAG (direct/effective counts, bound targets)
"$SM" presets tree "Web Dev"

# Organize presets & composition
"$SM" presets create "Web Dev" --description "Frontend work"
"$SM" presets update "Web Dev" --name "Frontend"
"$SM" presets delete "Old" --dry-run             # shows parent_presets & bound_targets impacted
"$SM" presets delete "Old" --yes                 # (--force alias also accepted)

"$SM" presets add-skill <preset> <skill>...
"$SM" presets remove-skill <preset> <skill>...
"$SM" presets include <preset> <child-preset>... [--dry-run]
"$SM" presets uninclude <preset> <child-preset>... [--dry-run]
"$SM" presets extract-core "persona-core" --from <p1> <p2>... [--min-overlap N] [--dry-run]

# Declarative preset-to-target bindings, exclusions, drift & additive reconcile (device-local)
"$SM" presets bind <preset> --target <target-ref>... [--sync] [--dry-run]
"$SM" presets unbind <preset> --target <target-ref>... [--keep-deployed] [--dry-run]
"$SM" presets exclude <skill> --target <target-ref>... [--reason "..."] [--sync] [--dry-run]
"$SM" presets unexclude <skill> --target <target-ref>... [--sync] [--dry-run]
"$SM" --json presets drift [--target <target-ref>... | --preset <preset>]
"$SM" presets sync [--target <target-ref>... | --preset <preset> | --all] [--prune-extras] [--impact] [--dry-run]
"$SM" --json presets suggest-bindings [--target <target-ref>...] [--apply] [--dry-run]

# One-shot additive deploy / undeploy (resolves effective composed skills; supports --agent and --target)
"$SM" presets deploy <preset>                    # all enabled coding agents
"$SM" presets deploy <preset> --agent codex
"$SM" presets deploy <preset> --target shared:user_agents --dry-run
"$SM" presets undeploy <preset> --agent claude_code
"$SM" presets undeploy <preset> --target <target-ref>... [--dry-run]
"$SM" presets undeploy <preset>                  # every agent with target rows for this preset
"$SM" --json presets status <preset> [--agent <key> | --target <target-ref>...]
```

- **Additive reconcile by default:** `presets sync` deploys `missing` skills and undeploys `excluded_present` skills while preserving `ad_hoc_extra` deployments, `disabled_dir` entries, and `foreign_replaced` slots untouched. Pass `--prune-extras` only when explicitly asked to remove ad-hoc skills (still respecting unpushed copy-edit safety unless `--allow-discard-copy-edits` is passed). Pass `--impact` to include Effective Load surface token/shadow previews. `--target`, `--preset`, and `--all` are mutually exclusive scope selectors.
- **Zero-footprint read-only & `--dry-run`:** `presets list`, `show`, `tree`, `preview`, `status`, `drift`, `current`, `suggest-bindings` (without `--apply`), and every `--dry-run` preset command (including projected reconcile previews on `bind`/`exclude`/`unexclude --sync --dry-run`) run strictly read-only with zero `.skills-manager.lock`, WAL, or disk mutations.
- **Deprecated legacy active-preset commands:** `presets current` returns `{"active": null, "deprecated": true, "replacement": "presets drift"}` in `--json` mode. `presets apply` and `presets deactivate` are deprecated compatibility shims (emitting a stderr deprecation notice, serialized under `RepoLock`, and leaving `active_scenario` empty); use `presets bind --sync` / `presets unbind` instead.
- Preset create/update/delete, add-skill/remove-skill, and include/uninclude/extract-core are organization-only operations; they never deploy or undeploy target files until you run `presets sync` or `presets deploy`.

## Projects

A project must be registered before any project command touches it. `<project>` is an id, the project's path (any spelling; `.` works when you are in it), or its exact name.

```bash
"$SM" --json projects list                     # registered projects; path_exists=false means the folder is gone
"$SM" projects add .                           # register the current repo (creates .claude/skills and .claude/skills-disabled)
"$SM" --json projects show .                   # agent directories (with shared_by) and the skills found in them
"$SM" --json projects show . --agent codex

"$SM" projects deploy . <skill>... --agent claude_code --dry-run
"$SM" projects deploy . <skill>... --agent claude_code
"$SM" projects deploy . --preset "Web Dev" --agent claude_code --agent codex

"$SM" projects undeploy . <skill>... --agent claude_code --dry-run
"$SM" projects undeploy . <skill>...           # every agent directory in the project

"$SM" projects import . <relative_path> --agent claude_code --dry-run
"$SM" projects import . <relative_path> --agent claude_code

"$SM" projects remove . --dry-run              # unregister only; files stay
```

- `deploy` needs at least one `--agent`, and the agent must be installed and enabled. Re-running it is safe: a target that already holds this skill reports `already_deployed` with its `sync_status`.
- Several agents can read one project directory (`.agents/skills` is read by Cline, Warp, GitLab Duo and others). Any of their keys works; `shared_by` in the output says who else sees the change, and `agent` is the key the directory is filed under.
- `undeploy` only removes copies that match a library skill. A skill that exists only in the project (`sync_status: project_only`) is never removed by the CLI; tell the user to delete it in the app if they want it gone.
- `import` takes the `relative_path` that `projects show` reports. `action` is `create` (new library skill), `overwrite` or `unchanged`.
- If a project path no longer exists (`path_exists: false`), `deploy`, `undeploy` and `import` are refused. Ask the user whether it moved; do not `projects add` a new path on their behalf. `projects remove` still works to unregister it.
- `projects show` also reports `overlaps` (global + project duplicates for the same agent), `name_collisions` (multiple skills in the project declaring the same frontmatter `name`), and per-skill `deployment_id` + `exact_sync_state` (`in_sync`, `target_edited`, `library_ahead`, `diverged`, `diverged_no_base`, `missing`, `foreign_replaced`). When `--agent <key>` is passed, overlaps and collisions are filtered to that agent.
- Project commands cannot be combined with `--skills-root`.

## Targets, Sync Inbox, and Two-Way Sync

Unified deployment targets cover global agent folders, discovered Hermes named profiles, explicit custom/WSL instances, and registered project directories. All mutation subcommands support `--dry-run` with zero disk or SQLite side effects.

```bash
# Unified targets, effective load, discovery, pointer reconciliation & broken-link cleanup
"$SM" --json targets list [--kind global|shared|instance|project|linked] [--include-hidden]
"$SM" --json targets effective-load [<surface_id>] [--project <ref>] [--no-vendor-tiers] [--only-issues] [--include-hidden]
"$SM" --json targets discover [--hermes] [--wsl] [--dry-run]
"$SM" --json targets reconcile [--target <ref>] [--dry-run]
"$SM" --json targets clean-broken <entry_id> [--dry-run]
"$SM" --json targets scan [--target <ref>] [--no-discover-hermes] [--dry-run]
"$SM" --json targets add-instance --agent hermes --name profile:work --path <skills_dir> [--display-name <label>] [--sync-mode copy|symlink] [--dry-run]
"$SM" --json targets auto-link <target> on|off [--dry-run]
"$SM" --json targets link-identical [<target>] [--dry-run]
"$SM" --json targets convert-to-symlink <deployment_id> [--dry-run]
"$SM" --json targets convert-to-symlink <target> --skill <skill> [--dry-run]
"$SM" --json targets forget-deployment <deployment_id> [--keep-inbox] [--dry-run]

# Unmanaged skill review queue (Sync Inbox)
"$SM" --json inbox list [--target <ref>] [--include-bundled] [--include-ignored]
"$SM" --json inbox adopt <entry_id> [--name <slug>] [--link | --copy] [--dry-run]
"$SM" --json inbox ignore <entry_id> [--external-owned] [--dry-run]

# Exact 5-state two-way sync for copy-mode deployments
"$SM" --json sync status [<deployment_id> | --target <ref>]
"$SM" --json sync pull <deployment_id> [--force] [--dry-run]
"$SM" --json sync push <deployment_id> [--force] [--dry-run]
"$SM" --json sync merge <deployment_id> [--keep-library <rel>...] [--keep-target <rel>...] [--dry-run]
```

- **Effective load, discovery & pointer hygiene:** `targets effective-load` is strictly read-only and reports exact loaded/shadowed/duplicate/DMI-hidden/broken entries, read-set precedence, token budget estimates, and remediation hints (`--no-vendor-tiers` hides plugins/synced/`.system`; `--only-issues` filters entries while keeping full counts and budget). `targets discover` defaults to local `--hermes` when neither flag is passed; `--wsl` is opt-in and strictly non-waking (inspects only running WSL distros, never wakes stopped distros). `targets reconcile` checks live pointers for `foreign_replaced`, `missing`, and `broken_link` drift without full scans; `targets clean-broken <entry_id>` removes only a verified unmanaged dangling link after `--dry-run` preview.
- **Observe-first & WSL safety:** Hermes profiles and WSL UNC targets stay copy-safe by default; WSL UNC paths always stay in copy mode (`--link` and `convert-to-symlink` are refused) and stopped WSL distributions are skipped without waking them.
- **Bundled skills:** Stock vendor-bundled skills stay hidden from `inbox list` unless `--include-bundled` is passed. Edited bundled skills appear in the inbox and adopt as copy-tracked forks only (never symlinked in place).
- **Two-way sync safety:** `sync pull` and `sync push` only fast-forward without `--force`; ask the user before passing `--force` on `diverged`, `diverged_no_base`, or opposite-ahead states. `sync merge` stages atomically, writes zero conflict markers to disk, and exits non-zero listing unresolved conflicts until each is resolved with `--keep-library <rel>` or `--keep-target <rel>`.

## Does anything need the owner? `health`

`health` gives one report on whether anything needs the owner. It covers
skills that are held or stuck in a source state, the backup, the last
successful contact with each remote, the automatic update rounds, and an old
`~/.agent-skills` library still being taken in. The app's Health page shows
the same report.

```bash
"$SM" --json health                 # what is on record; contacts no remote
"$SM" --json health --check         # check the skill sources and the backup remote first
"$SM" --skills-root <path> --json health   # the library at <path>
```

- **Offline by default.** Without `--check` the command reads only what is on
  record and contacts nothing, so it is cheap to run at any time.
- **`--check`** first checks every skill that has a source and is not already
  in a source state, pinned skills included, as `skills check --all --force`
  does. Each branch of a Git or skills.sh repository is read once for all
  the skills installed from it: one lookup of its head (`ls-remote`), then,
  only when the head moved and skills installed from its folders must be
  compared with it, one fetch of the objects that comparison needs. Skills
  of one repository on two branches make two such reads. Each local or
  imported skill is compared with its
  source folder. Then, when a backup remote is set up, it fetches from that
  remote's fetch address. Skills in `source_gone` or `source_unreachable` are
  left for a named `skills update`, and watched upstreams are not read. A
  check records what it finds on each skill and
  each contact. It changes no skill files, pins or local edits, and pushes
  nothing. It needs the network and can take a while.
- **`--skills-root <path>`** reports on that library. Its skills, holds,
  rounds and remote contacts are kept in its own namespaced state folder, as
  for every other command.

| Exit | Meaning |
| --- | --- |
| `0` | Nothing needs the owner. |
| `1` | The report could not be made, for example because the library database could not be opened. |
| `2` | The CLI rejected an argument or flag. |
| `3` | Something needs the owner. The whole report is already on stdout. stderr says how many groups of skills need the owner, how many checks could not be recorded, and whether the backup or the old library does. |

With `--json`, stdout holds one object. On exit `3`, stderr also carries
`{"ok": false, "code": "COMMAND_FAILED", "message": "Owner action required: ..."}`.
Read the report from stdout, not from that envelope. The following excerpt
shows the report's shape; `...` stands for an RFC 3339 time or a field left
out.

```jsonc
{
  "generated_at": "2026-12-14T10:00:00+00:00",
  "checked": false,                    // true after --check
  "needs_owner": true,
  "updates": {
    "total": 6, "needs_owner": 4,      // skills, and those that need the owner
    "counts": { "up_to_date": 1, "pinned": 1, "held_overwrites": 1, "source_unreachable": 3, ... },
    "groups": [{
      "id": "source_unreachable:<repository key>:<error digest>",
      "cause": "source_unreachable",
      "repository": { "key": "<repository key>", "url": "https://github.com/team/skills" },
      "error": "fatal: unable to access ...: 403",   // stated once for the group
      "since": null,                     // when a hold began; null for failures
      "last_checked_at": "...", "next_retry_at": "...",
      "actions": ["retry", "point_at_another_source", "keep_local", "pin"],
      "skills": [{ "id": "...", "name": "a", "source_type": "git", "hold": null }]
    }],
    "pinned_in_source_state": [{
      "id": "...", "name": "p", "source_state": "source_gone",
      "suggested_sources": [{ "watch_id": "...", "git_url": "https://github.com/fork/skills.git", "subpath": "skills/p", "branch": null,
                              "location_unverified": false, "subpath_unverified": false, "branch_unverified": false }]
    }],
    "unrecorded_checks": []              // checks whose outcome could not be saved
  },
  "backup": {
    "configured": true, "needs_owner": true, "status": "push_failed",
    "remote_url": "https://github.com/me/backup.git", "branch": "main",
    "last_successful_push": "...", "last_failed_push": "...", "consecutive_push_failures": 2,
    "commits_waiting": 2, "last_error": "remote: Repository not found.",
    "credential_source": "stored_token", "last_contact_at": "...", "last_contact_succeeded": false,
    "prefer_stored_token": true, "fetch_error": null,
    "actions": ["open_backup"]
  },
  "remotes": [{
    "scope": "source", "role": "fetch", "key": "<repository key>", "url": "https://github.com/team/skills",
    "skill_count": 3, "last_successful_contact": null, "credential_source": null,
    "consecutive_failures": 3, "last_failure_at": "...", "retry_after": "..."
  }],
  "automatic_rounds": {
    "enabled": true, "interval_secs": 21600, "applies_updates": true, "last_run_at": "...",
    "last_round": { "finished_at": "...", "counts": { "checked": 5, "skipped_held": 1, ... } },
    "next_due_at": "...", "repositories_backing_off": 1
  },
  "legacy_adoption": null              // or { "legacy_root": "...", "skills_left": ["foo"] }
}
```

- **States.** `counts` lists all twelve states, including the ones at zero.
  Seven states need the owner: `held_removals`, `held_overwrites`,
  `held_merge_conflict`, `held_back`, `source_gone`, `source_unreachable` and
  `failed`. Each name matches the update outcome that leaves a skill in that
  state (see [Reading an update report](#reading-an-update-report)).
  `held_back` means the skill is held, but what held it is no longer known.
  A local or imported skill whose source folder is missing (`source_missing`)
  is `failed`; a local skill that never had a source folder is `skipped` and
  needs nothing. A source state on record (`source_gone`,
  `source_unreachable`) outranks an older hold.
- **Groups.** A group holds the skills from one repository that need the
  owner for one cause and, for failures, with one error, stated once: the
  same cause with two different errors is two groups. `since` says when a
  hold began and is `null` for failures; `last_checked_at` says when a skill
  of the group was last checked. `next_retry_at` says until when automatic
  reads leave the repository alone. Local skills have `repository: null` and
  offer only `retry` and `point_at_another_source`.
- **Holds.** A held skill's `hold` has the `remote_revision` it was held at,
  when known, and `held_at`. Rounds skip it (`skipped_held`) until the remote
  moves past that revision, whether an automatic round (`automatic: true`) or
  a named update (`automatic: false`) held it. A named update held over a
  merge conflict is skipped the same way until the merge is applied or
  aborted.
- **Actions** map to commands. `retry` is `skills update <skill>`, which
  imports a local or imported skill again from its source folder.
  `point_at_another_source` is `skills set-source <skill> --git-url ...`; use
  the skill's `suggested_sources` when it has them. A suggestion is a watched
  upstream on record, not one known to still have the skill. Its `git_url`
  is shown without credentials or query; the app points the skill at it by
  `watch_id`, so the address kept with the watch is used. An older version
  may have kept a tree link's query or fragment with a watch's folder or
  branch; those are shown cut at the first `?` or `#`, with
  `location_unverified: true` and `subpath_unverified` or
  `branch_unverified` saying which. The owner confirms each one shown cut,
  or replaces it, first: replacing one confirms nothing about the other,
  and neither does typing another address over the suggestion's. The app
  asks about the suggestion the form was filled from, a folder shown empty
  included, and never about another watch that happens to show the same.
  A suggestion the skill no longer watches is refused, confirmed or not,
  whether it is the one chosen or the one the form was filled from.
  The plain output names the folder and the branch it asks about. A fork of
  a skill whose recorded folder or branch has a `?` or `#` watches it the
  same way. `keep_local` is `skills set-source <skill> --local`. `pin` is `skills pin <skill>`. `open_backup` is
  the app's Backup page. Ask the owner before you take any of them on their
  behalf.
- **Pinned skills** count as `pinned` even when their source is gone or
  unreachable, and do not need the owner. `pinned_in_source_state` lists them
  with their `suggested_sources`, so the source state is not lost.
- **Unrecorded checks.** `unrecorded_checks` lists skills that `--check`
  checked but whose outcome could not be saved, with the error. The record
  still says what an older check found, so they need the owner.
- **Backup.** A backup that is not set up (`configured: false`) needs
  nothing. A configured backup needs the owner when its last push failed,
  when it has nowhere to push to (`no_upstream`, `detached` or
  `unrelated_histories`), when its status cannot be read (`status:
  "unknown"`, with the reason in `last_error`), and when `--check` could not
  fetch from it (`fetch_error`). `commits_waiting` is `null` when the
  remote's tip has never been seen. `credential_source` is the source that
  answered at the last contact: `stored_token`, `credential_helper`,
  `ssh_agent` or `none`. `last_contact_succeeded` says whether that contact
  worked. `prefer_stored_token: true` says pushes offer the token stored in
  Skills Manager first, then the system credential helpers.
- **Remotes.** The backup remote has a row for origin's fetch address
  (`role: "fetch"`) and one for each push address of its own (`role:
  "push"`), or a single row (`role: "fetch_and_push"`) when it pushes where it
  fetches. Each repository that skills are installed from has a row with
  `role: "fetch"`. `last_successful_contact` is kept from any successful
  read or push, or a push's credential check that got in, whether the app,
  the CLI or an automatic round made it; its `credential_source` is that same
  contact's. The backup's rows carry no push failures
  (`consecutive_failures: 0`, `last_failure_at: null`): the push history is
  the branch's, not one address's, so only the `backup` object has it. On a
  source row they count the repository's failed reads, and `retry_after` is
  set while automatic rounds back off it.
- **Rounds.** `interval_secs` is `null` when automatic updates are off.
  `last_round.counts` are the counts the last finished round recorded.
- **Old library.** `legacy_adoption` is set, and needs the owner, while the
  old `~/.agent-skills` library (`legacy_root`) is still being taken in:
  some of it could not move yet, or skills still name it, by their folder
  or by the local folder they were taken from, however the path is spelled
  (`skills_left`, by name). A folder stays there while the library already
  has one of the same name, or while another program holds a file in it.
  Each start of the app or the CLI moves in what it can. Until all of it is
  in, the skills are not reindexed from the sync metadata, a backup pull,
  restore, clone or conflict resolution refuses before it changes the
  library, no metadata write deletes or replaces a sync record the
  database has not read yet or makes a partial set of records look whole
  (the presets' members alone count as part of one), and a skill whose
  folder is still in the old library keeps that folder. The owner's own
  edits still hold: a skill's tags or source, a deleted skill, and every
  preset change are kept beside the database, laid over the skill's record
  field by field in whatever file holds it, and laid over what the next
  reindex reads, so neither a record not read yet nor one that arrives
  later takes them back. A skill that moves in is in only once it has a
  sync record: while another record names its folder, or is kept in the
  file its record would be written to (however the name is cased), it
  stays in `skills_left`. A folder counts as moved in only while it holds
  what moved, or what its skill's content hash says: one made later at the
  same path, at any depth, or put in the place of the one that moved, a
  link pointed elsewhere included, is not. A move an earlier version was
  making is finished only while what it was moving is unchanged; until
  then the start names it and leaves it. A skill moved in by an earlier
  version keeps the old path until its folder here matches its content
  hash, at any later start, or, without one, its name, and no other
  unclaimed folder has that name or cannot be read. Ask the owner how to
  settle a name clash; never move or delete either folder for them. The old
  database, its WAL and SHM files and its `.secret.key` move in together
  before the library opens, the database first and the key last, each one
  only while it holds what it held when the move began: a start that finds
  one of them missing from both libraries, changed since, about to land on
  a file already there, or another database file in the library that is
  not one of them, refuses to open and names the file. So does a start
  that finds, where the old library was, a folder holding none of a
  database an earlier version had begun moving, or only a key that does
  not open the database's settings. Ask the owner to put it back or move
  the other aside.
- URLs and errors in the report never carry credentials.

## Health check

When sync misbehaves or a command errors in a confusing way:

```bash
"$SM" --json repo status   # base dir, skill / preset counts, active preset
"$SM" --json agents list  # detected agents and their target paths
"$SM" agents enable codex
"$SM" agents disable claude_code
```

`repo status` and `agents list` are read-only and are the first checks for "why isn't this skill showing up in Cursor" questions. `agents disable` is a real mutation: it removes every managed deployment for that agent. `agents enable` makes the agent globally available again and re-syncs the legacy active preset, if one exists; use explicit skill or preset deployment afterward when the requested state is additive.

Use `agents disable <agent>` when the user wants the whole Agent integration turned off or wants every managed skill removed from it. If they only want one skill or preset removed while keeping the Agent available for future deployments, use `skills undeploy` or `presets undeploy` instead.

## Typical workflows

### "Find me a skill for X" / "Install a skill that does X"

1. `skills search "X" --limit 5` — show the top 1–3 hits with install counts and source.
2. If a clear winner: `skills install <install_ref>`.
3. If ambiguous: ask the user to pick.
4. Deploy it to the agent(s) the user requested with `skills deploy`.
5. `skills status <name>` to confirm the library and deployment state.

### "What skills do I have?"

```bash
"$SM" --json skills list
```

The `preset_ids`, `presets`, `deployed_to`, `tags`, and `source_type` fields are usually the most informative. The legacy `enabled` field is not deployment state.

### "Add skill X to this repo for Claude Code"

1. `projects show .`. If it says the project is not registered, run `projects add .` (tell the user it creates `.claude/skills`).
2. `projects deploy . X --agent claude_code --dry-run`, then the same without `--dry-run`.
3. If X is not in the library yet, install it first (`skills install`), without deploying it globally unless asked.

### "Save the skill I wrote in this repo to my library"

1. `projects show .` and find its `relative_path` and `agent`.
2. `projects import . <relative_path> --agent <agent> --dry-run`. If it is refused, report the paths (see the refusal table above).
3. Run it without `--dry-run`.

### "Pull in the skills already installed in my agent directories"

1. `skills adopt ~/.claude/skills --dry-run` (and any other agent dirs the user mentions) — show the candidate list.
2. After user confirms: `skills adopt ~/.claude/skills`.
3. For any adopted skill where the user knows the original repo, restore the update link with `skills set-source <skill> --git-url ... --subpath ...`.

### "Update everything"

```bash
"$SM" skills check --all     # see what has upstream changes
"$SM" skills update --all    # apply
```

Report each skill's `outcome`, including on exit `3`. Leave pins in place unless the user asks to unpin. For held skills, list the paths and explain the reason (see [Reading an update report](#reading-an-update-report)). For a skill held by `--all` with `held_back_reason: "local_changes"`, offer a named `skills update <skill>` to merge its edits.

### "Does anything need me?" / "Is my library healthy?"

1. Run `"$SM" --json health`. On exit `0`, tell the user nothing needs them.
2. On exit `3`, report each group from `updates.groups`: its cause, its repository, its error (once) and its skills. Offer the group's `actions`. Report `updates.unrecorded_checks` when there are any, and the backup when `backup.needs_owner` is true.
3. Run `health --check` only when the user wants fresh answers from the remotes. Tell them first that it contacts the source of each skill not already in `source_gone` or `source_unreachable` (per repository and branch, one head lookup, plus one fetch of objects when the head moved and installed folders must be compared; watched upstreams left out) and the backup remote, if one is set up.

## Pitfalls

- **Install succeeded but skill doesn't appear in the agent** → install defaults to library-only. Use `skills deploy <skill> --agent <key>`.
- **Preset membership changed but agent files did not** → membership is organization only. Follow with `presets deploy` or `skills deploy` when the user also asked to make it visible.
- **No active preset** only affects legacy `skills sync` without `--preset` and `skills install --sync`, which fail and name the flag that takes a preset; additive deploy commands do not require one. An active mark that names a deleted preset counts as none in `presets current`, `repo status` and every command. Deleting or deactivating the active preset leaves none active.
- **Adopted skills can't be `update`d from git** → `npx skills add` and manual `git clone` don't leave source metadata, so adopt has to treat them as `local`. Re-point them with `skills set-source`. Do **not** reach for `adopt --git-url` here: adopt only ever creates new library entries, so on an already-adopted skill it refuses with `--git-url requires exactly one adoptable skill, found 0` (the `--dry-run` refuses the same way). Do **not** remove-then-reinstall either — that drops the skill id, and with it the tags, preset membership and every per-agent deployment.
- **Deployed into a project but `skills status` does not show it** → expected. Project deployments are read with `projects show`.
- **`projects ...` says "project not registered"** → run `projects add <path>` only if the user wants that folder managed.
- Use `--dry-run` before bulk remove, tag delete, preset delete, deploy, or undeploy operations, including the `projects` ones. Use `check` before `update`.
