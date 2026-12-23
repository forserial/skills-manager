//! sm-tw2: a snapshot restore and "Use remote" never replace or remove a file
//! that the safety snapshot does not hold. They stop and name it instead.

use std::collections::BTreeMap;

use super::commit_step_tests::{
    REFUSING_HOOK, commit_of, install_pre_commit_hook, leave_line_ending_only_changes,
};
use super::*;

pub(super) fn write_file(device: &Device, path: &str, content: &str) {
    let file = device.skills.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, content).unwrap();
}

pub(super) fn read_file(device: &Device, path: &str) -> String {
    std::fs::read_to_string(device.skills.join(path)).unwrap()
}

/// Every file of the library with its content. Line endings are left out of the
/// comparison: the commit step normalizes them in the files that the app writes.
pub(super) fn library_files(device: &Device) -> BTreeMap<String, String> {
    walkdir::WalkDir::new(&device.skills)
        .into_iter()
        .filter_entry(|entry| entry.path() != device.skills.join(".git"))
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let path = entry.path().strip_prefix(&device.skills).unwrap();
            let content = std::fs::read(entry.path()).unwrap();
            (
                path.to_string_lossy().replace('\\', "/"),
                String::from_utf8_lossy(&content).replace("\r\n", "\n"),
            )
        })
        .collect()
}

fn add_repository(device: &Device, path: &str) {
    write_file(device, &format!("{path}/README.md"), "only copy");
    let repository = device.skills.join(path);
    git(&repository, &["init", "-q", "-b", "main"]);
    git(&repository, &["add", "-A"]);
    git(&repository, &["commit", "-q", "-m", "nested"]);
}

pub(super) fn files_in_head(device: &Device) -> Vec<String> {
    git(&device.skills, &["ls-tree", "-r", "--name-only", "HEAD"])
        .lines()
        .map(ToOwned::to_owned)
        .collect()
}

// ── snapshot restore ──

/// A device whose older snapshot holds `files` in the skill "alpha", and the tag
/// of that snapshot. They have left the backup since: an ignore file inside the
/// skill lists `ignore_rules`, and the files are gone from disk.
fn device_with_files_taken_out_of_the_backup(
    env: &Env,
    files: &[&str],
    ignore_rules: &str,
) -> (Device, String) {
    let device = env.device_a();
    device.write_skill("skill-1", "alpha", "base content");
    for file in files {
        write_file(&device, file, "old content");
    }
    device.commit("seed");
    let older = git_backup::create_snapshot_tag_unlocked(&device.skills).unwrap();

    for file in files {
        std::fs::remove_file(device.skills.join(file)).unwrap();
    }
    write_file(&device, "alpha/.gitignore", ignore_rules);
    device.write_skill("skill-1", "alpha", "new content");
    device.commit("keep some files out of the backup");
    (device, older)
}

/// Restores `tag`, checks that nothing in the library changed and that no commit
/// was made, and returns the error.
pub(super) fn stopped_restore(device: &Device, tag: &str) -> String {
    let files_before = library_files(device);
    let head_before = commit_of(device, "HEAD");

    let result = git_backup::restore_snapshot_version_unlocked(&device.skills, tag);

    assert_eq!(library_files(device), files_before);
    assert_eq!(commit_of(device, "HEAD"), head_before);
    format!("{}", result.unwrap_err())
}

#[test]
fn restore_stops_before_it_replaces_a_file_taken_out_of_the_backup() {
    let env = setup();
    let (a, older) =
        device_with_files_taken_out_of_the_backup(&env, &["alpha/notes.md"], "notes.md\n");
    write_file(&a, "alpha/notes.md", "written since");

    let message = stopped_restore(&a, &older);

    assert_eq!(
        message,
        "Restore stopped: it would replace files that no backup holds: alpha/notes.md \
         — move them out of the library, then try again"
    );
    assert_eq!(read_file(&a, "alpha/notes.md"), "written since");
}

