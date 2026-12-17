//! The helpers that read files by their Git paths and ask Git about many paths
//! at once: every byte of a path counts, and no list is too long. And the ones
//! that move and delete copies set aside: nothing written since is replaced or
//! deleted.

use std::sync::mpsc;
use std::time::Duration;

use git2::{ObjectType, Oid};

use super::checked_removal;
use super::hidden_edits::{self, TrackedFile};
use super::ignore_rules::IgnoreRules;
use super::use_remote_recovery::move_no_replace;
use super::{git_path_bytes, git_path_text, name_paths};

/// More paths, and longer ones, than a pipe holds either way.
const MANY: usize = 2_600;
const LONG_NAME: &str = "a-name-long-enough-that-the-list-of-them-is-far-larger-than-any-pipe";

fn library() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new("git").args(["init", "-q"]).arg(dir.path()).status().unwrap();
    assert!(status.success());
    dir
}

fn blob_of(bytes: &[u8]) -> Oid {
    Oid::hash_object(ObjectType::Blob, bytes).unwrap()
}

/// Runs `work` on a thread of its own. A pipe that stops Git and the app
/// stops both for good, so the test gives up after a minute.
fn within_a_minute<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    match receiver.recv_timeout(Duration::from_secs(60)) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("Git and the app are waiting on each other"),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the work failed"),
    }
}

// ── no list is too long (Codex #5) ──

#[test]
fn check_ignore_answers_thousands_of_long_paths() {
    let library = library();
    let files: Vec<String> = (0..MANY).map(|n| format!("alpha/cache/{n:04}-{LONG_NAME}.tmp")).collect();
    let skills_dir = library.path().to_path_buf();

    let ignored = within_a_minute(move || IgnoreRules::standard(&skills_dir).unwrap().ignored(&files).unwrap());

    assert_eq!(ignored.len(), MANY);
}

#[test]
fn hash_object_answers_thousands_of_long_paths() {
    let library = library();
    std::fs::create_dir_all(library.path().join("alpha")).unwrap();
    let tracked: Vec<TrackedFile> = (0..MANY)
        .map(|n| {
            let path = format!("alpha/{n:04}-{LONG_NAME}.md");
            std::fs::write(library.path().join(&path), format!("written after the snapshot {n}\n")).unwrap();
            // No file holds the blob: every one goes to Git to be hashed.
            TrackedFile { path, blob: Oid::zero() }
        })
        .collect();
    let skills_dir = library.path().to_path_buf();

    let edits = within_a_minute(move || hidden_edits::find(&skills_dir, &tracked).unwrap());

    assert_eq!(edits.changed.len(), MANY);
}

// ── every byte of a path counts (Codex #6) ──

#[test]
fn a_git_path_keeps_every_byte() {
    assert_eq!(git_path_text("alpha/café.md".as_bytes()), "alpha/café.md");
    let not_utf8 = b"alpha/caf\xe9.md";
    let text = git_path_text(not_utf8);
    assert_eq!(text, "alpha/caf\0e9.md");
    assert_eq!(git_path_bytes(&text), not_utf8);
    assert_ne!(text, git_path_text(b"alpha/caf\xe8.md"));
    assert_ne!(text, String::from_utf8_lossy(not_utf8));
    assert_eq!(name_paths(&[text].into()), "alpha/caf\\xe9.md");
}

