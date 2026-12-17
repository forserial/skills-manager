//! sm-awi: a snapshot restore and "Use remote" read the tracked files that Git
//! does not compare with the disk, and a failed restore rolls back by tree id
//! and never over a tree that Git left alone.

use super::commit_step_tests::{commit_of, install_pre_commit_hook};
use super::local_only_files_tests::{
    delete_on_b, device_with_a_conflict, edit_on_b, library_files, move_and_edit_on_b, read_file,
    resolve, stopped_restore, stopped_use_remote, write_file,
};
use super::*;

const FLAGS: [&str; 2] = ["--assume-unchanged", "--skip-worktree"];

/// How an edit to a flagged file looks to Git.
#[derive(Debug, Clone, Copy)]
enum Edit {
    /// A new size: `read-tree` notices, and refuses or overwrites the file.
    Resized,
    /// The same size and time, with Git told to trust them: nothing notices.
    Disguised,
}

const EDITS: [Edit; 2] = [Edit::Resized, Edit::Disguised];

const NOTES: &str = "alpha/notes.md";

/// Marks `path` with `flag` and edits it the way `edit` says. Git's status
/// stays clean, so the safety commit does not take the edit.
fn hide_an_edit(device: &Device, path: &str, flag: &str, edit: Edit) {
    git(&device.skills, &["update-index", flag, path]);
    let file = device.skills.join(path);
    match edit {
        Edit::Resized => std::fs::write(&file, "edited locally, to a new size").unwrap(),
        Edit::Disguised => {
            git(&device.skills, &["config", "core.checkStat", "minimal"]);
            git(&device.skills, &["config", "core.trustctime", "false"]);
            let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
            let edited = std::fs::read_to_string(&file).unwrap().to_uppercase();
            std::fs::write(&file, edited).unwrap();
            let handle = std::fs::File::options().write(true).open(&file).unwrap();
            handle.set_modified(modified).unwrap();
        }
    }
    assert!(!git_backup::has_uncommitted_changes(&device.skills).unwrap());
}

/// A device whose skill "alpha" was `before` when its older snapshot was
/// taken and is `after` now, and that snapshot's tag.
fn device_with_an_older_snapshot(
    env: &Env,
    before: impl Fn(&Device),
    after: impl Fn(&Device),
) -> (Device, String) {
    let device = env.device_a();
    device.write_skill("skill-1", "alpha", "base content");
    before(&device);
    device.commit("seed");
    let older = git_backup::create_snapshot_tag_unlocked(&device.skills).unwrap();
    device.write_skill("skill-1", "alpha", "new content");
    after(&device);
    device.commit("edit");
    (device, older)
}

fn notes(content: &'static str) -> impl Fn(&Device) + Copy {
    move |device| write_file(device, NOTES, content)
}

fn no_notes(device: &Device) {
    let _ = std::fs::remove_file(device.skills.join(NOTES));
}

/// Notes as a folder, where the newer version has a file.
fn notes_folder(device: &Device) {
    let _ = std::fs::remove_file(device.skills.join(NOTES));
    write_file(device, &format!("{NOTES}/inner.md"), "older notes");
}

fn notes_file_after_a_folder(device: &Device) {
    std::fs::remove_dir_all(device.skills.join(NOTES)).unwrap();
    write_file(device, NOTES, "newer notes");
}

/// For each flag and kind of edit: the restore stops, names the notes and
/// leaves every file and the history as they were.
fn assert_each_hidden_edit_stops_the_restore(
    before: impl Fn(&Device) + Copy,
    after: impl Fn(&Device) + Copy,
) {
    for flag in FLAGS {
        for edit in EDITS {
            let env = setup();
            let (a, older) = device_with_an_older_snapshot(&env, before, after);
            hide_an_edit(&a, NOTES, flag, edit);
            let edited = read_file(&a, NOTES);

            let message = stopped_restore(&a, &older);

            assert!(message.contains(" alpha/notes.md "), "{flag} {edit:?}: {message}");
            assert_eq!(read_file(&a, NOTES), edited, "{flag} {edit:?}");
        }
    }
}

// ── snapshot restore ──

#[test]
fn restore_stops_over_a_hidden_edit_to_a_file_the_snapshot_changes() {
    assert_each_hidden_edit_stops_the_restore(notes("older notes"), notes("newer notes"));
}

#[test]
fn restore_stops_over_a_hidden_edit_to_a_file_the_snapshot_lacks() {
    assert_each_hidden_edit_stops_the_restore(no_notes, notes("newer notes"));
}