#[test]
fn restore_stops_over_line_ending_only_changes_too() {
    let env = setup();
    let (a, older) =
        device_with_files_taken_out_of_the_backup(&env, &["alpha/notes.md"], "notes.md\n");
    leave_line_ending_only_changes(&a);
    write_file(&a, "alpha/notes.md", "written since");

    let message = stopped_restore(&a, &older);

    assert!(message.contains(" alpha/notes.md "), "{message}");
    assert_eq!(read_file(&a, "alpha/notes.md"), "written since");
}

#[test]
fn restore_stops_when_a_local_only_file_is_where_the_snapshot_needs_a_folder() {
    let env = setup();
    let (a, older) =
        device_with_files_taken_out_of_the_backup(&env, &["alpha/data/one.md"], "/data\n");
    std::fs::remove_dir(a.skills.join("alpha/data")).unwrap();
    write_file(&a, "alpha/data", "written since");

    let message = stopped_restore(&a, &older);

    assert!(message.contains(" alpha/data "), "{message}");
    assert_eq!(read_file(&a, "alpha/data"), "written since");
}

#[test]
fn restore_stops_when_a_folder_with_a_local_only_file_is_where_the_snapshot_needs_a_file() {
    let env = setup();
    let (a, older) =
        device_with_files_taken_out_of_the_backup(&env, &["alpha/data"], "private.md\n");
    write_file(&a, "alpha/data/public.md", "backed up");
    a.commit("a folder in place of the file");
    write_file(&a, "alpha/data/private.md", "written since");

    let message = stopped_restore(&a, &older);

    assert!(message.contains(" alpha/data/private.md "), "{message}");
    assert_eq!(read_file(&a, "alpha/data/private.md"), "written since");
}

#[test]
fn a_stopped_restore_names_an_ignored_folder_once_and_cuts_a_long_list() {
    let env = setup();
    let notes: Vec<String> = (1..=7).map(|n| format!("alpha/note-{n}.md")).collect();
    let files: Vec<&str> = notes
        .iter()
        .map(String::as_str)
        .chain(["alpha/cache/one.json", "alpha/cache/deep/two.json"])
        .collect();
    let (a, older) =
        device_with_files_taken_out_of_the_backup(&env, &files, "cache/\nnote-*.md\n");
    for file in &files {
        write_file(&a, file, "written since");
    }

    let message = stopped_restore(&a, &older);

    assert_eq!(
        message,
        "Restore stopped: it would replace files that no backup holds: alpha/cache/, \
         alpha/note-1.md, alpha/note-2.md, alpha/note-3.md, alpha/note-4.md and 3 more \
         — move them out of the library, then try again"
    );
}

#[test]
fn restore_goes_on_when_only_disposable_files_are_in_the_way() {
    const COMPILED: &str = "alpha/__pycache__/tool.cpython-312.pyc";
    let env = setup();
    let a = env.device_a();
    a.write_skill("skill-1", "alpha", "base content");
    a.commit("seed");
    // Older backups can hold such files. The app has stopped tracking them since.
    for file in [COMPILED, "alpha/draft.tmp"] {
        write_file(&a, file, "old bytes");
        git(&a.skills, &["add", "-f", file]);
    }
    git(&a.skills, &["commit", "-m", "an old backup"]);
    let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();
    git(&a.skills, &["rm", "-q", "--cached", COMPILED, "alpha/draft.tmp"]);
    git(&a.skills, &["commit", "-m", "untrack them"]);
    for file in [COMPILED, "alpha/draft.tmp"] {
        write_file(&a, file, "new bytes");
    }

    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();

    assert_eq!(read_file(&a, COMPILED), "old bytes");
}

#[test]
fn restore_goes_on_when_a_local_only_file_is_not_in_the_way() {
    let env = setup();
    let a = env.device_a();
    a.write_skill("skill-1", "alpha", "base content");
    write_file(&a, "alpha/.gitignore", "private.md\n");
    write_file(&a, "alpha/removed.md", "comes back");
    a.commit("seed");
    let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();
    std::fs::remove_file(a.skills.join("alpha/removed.md")).unwrap();
    a.commit("edit");
    write_file(&a, "alpha/private.md", "only copy");

    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();

    assert_eq!(read_file(&a, "alpha/removed.md"), "comes back");
    assert_eq!(read_file(&a, "alpha/private.md"), "only copy");
}

