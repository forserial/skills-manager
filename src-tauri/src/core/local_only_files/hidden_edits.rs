//! sm-awi: edits to tracked files that the safety snapshot missed.
//!
//! The safety commit stages what `git add -A` sees as changed. A file marked
//! `--assume-unchanged` or `--skip-worktree` is never looked at, and Git can
//! take a same-size edit with an unchanged mtime for no edit at all. Such a
//! file is tracked, so it looks backed up, yet its bytes are in no commit.
//! A restore's `read-tree --reset -u` overwrites it without a word, and so does
//! the removal of a skill folder by "Use remote". This module reads the file
//! itself and compares it with the snapshot.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use git2::{ObjectType, Oid};

use super::{git_path_bytes, git_records, native, output_with_input};
use crate::core::git_command::git_command;

/// A file of the safety snapshot: its path, as Git writes it in the form of
/// [`super::git_path_text`], and its blob.
#[derive(Debug, Clone)]
pub(super) struct TrackedFile {
    pub(super) path: String,
    pub(super) blob: Oid,
}

/// What is on disk in place of tracked files that the snapshot does not hold.
#[derive(Debug, Default)]
pub(super) struct Edits {
    /// Files whose bytes differ from the snapshot, or that could not be read.
    pub(super) changed: BTreeSet<String>,
    /// Folders where the snapshot holds a file. What they hold is local-only.
    pub(super) folders: BTreeSet<PathBuf>,
}

/// The tracked files that Git does not compare with the disk at all: marked
/// `--assume-unchanged`, alone or with `--skip-worktree`. A restore's
/// `read-tree --reset -u` rewrites any of them whose size or time changed,
/// even when the restored snapshot holds the same file.
pub(super) fn assumed_unchanged(skills_dir: &Path) -> Result<Vec<String>> {
    // `ls-files -v` writes a lower-case tag for such a file.
    Ok(git_records(skills_dir, &["ls-files", "-z", "-v"])?
        .into_iter()
        .filter_map(|record| {
            let (tag, path) = record.split_once(' ')?;
            tag.chars()
                .all(|c| c.is_ascii_lowercase())
                .then(|| path.to_string())
        })
        .collect())
}

/// The files of `tracked` whose bytes on disk the snapshot does not hold. A
/// file that is not on disk is safe: nothing of it would be lost. That
/// includes a sparse entry left out of the checkout on purpose. A file this
/// system has no name for counts as changed.
pub(super) fn find(skills_dir: &Path, tracked: &[TrackedFile]) -> Result<Edits> {
    find_under(skills_dir, skills_dir, tracked)
}

/// [`find`] for files laid out under `root` by their paths in the library at
/// `skills_dir`, such as a skill folder set aside (sm-wm7). Git reads them
/// with the library's settings.
pub(super) fn find_under(root: &Path, skills_dir: &Path, tracked: &[TrackedFile]) -> Result<Edits> {
    let mut edits = Edits::default();
    let mut unsure = Vec::new();
    for file in tracked {
        let Some(on_disk) = native(root, &file.path) else {
            edits.changed.insert(file.path.clone());
            continue;
        };
        let found = match std::fs::symlink_metadata(&on_disk) {
            Ok(found) => found,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                edits.changed.insert(file.path.clone());
                continue;
            }
        };
        if found.is_dir() {
            edits.folders.insert(PathBuf::from(&file.path));
        } else if found.is_symlink() {
            if link_blob(&on_disk).ok() != Some(file.blob) {
                edits.changed.insert(file.path.clone());
            }
        } else if Oid::hash_file(ObjectType::Blob, &on_disk).ok() != Some(file.blob) {
            unsure.push(file);
        }
    }

    // Git may store a file other than its bytes on disk: line endings and
    // filters. It is held when Git would store it as the snapshot's blob.
    for (file, blob) in unsure.iter().zip(clean_blobs(root, skills_dir, &unsure)) {
        if blob != Some(file.blob) {
            edits.changed.insert(file.path.clone());
        }
    }
    Ok(edits)
}

/// The blob Git stores for a symbolic link: the path it points to, byte for
/// byte. Only Git for Windows writes a `\` in it as `/`; on Unix that is a
/// character of a name like any other.
fn link_blob(link: &Path) -> Result<Oid> {
    let target = std::fs::read_link(link)?;
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        target.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = target
        .to_str()
        .context("the link points to a path that is not Unicode")?
        .replace('\\', "/")
        .into_bytes();
    Ok(Oid::hash_object(ObjectType::Blob, &bytes)?)
}

/// The blob `git add` would make of each file, through the line-ending
/// conversion and the filters its attributes name. `None` for a file Git
/// cannot read or convert: it counts as changed.
fn clean_blobs(root: &Path, skills_dir: &Path, files: &[&TrackedFile]) -> Vec<Option<Oid>> {
    if files.is_empty() {
        return Vec::new();
    }
    // A path with a line break cannot be passed one per line.
    let listable = files.iter().all(|file| !file.path.contains(['\n', '\r']));
    if listable {
        if let Ok(blobs) = hash_listed(root, skills_dir, files) {
            return blobs;
        }
    }
    // One file broke the whole list: hash them one by one.
    files
        .iter()
        .map(|file| {
            let path = native(Path::new(""), &file.path)?;
            let output = hash_object(root, skills_dir).arg("--").arg(path).output().ok()?;
            output.status.success().then_some(())?;
            Oid::from_str(String::from_utf8_lossy(&output.stdout).trim()).ok()
        })
        .collect()
}

/// `git hash-object` for paths under `root`. Elsewhere than the library, Git
/// takes `root` for the library's work tree, so that a file's path picks the
/// same filters and attributes there.
fn hash_object(root: &Path, skills_dir: &Path) -> Command {
    let mut command = git_command();
    command.arg("-C").arg(root);
    if root != skills_dir {
        command.arg("--git-dir").arg(skills_dir.join(".git")).arg("--work-tree").arg(root);
    }
    command.arg("hash-object");
    command
}

fn hash_listed(root: &Path, skills_dir: &Path, files: &[&TrackedFile]) -> Result<Vec<Option<Oid>>> {
    let listing: Vec<u8> = files
        .iter()
        .flat_map(|file| git_path_bytes(&file.path).into_iter().chain([b'\n']))
        .collect();
    let output = output_with_input(hash_object(root, skills_dir).arg("--stdin-paths"), &listing)?;
    anyhow::ensure!(output.status.success(), "git hash-object failed");

    let blobs: Vec<Option<Oid>> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| Oid::from_str(line.trim()).ok())
        .collect();
    anyhow::ensure!(blobs.len() == files.len(), "git hash-object skipped a file");
    Ok(blobs)
}