/// macOS (APFS) refuses a name that is not UTF-8 with EILSEQ, so no such
/// file can be made there.
#[cfg(all(unix, not(target_os = "macos")))]
fn write_by_bytes(dir: &std::path::Path, name: &[u8], content: &str) {
    use std::os::unix::ffi::OsStrExt;
    std::fs::write(dir.join(std::ffi::OsStr::from_bytes(name)), content).unwrap();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn a_file_whose_name_is_not_utf8_is_read_by_its_bytes() {
    let library = library();
    write_by_bytes(library.path(), b"caf\xe9.md", "edited after the snapshot");
    write_by_bytes(library.path(), b"na\xefve.md", "as the snapshot holds it");
    let tracked = [
        TrackedFile { path: git_path_text(b"caf\xe9.md"), blob: blob_of(b"as the snapshot holds it") },
        TrackedFile { path: git_path_text(b"na\xefve.md"), blob: blob_of(b"as the snapshot holds it") },
        TrackedFile { path: git_path_text(b"gone\xff.md"), blob: blob_of(b"deleted, so nothing is lost") },
    ];

    let edits = hidden_edits::find(library.path(), &tracked).unwrap();

    assert_eq!(edits.changed, [git_path_text(b"caf\xe9.md")].into());
}

#[cfg(unix)]
#[test]
fn ignore_rules_match_a_name_that_is_not_utf8_by_its_bytes() {
    let library = library();
    let files = [git_path_text(b"alpha/caf\xe9.tmp"), git_path_text(b"alpha/caf\xe9.md")];

    let ignored = IgnoreRules::standard(library.path()).unwrap().ignored(&files).unwrap();

    assert_eq!(ignored, [files[0].clone()].into());
}

#[cfg(unix)]
#[test]
fn a_link_to_a_backslash_is_not_a_link_to_a_slash() {
    let library = library();
    std::os::unix::fs::symlink("notes\\a.md", library.path().join("changed")).unwrap();
    std::os::unix::fs::symlink("notes\\a.md", library.path().join("same")).unwrap();
    let tracked = [
        TrackedFile { path: "changed".into(), blob: blob_of(b"notes/a.md") },
        TrackedFile { path: "same".into(), blob: blob_of(b"notes\\a.md") },
    ];

    let edits = hidden_edits::find(library.path(), &tracked).unwrap();

    assert_eq!(edits.changed, ["changed".to_string()].into());
}

#[cfg(not(unix))]
#[test]
fn a_file_whose_name_is_not_utf8_counts_as_changed() {
    let library = library();
    let tracked = [TrackedFile { path: git_path_text(b"caf\xe9.md"), blob: blob_of(b"anything") }];

    let edits = hidden_edits::find(library.path(), &tracked).unwrap();

    assert_eq!(edits.changed, [git_path_text(b"caf\xe9.md")].into());
}

#[cfg(not(unix))]
#[test]
fn ignore_rules_never_match_a_name_that_is_not_utf8() {
    let library = library();
    let files = [git_path_text(b"alpha/caf\xe9.tmp"), "alpha/cafe.tmp".to_string()];

    let ignored = IgnoreRules::standard(library.path()).unwrap().ignored(&files).unwrap();

    assert_eq!(ignored, [files[1].clone()].into());
}

// ── moving and deleting a copy set aside ──

/// Codex #18: a move never replaces what is at its destination, an empty
/// folder included.
#[test]
fn a_move_never_replaces_an_empty_folder() {
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("from"), dir.path().join("to"));
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("SKILL.md"), "moved").unwrap();
    std::fs::create_dir(&to).unwrap();

    assert!(move_no_replace(&from, &to).is_err());
    assert_eq!(std::fs::read_to_string(from.join("SKILL.md")).unwrap(), "moved");
    assert!(std::fs::read_dir(&to).unwrap().next().is_none());

    std::fs::remove_dir(&to).unwrap();
    move_no_replace(&from, &to).unwrap();
    assert_eq!(std::fs::read_to_string(to.join("SKILL.md")).unwrap(), "moved");
}

/// A folder with a file in a folder in it, as a copy set aside has.
fn copy_set_aside() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("alpha");
    std::fs::create_dir_all(copy.join("docs")).unwrap();
    std::fs::write(copy.join("SKILL.md"), "the skill").unwrap();
    std::fs::write(copy.join("docs/notes.md"), "the notes").unwrap();
    (dir, copy)
}

#[test]
fn a_checked_removal_deletes_what_it_read() {
    let (_dir, copy) = copy_set_aside();

    checked_removal::look(&copy).unwrap().delete().unwrap();

    assert!(!copy.exists());
}

/// Codex #2: a file written after the check, even to the same length, stops
/// the deletion, and stays as written.
#[test]
fn a_checked_removal_keeps_a_file_written_after_it_was_read() {
    let (_dir, copy) = copy_set_aside();
    let seen = checked_removal::look(&copy).unwrap();
    std::fs::write(copy.join("docs/notes.md"), "new notes").unwrap();

    let why = seen.delete().unwrap_err();

    assert!(why.contains("notes.md"), "{why}");
    assert_eq!(std::fs::read_to_string(copy.join("docs/notes.md")).unwrap(), "new notes");
}

/// A file that arrived after the check stops the folder it is in from going.
#[test]
fn a_checked_removal_keeps_a_file_that_arrived_after_it_looked() {
    let (_dir, copy) = copy_set_aside();
    let seen = checked_removal::look(&copy).unwrap();
    std::fs::write(copy.join("docs/late.md"), "saved late").unwrap();

    let why = seen.delete().unwrap_err();

    assert!(why.contains("docs"), "{why}");
    assert_eq!(std::fs::read_to_string(copy.join("docs/late.md")).unwrap(), "saved late");
}

/// Makes a named pipe at `path`: opening it to read waits for a writer.
#[cfg(unix)]
fn make_pipe(path: &std::path::Path) {
    let status = std::process::Command::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success());
}

/// Codex Reg #2: a pipe in a copy set aside is never opened, so the check
/// never waits on it. The copy is kept instead.
#[cfg(unix)]
#[test]
fn a_checked_removal_never_opens_a_pipe() {
    let (_dir, copy) = copy_set_aside();
    make_pipe(&copy.join("docs/pipe"));
    let folder = copy.clone();

    let looked = within_a_minute(move || checked_removal::look(&folder).map(drop).map_err(|e| format!("{e:#}")));

    let why = looked.unwrap_err();
    assert!(why.contains("is not a file, a folder or a link"), "{why}");
    assert!(copy.join("docs/pipe").exists());
    assert!(copy.join("SKILL.md").exists());
}

/// Nor is a pipe put in the place of a file that the check read.
#[cfg(unix)]
#[test]
fn a_checked_removal_never_opens_a_pipe_put_in_place_of_a_file() {
    let (_dir, copy) = copy_set_aside();
    let seen = checked_removal::look(&copy).unwrap();
    std::fs::remove_file(copy.join("docs/notes.md")).unwrap();
    make_pipe(&copy.join("docs/notes.md"));

    let why = within_a_minute(move || seen.delete().unwrap_err());

    assert!(why.contains("notes.md changed"), "{why}");
    assert!(copy.join("docs/notes.md").exists());
}