/// On a file system that ignores case, the new name is taken on disk by the
/// very file that the safety snapshot holds under its old name.
#[test]
fn restore_goes_on_when_a_file_changed_its_name_in_case_only() {
    let env = setup();
    let a = env.device_a();
    a.write_skill("skill-1", "alpha", "base content");
    write_file(&a, "alpha/notes.md", "old content");
    a.commit("seed");
    let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();
    git(&a.skills, &["mv", "alpha/notes.md", "alpha/Notes.md"]);
    a.commit("rename");

    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();

    assert_eq!(read_file(&a, "alpha/notes.md"), "old content");
}

/// Git goes through a junction and backs up what is behind it, so a skill folder
/// that is one gets the same treatment as any other.
#[cfg(windows)]
#[test]
fn restore_looks_behind_a_junction_for_local_only_files() {
    let env = setup();
    let a = env.device_a();
    let elsewhere = a.base.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    junction::create(&elsewhere, a.skills.join("alpha")).unwrap();
    a.write_skill("skill-1", "alpha", "base content");
    write_file(&a, "alpha/notes.md", "old content");
    a.commit("seed");
    let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();
    std::fs::remove_file(elsewhere.join("notes.md")).unwrap();
    write_file(&a, "alpha/.gitignore", "notes.md\n");
    a.commit("keep the notes out of the backup");

    write_file(&a, "alpha/notes.md", "written since");
    let message = stopped_restore(&a, &older);
    assert!(message.contains(" alpha/notes.md "), "{message}");
    assert_eq!(read_file(&a, "alpha/notes.md"), "written since");

    std::fs::remove_file(elsewhere.join("notes.md")).unwrap();
    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();
    assert_eq!(read_file(&a, "alpha/notes.md"), "old content");
}

/// The older snapshot records a repository inside the skill. Git leaves the
/// folder of one alone, so nothing in it is at risk.
#[test]
fn restore_goes_on_when_the_snapshot_records_a_repository_that_is_still_there() {
    let env = setup();
    let a = env.device_a();
    a.write_skill("skill-1", "alpha", "base content");
    add_repository(&a, "alpha/vendor/tool");
    a.commit("seed");
    let older = git_backup::create_snapshot_tag_unlocked(&a.skills).unwrap();
    git(&a.skills, &["rm", "-q", "--cached", "alpha/vendor/tool"]);
    write_file(&a, "alpha/.gitignore", "vendor/\n");
    a.commit("keep the repository out of the backup");

    git_backup::restore_snapshot_version_unlocked(&a.skills, &older).unwrap();

    assert_eq!(read_file(&a, "alpha/vendor/tool/README.md"), "only copy");
}

/// When the restore commit fails, undoing the restore must not delete a
/// local-only file. The older snapshot lacks the skill's rule for it, so a
/// rule of the user's own keeps it out (sm-clv stops the restore otherwise).
#[test]
fn a_restore_that_fails_and_is_undone_keeps_a_local_only_file() {
    let env = setup();
    let (a, older) = device_with_files_taken_out_of_the_backup(&env, &[], "private.md\n");
    std::fs::write(a.skills.join(".git/info/exclude"), "/alpha/private.md\n").unwrap();
    write_file(&a, "alpha/private.md", "only copy");
    install_pre_commit_hook(&a, REFUSING_HOOK);

    let message = stopped_restore(&a, &older);

    assert!(message.contains("automatic rollback"), "{message}");
    assert!(!git_backup::has_uncommitted_changes(&a.skills).unwrap());
}

// ── "Use remote" ──

/// The private file of each device below, kept out of the backup by an ignore
/// file inside the skill.
pub(super) const PRIVATE: &str = "alpha/private.md";