#[test]
fn restore_stops_over_a_hidden_edit_to_a_file_the_snapshot_needs_as_a_folder() {
    assert_each_hidden_edit_stops_the_restore(notes_folder, notes_file_after_a_folder);
}

/// `read-tree --reset -u` rewrites an assume-unchanged file even where the
/// snapshot holds the same one. It leaves a skip-worktree file alone there.
#[test]
fn restore_stops_over_an_assume_unchanged_edit_the_snapshot_does_not_change() {
    for edit in EDITS {
        let env = setup();
        let (a, older) = device_with_an_older_snapshot(&env, notes("same notes"), |_| {});
        hide_an_edit(&a, NOTES, "--assume-unchanged", edit);

        let message = stopped_restore(&a, &older);

        assert!(message.contains(" alpha/notes.md "), "{edit:?}: {message}");
    }

    let env = setup();
    let (a, older) = device_with_an_older_snapshot(&env, notes("same notes"), |_| {});
    hide_an_edit(&a, NOTES, "--skip-worktree", Edit::Resized);
    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();
    assert_eq!(read_file(&a, NOTES), "edited locally, to a new size");
    assert_eq!(a.skill_md("alpha"), "base content");
}

#[test]
fn restore_goes_on_over_a_flagged_file_that_still_matches_the_backup() {
    for flag in FLAGS {
        let env = setup();
        let (a, older) =
            device_with_an_older_snapshot(&env, notes("older notes"), notes("newer notes"));
        git(&a.skills, &["update-index", flag, NOTES]);

        git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();

        assert_eq!(read_file(&a, NOTES), "older notes", "{flag}");
    }
}

// ── "Use remote" ──

/// For each flag: "Use remote" stops and changes nothing, then "Keep mine" or
/// "Keep both" goes on and keeps the edit. The folder is removed whatever Git
/// thinks of the file, so one kind of edit per flag is enough.
fn assert_each_hidden_edit_stops_use_remote(change_on_b: fn(&Device)) {
    let fallbacks = [ResolveAction::KeepLocal, ResolveAction::KeepBoth];
    for ((flag, edit), fallback) in FLAGS.into_iter().zip(EDITS).zip(fallbacks) {
        let env = setup();
        let a = device_with_a_conflict(&env, change_on_b);
        write_file(&a, NOTES, "local notes");
        a.commit("notes");
        hide_an_edit(&a, NOTES, flag, edit);
        let edited = read_file(&a, NOTES);

        let message = stopped_use_remote(&a);
        assert!(message.contains(" alpha/notes.md "), "{flag} {edit:?}: {message}");

        resolve(&a, fallback).unwrap();
        assert!(a.store.list_pending_conflicts().unwrap().is_empty());
        assert_eq!(read_file(&a, NOTES), edited, "{flag} {edit:?} {fallback:?}");
    }
}

#[test]
fn use_remote_stops_over_a_hidden_edit_in_a_skill_edited_remotely() {
    assert_each_hidden_edit_stops_use_remote(edit_on_b);
}

#[test]
fn use_remote_stops_over_a_hidden_edit_in_a_skill_deleted_remotely() {
    assert_each_hidden_edit_stops_use_remote(delete_on_b);
}

#[test]
fn use_remote_stops_over_a_hidden_edit_in_a_skill_moved_remotely() {
    assert_each_hidden_edit_stops_use_remote(move_and_edit_on_b);
}

// ── rollback ──

const LATE: &str = "alpha/late.md";

/// A pre-commit hook that runs `first`, then writes a file that no snapshot
/// holds and stages it, as an editor saving during the restore would, and
/// refuses the restore commit.
fn staging_refusing_hook(first: &str) -> String {
    format!(
        "#!/bin/sh\n{first}\necho 'written during the restore' > {LATE}\ngit add {LATE}\n\
         echo 'refused by policy' >&2\nexit 1\n"
    )
}

fn failed_restore(device: &Device, tag: &str) -> String {
    format!("{:#}", git_backup::restore_snapshot_version_unlocked(&device.skills, tag).unwrap_err())
}

#[test]
fn a_rollback_works_from_the_tree_id_when_the_tag_is_gone() {
    let env = setup();
    let (a, older) = device_with_an_older_snapshot(&env, notes("older notes"), no_notes);
    install_pre_commit_hook(&a, &staging_refusing_hook(&format!("git tag -d {older} >/dev/null")));
    let mut files_before = library_files(&a);
    let head_before = commit_of(&a, "HEAD");

    let message = failed_restore(&a, &older);

    assert!(message.contains("automatic rollback"), "{message}");
    assert!(git(&a.skills, &["tag", "--list", &older]).is_empty(), "the hook kept the tag");
    files_before.insert(LATE.into(), "written during the restore\n".into());
    assert_eq!(library_files(&a), files_before);
    assert_eq!(commit_of(&a, "HEAD"), head_before);
}

