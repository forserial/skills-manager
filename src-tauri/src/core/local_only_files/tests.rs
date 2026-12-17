//! The helpers that read files by their Git paths and ask Git about many paths
//! at once: every byte of a path counts, and no list is too long.

use std::sync::mpsc;
use std::time::Duration;

use git2::{ObjectType, Oid};

use super::hidden_edits::{self, TrackedFile};
use super::ignore_rules::IgnoreRules;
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

#[cfg(unix)]
fn write_by_bytes(dir: &std::path::Path, name: &[u8], content: &str) {
    use std::os::unix::ffi::OsStrExt;
    std::fs::write(dir.join(std::ffi::OsStr::from_bytes(name)), content).unwrap();
}

#[cfg(unix)]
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