/// A and B changed the same skill and A pulled, so A has one conflict waiting
/// for a decision. A's copy of the skill is in "alpha".
pub(super) fn device_with_a_conflict(env: &Env, change_on_b: impl Fn(&Device)) -> Device {
    let (a, b) = seeded_pair(env);
    b.activate();
    change_on_b(&b);
    b.commit("change on B");
    b.push();

    a.activate();
    a.write_skill("skill-1", "alpha", "edited on A");
    write_file(&a, "alpha/.gitignore", "private.md\nstate/\n");
    a.commit("edit on A");
    a.pull();
    assert_eq!(a.store.list_pending_conflicts().unwrap().len(), 1);
    a
}

pub(super) fn edit_on_b(b: &Device) {
    b.write_skill("skill-1", "alpha", "edited on B");
}

pub(super) fn delete_on_b(b: &Device) {
    b.remove_skill("skill-1", "alpha");
}

pub(super) fn move_and_edit_on_b(b: &Device) {
    std::fs::rename(b.skills.join("alpha"), b.skills.join("beta")).unwrap();
    b.write_skill("skill-1", "beta", "edited on B");
}

pub(super) fn resolve(device: &Device, action: ResolveAction) -> anyhow::Result<String> {
    resolve_conflict_unlocked(&device.store, &device.skills, "skill-1", action)
}

/// What the database and the repository say about the skill and its conflict.
pub(super) fn records_of(device: &Device) -> String {
    let skills = device.store.get_all_skills().unwrap();
    let conflicts = device.store.list_pending_conflicts().unwrap();
    let pinned = git(&device.skills, &["rev-parse", &conflict_ref("skill-1")]);
    format!("{skills:?}\n{conflicts:?}\n{pinned}")
}

/// Chooses "Use remote", checks that the library, the conflict and the database
/// are as they were, and returns the error.
pub(super) fn stopped_use_remote(device: &Device) -> String {
    let files_before = library_files(device);
    let records_before = records_of(device);
    let head_before = commit_of(device, "HEAD");

    let result = resolve(device, ResolveAction::UseRemote);

    assert_eq!(library_files(device), files_before);
    assert_eq!(records_of(device), records_before);
    assert_eq!(commit_of(device, "HEAD"), head_before);
    format!("{}", result.unwrap_err())
}

#[test]
fn use_remote_stops_when_the_edited_skill_holds_a_local_only_file() {
    let env = setup();
    let a = device_with_a_conflict(&env, edit_on_b);
    write_file(&a, PRIVATE, "only copy");

    let message = stopped_use_remote(&a);

    assert_eq!(
        message,
        "\"Use remote\" stopped: it would delete files that no backup holds: alpha/private.md \
         — move them out of the library, then try again, or keep the local version with \
         \"Keep mine\" or \"Keep both\""
    );
}

#[test]
fn use_remote_stops_when_the_skill_deleted_remotely_holds_a_local_only_file() {
    let env = setup();
    let a = device_with_a_conflict(&env, delete_on_b);
    write_file(&a, PRIVATE, "only copy");

    let message = stopped_use_remote(&a);

    assert!(message.contains(" alpha/private.md "), "{message}");
}

#[test]
fn use_remote_stops_when_the_skill_moved_remotely_holds_a_local_only_file() {
    let env = setup();
    let a = device_with_a_conflict(&env, move_and_edit_on_b);
    write_file(&a, PRIVATE, "only copy");

    let message = stopped_use_remote(&a);

    assert!(message.contains(" alpha/private.md "), "{message}");
}

#[test]
fn a_stopped_use_remote_names_an_ignored_folder_once() {
    let env = setup();
    let a = device_with_a_conflict(&env, edit_on_b);
    for file in ["alpha/state/one.json", "alpha/state/deep/two.json", PRIVATE] {
        write_file(&a, file, "only copy");
    }

    let message = stopped_use_remote(&a);

    assert!(message.contains(" alpha/private.md, alpha/state/ — "), "{message}");
}