#[test]
fn a_rollback_that_cannot_reset_the_index_leaves_every_file_where_it_is() {
    let env = setup();
    let (a, older) = device_with_an_older_snapshot(&env, notes("older notes"), no_notes);
    install_pre_commit_hook(&a, &staging_refusing_hook(":"));
    let head_before = commit_of(&a, "HEAD");

    let armed = crate::core::fail_points::arm("restore.rollback_index");
    let message = failed_restore(&a, &older);
    drop(armed);

    assert!(message.contains("injected failure: restore.rollback_index"), "{message}");
    assert!(message.contains("refused by policy"), "{message}");
    assert!(message.contains("left the files as they are"), "{message}");
    assert_eq!(read_file(&a, LATE), "written during the restore\n");
    assert_eq!(read_file(&a, NOTES), "older notes", "the rollback ran anyway");
    assert_eq!(commit_of(&a, "HEAD"), head_before);
}

/// A pre-commit hook that saves `NOTES` as an editor would while the restore
/// runs, and refuses the restore commit.
const SAVING_REFUSING_HOOK: &str =
    "#!/bin/sh\nprintf LATE_USER_SAVE > alpha/notes.md\necho 'refused by policy' >&2\nexit 1\n";

/// The restore to `older` fails, and its rollback keeps the notes saved
/// while it ran: it leaves every file as it is and says why.
fn assert_the_rollback_keeps_the_late_notes(a: &Device, older: &str) {
    install_pre_commit_hook(a, SAVING_REFUSING_HOOK);
    let head_before = commit_of(a, "HEAD");

    let message = failed_restore(a, older);

    assert!(message.contains("refused by policy"), "{message}");
    assert!(message.contains("left the files as they are"), "{message}");
    assert!(message.contains(&format!("files that no backup holds were saved while it ran: {NOTES}")), "{message}");
    assert_eq!(read_file(a, NOTES), "LATE_USER_SAVE");
    assert_eq!(commit_of(a, "HEAD"), head_before);
}

#[test]
fn a_rollback_keeps_a_file_saved_where_the_restore_deleted_one() {
    let env = setup();
    let (a, older) = device_with_an_older_snapshot(&env, no_notes, notes("current notes"));
    assert_the_rollback_keeps_the_late_notes(&a, &older);
}

#[test]
fn a_rollback_keeps_a_file_saved_over_one_the_restore_left_alone() {
    let env = setup();
    let (a, older) = device_with_an_older_snapshot(&env, notes("the same notes"), |_| {});
    assert_the_rollback_keeps_the_late_notes(&a, &older);
}

/// A pre-commit hook that saves a rule into the root `.gitignore`, which the
/// restore wrote itself, and refuses the restore commit.
const IGNORE_RULE_SAVING_REFUSING_HOOK: &str =
    "#!/bin/sh\nprintf '/late-rule\\n' >> .gitignore\necho 'refused by policy' >&2\nexit 1\n";

/// Codex #7: the rollback overwrites a file the restore wrote itself only
/// while it holds what the restore wrote. A rule saved into it since stays.
#[test]
fn a_rollback_keeps_a_rule_saved_into_the_gitignore_while_the_restore_ran() {
    let env = setup();
    let (a, older) = device_with_an_older_snapshot(&env, no_notes, no_notes);
    install_pre_commit_hook(&a, IGNORE_RULE_SAVING_REFUSING_HOOK);
    let head_before = commit_of(&a, "HEAD");

    let message = failed_restore(&a, &older);

    assert!(message.contains("refused by policy"), "{message}");
    assert!(message.contains("left the files as they are"), "{message}");
    assert!(message.contains("files that no backup holds were saved while it ran: .gitignore"), "{message}");
    assert!(read_file(&a, ".gitignore").ends_with("/late-rule\n"), "{}", read_file(&a, ".gitignore"));
    assert_eq!(commit_of(&a, "HEAD"), head_before);
}

#[test]
fn a_checkout_that_git_refuses_is_not_rolled_back() {
    let env = setup();
    let (a, older) = device_with_an_older_snapshot(&env, notes("older notes"), no_notes);

    let refused = crate::core::fail_points::arm("restore.check_checkout");
    let rollback = crate::core::fail_points::arm("restore.rollback_index");
    let message = stopped_restore(&a, &older);
    drop((refused, rollback));

    assert_eq!(message, "Restore stopped before it changed any file");
    assert!(!git_backup::has_uncommitted_changes(&a.skills).unwrap());
}