/// Git records a repository inside the library as a bare commit id. The backup
/// holds none of its files, although no ignore rule keeps them out.
#[test]
fn use_remote_stops_when_the_skill_holds_a_git_repository() {
    let env = setup();
    let a = device_with_a_conflict(&env, edit_on_b);
    add_repository(&a, "alpha/vendor/tool");
    a.commit("a repository inside the skill");
    assert!(files_in_head(&a).contains(&"alpha/vendor/tool".to_string()));

    let message = stopped_use_remote(&a);

    assert!(message.contains(" alpha/vendor/ "), "{message}");
}

/// Unicode case folding takes the two names for one. Git does not, nor do NTFS
/// and ext4, where the second file is local-only. A Mac's case-insensitive APFS
/// volume does: there the second write lands in the backed-up file, and the
/// safety snapshot holds its new content.
#[test]
fn use_remote_stops_for_a_file_whose_name_only_resembles_one_in_the_backup() {
    let env = setup();
    let a = device_with_a_conflict(&env, edit_on_b);
    write_file(&a, "alpha/strasse.md", "backed up");
    write_file(&a, "alpha/.gitignore", "straße.md\n");
    a.commit("a file with a similar name");
    write_file(&a, "alpha/straße.md", "only copy");
    // A case-insensitive APFS volume (the macOS default) folds "ß" to "ss", so
    // the write above replaced the backed-up strasse.md instead of making a
    // second file. Two files with these names cannot exist there, so there is
    // no local-only file to protect.
    if read_file(&a, "alpha/strasse.md") == "only copy" {
        eprintln!("skipped: this file system treats strasse.md and straße.md as one name");
        return;
    }

    let disk_folds_the_names = read_file(&a, "alpha/strasse.md") == "only copy";
    if disk_folds_the_names {
        let safety_tag = resolve(&a, ResolveAction::UseRemote).unwrap();
        let in_safety_snapshot = format!("{safety_tag}:alpha/strasse.md");
        assert_eq!(git(&a.skills, &["show", &in_safety_snapshot]), "only copy");
    } else {
        let message = stopped_use_remote(&a);
        assert!(message.contains(" alpha/straße.md "), "{message}");
    }
}

#[test]
fn keep_local_goes_on_after_use_remote_stopped() {
    let env = setup();
    let a = device_with_a_conflict(&env, edit_on_b);
    write_file(&a, PRIVATE, "only copy");
    stopped_use_remote(&a);

    resolve(&a, ResolveAction::KeepLocal).unwrap();

    assert!(a.store.list_pending_conflicts().unwrap().is_empty());
    assert_eq!(a.skill_md("alpha"), "edited on A");
    assert_eq!(read_file(&a, PRIVATE), "only copy");
    assert!(!files_in_head(&a).contains(&PRIVATE.to_string()));
}

#[test]
fn keep_both_goes_on_after_use_remote_stopped() {
    let env = setup();
    let a = device_with_a_conflict(&env, edit_on_b);
    write_file(&a, PRIVATE, "only copy");
    stopped_use_remote(&a);

    resolve(&a, ResolveAction::KeepBoth).unwrap();

    assert!(a.store.list_pending_conflicts().unwrap().is_empty());
    assert_eq!(a.skill_md("alpha"), "edited on A");
    assert_eq!(a.skill_md("alpha (Device B)"), "edited on B");
    assert_eq!(read_file(&a, PRIVATE), "only copy");
    assert!(!files_in_head(&a).contains(&PRIVATE.to_string()));
}

#[test]
fn use_remote_goes_on_when_the_skill_holds_only_disposable_ignored_files() {
    let env = setup();
    let a = device_with_a_conflict(&env, edit_on_b);
    for file in ["__pycache__/tool.cpython-312.pyc", "scripts/old.pyc", "draft.tmp", ".DS_Store"] {
        write_file(&a, &format!("alpha/{file}"), "can be made again");
    }

    resolve(&a, ResolveAction::UseRemote).unwrap();

    assert!(a.store.list_pending_conflicts().unwrap().is_empty());
    assert_eq!(a.skill_md("alpha"), "edited on B");
    assert!(!a.skills.join("alpha/__pycache__").exists());
}
