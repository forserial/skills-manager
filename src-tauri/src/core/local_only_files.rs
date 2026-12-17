//! sm-tw2: files whose only copy is in the library folder.
//!
//! A snapshot restore and "Use remote" take a safety snapshot first, and the
//! app then says that the step can be undone. Ignore rules keep some files out
//! of every commit, the safety snapshot included, so for those files it cannot.
//! Both operations ask here before they change anything, and stop with the
//! paths of the files that would be lost.
//!
//! Only two kinds of file may be replaced or removed: those that the safety
//! snapshot holds, and those that match the app's own standard ignore lines.
//! Every other file stops the operation, whoever wrote the rule that ignores it
//! and also when there is no rule: Git never lists the content of a repository
//! inside a skill, for example. A tracked file counts as held only when its
//! bytes on disk are the ones the snapshot holds (sm-awi).
//!
//! Both checks take the trees by id, resolved once before the operation: a
//! tag that moves or goes away meanwhile changes nothing (sm-awi).

mod hidden_edits;

use std::collections::{BTreeSet, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use git2::{Delta, FileMode, Oid, Repository, Tree};
use unicode_normalization::UnicodeNormalization;

use super::git_backup::STANDARD_IGNORES;
use super::git_command::git_command;
use hidden_edits::TrackedFile;

/// Part of both messages. `src/lib/gitErrors.ts` looks for these words, to show
/// such a message as it is.
const LOST_FILES: &str = "files that no backup holds";

/// How many paths a message names before it only counts the rest.
const MAX_NAMED_PATHS: usize = 5;

/// Stops a restore from the tree `safety_tree`, the safety snapshot just taken,
/// to the tree `target_tree` that would replace or overwrite a file no backup
/// holds.
pub(crate) fn ensure_restore_loses_nothing(
    skills_dir: &Path,
    safety_tree: Oid,
    target_tree: Oid,
) -> Result<()> {
    let repo = open_repository(skills_dir)?;
    let safety = SafetySnapshot::read(&repo, skills_dir, safety_tree)?;
    let (safety_tree, target_tree) = (repo.find_tree(safety_tree)?, repo.find_tree(target_tree)?);

    let edits = hidden_edits::find(
        skills_dir,
        &files_the_restore_rewrites(&repo, skills_dir, &safety_tree, &target_tree)?,
    )?;
    let mut in_the_way = paths_in_the_way(&repo, &safety, &safety_tree, &target_tree)?;
    in_the_way.extend(edits.folders);
    let mut lost = safety.local_only_paths(&in_the_way)?;
    lost.extend(edits.changed);
    if !lost.is_empty() {
        bail!(
            "Restore stopped: it would replace {LOST_FILES}: {} \
             — move them out of the library, then try again",
            name_paths(&lost)
        );
    }
    Ok(())
}

/// Stops a "Use remote" that would remove a file no backup holds along with
/// the local skill folder. `safety_tree` is the safety snapshot just taken.
pub(crate) fn ensure_use_remote_loses_nothing(
    skills_dir: &Path,
    safety_tree: Oid,
    skill_path: &str,
) -> Result<()> {
    let safety = SafetySnapshot::read(&open_repository(skills_dir)?, skills_dir, safety_tree)?;

    let mut lost = safety.local_only_paths(&BTreeSet::from([PathBuf::from(skill_path)]))?;
    let folder = format!("{skill_path}/");
    let tracked: Vec<TrackedFile> = safety
        .tracked
        .iter()
        .filter(|file| file.path.starts_with(&folder))
        .cloned()
        .collect();
    // A folder in place of a tracked file is in the skill folder, and the
    // check above already looked through it.
    lost.extend(hidden_edits::find(skills_dir, &tracked)?.changed);
    if !lost.is_empty() {
        bail!(
            "\"Use remote\" stopped: it would delete {LOST_FILES}: {} \
             — move them out of the library, then try again, or keep the local version \
             with \"Keep mine\" or \"Keep both\"",
            name_paths(&lost)
        );
    }
    Ok(())
}

fn open_repository(skills_dir: &Path) -> Result<Repository> {
    Repository::open(skills_dir).context("failed to open skills repository")
}

/// What is on disk where the target tree has a path that the safety snapshot
/// does not have.
fn paths_in_the_way(
    repo: &Repository,
    safety: &SafetySnapshot,
    safety_tree: &Tree,
    target_tree: &Tree,
) -> Result<BTreeSet<PathBuf>> {
    let diff = repo.diff_tree_to_tree(Some(safety_tree), Some(target_tree), None)?;

    let mut in_the_way = BTreeSet::new();
    for delta in diff.deltas().filter(|delta| delta.status() == Delta::Added) {
        let added = delta.new_file();
        let Some(needed) = added.path() else { continue };
        match safety.occupant(needed)? {
            // All Git needs for a nested repository is a folder. It leaves an
            // existing one alone.
            Some((_, OnDisk::Folder)) if added.mode() == FileMode::Commit => {}
            Some((path, _)) => {
                in_the_way.insert(path);
            }
            None => {}
        }
    }
    Ok(in_the_way)
}

/// The tracked files whose working copy `read-tree --reset -u` rewrites or
/// deletes: those the target tree changes or lacks, and those marked
/// assume-unchanged, which Git rewrites whenever their size or time changed.
fn files_the_restore_rewrites(
    repo: &Repository,
    skills_dir: &Path,
    safety_tree: &Tree,
    target_tree: &Tree,
) -> Result<Vec<TrackedFile>> {
    let diff = repo.diff_tree_to_tree(Some(safety_tree), Some(target_tree), None)?;
    let mut rewritten = Vec::new();
    for delta in diff.deltas().filter(|delta| delta.status() != Delta::Added) {
        let old = delta.old_file();
        if let (Some(path), true) = (old.path(), holds_bytes(i32::from(old.mode()))) {
            rewritten.push(TrackedFile { path: with_slashes(path), blob: old.id() });
        }
    }

    for path in hidden_edits::assumed_unchanged(skills_dir)? {
        let Ok(entry) = safety_tree.get_path(Path::new(&path)) else {
            continue;
        };
        if holds_bytes(entry.filemode()) {
            rewritten.push(TrackedFile { path, blob: entry.id() });
        }
    }
    Ok(rewritten)
}

/// A file or a link: a tree entry whose bytes a commit holds. A nested
/// repository's entry holds only a commit id.
fn holds_bytes(mode: i32) -> bool {
    const KIND: i32 = 0o170000;
    matches!(mode & KIND, 0o100000 | 0o120000)
}

enum OnDisk {
    File,
    Folder,
}

/// The files that the safety snapshot holds and the folders they are in, by
/// [`Self::key`].
struct SafetySnapshot<'a> {
    skills_dir: &'a Path,
    ignores_case: bool,
    composes_unicode: bool,
    files: HashSet<String>,
    folders: HashSet<String>,
    /// The same files with their blobs, as Git writes their paths.
    tracked: Vec<TrackedFile>,
}

impl<'a> SafetySnapshot<'a> {
    fn read(repo: &Repository, skills_dir: &'a Path, tree: Oid) -> Result<Self> {
        let config = repo.config()?;
        let is_set = |name| config.get_bool(name).unwrap_or(false);
        let mut safety = Self {
            skills_dir,
            ignores_case: is_set("core.ignorecase"),
            composes_unicode: is_set("core.precomposeunicode"),
            files: HashSet::new(),
            folders: HashSet::new(),
            tracked: Vec::new(),
        };
        for entry in git_records(skills_dir, &["ls-tree", "-r", "-z", &tree.to_string()])? {
            let unexpected = || format!("unexpected git ls-tree output: {entry}");
            let (info, path) = entry.split_once('\t').with_context(unexpected)?;
            let mut info = info.split(' ');
            let (Some(mode), Some(_), Some(blob)) = (info.next(), info.next(), info.next()) else {
                bail!(unexpected());
            };
            // The snapshot holds the commit id of a nested repository, not its
            // files.
            if !holds_bytes(i32::from_str_radix(mode, 8).with_context(unexpected)?) {
                continue;
            }
            for folder in parent_folders(path) {
                safety.folders.insert(safety.key(folder));
            }
            safety.files.insert(safety.key(path));
            safety.tracked.push(TrackedFile {
                path: path.to_string(),
                blob: Oid::from_str(blob).with_context(unexpected)?,
            });
        }
        Ok(safety)
    }

    /// Equal for two spellings that Git takes for one path in this library.
    /// Without this, a file that HEAD holds under another spelling would look
    /// local-only on Windows and macOS. It must not match more than Git does, or
    /// a local-only file would pass for a file that HEAD holds.
    fn key(&self, path: &str) -> String {
        let path = if self.composes_unicode {
            path.nfc().collect()
        } else {
            path.to_string()
        };
        if self.ignores_case {
            path.to_ascii_lowercase()
        } else {
            path
        }
    }

    /// What Git finds at `path`. It takes a link for a file, except that it goes
    /// through a Windows junction and backs up the files behind it.
    fn on_disk(&self, path: &Path) -> Result<Option<OnDisk>> {
        let found = match std::fs::symlink_metadata(self.skills_dir.join(path)) {
            Ok(found) => found,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        let is_folder = found.is_dir()
            || (found.is_symlink() && self.folders.contains(&self.key(&with_slashes(path))));
        Ok(Some(if is_folder { OnDisk::Folder } else { OnDisk::File }))
    }

    /// What has to go before something else can be written at `needed`: the file
    /// or folder there, or a file where one of its parent folders has to be.
    fn occupant(&self, needed: &Path) -> Result<Option<(PathBuf, OnDisk)>> {
        let mut path = PathBuf::new();
        for part in needed.components() {
            path.push(part);
            match self.on_disk(&path)? {
                None => return Ok(None),
                Some(OnDisk::File) => return Ok(Some((path, OnDisk::File))),
                Some(OnDisk::Folder) => {}
            }
        }
        Ok(Some((path, OnDisk::Folder)))
    }

    /// The local-only files at or below `paths`. A folder that has nothing in
    /// the backup stands for all the files in it.
    fn local_only_paths(&self, paths: &BTreeSet<PathBuf>) -> Result<BTreeSet<String>> {
        let mut files = Vec::new();
        for path in paths {
            self.add_files_at(path, &mut files)?;
        }
        files.retain(|file| !self.files.contains(&self.key(file)));
        if files.is_empty() {
            return Ok(BTreeSet::new());
        }

        let disposable: HashSet<String> = disposable_files(self.skills_dir)?
            .iter()
            .map(|file| self.key(file))
            .collect();
        Ok(files
            .iter()
            .filter(|file| !disposable.contains(&self.key(file)))
            .map(|file| self.outermost_local_only(file))
            .collect())
    }

    fn add_files_at(&self, path: &Path, files: &mut Vec<String>) -> Result<()> {
        match self.on_disk(path)? {
            None => {}
            Some(OnDisk::File) => files.push(with_slashes(path)),
            Some(OnDisk::Folder) => {
                let folder = std::fs::read_dir(self.skills_dir.join(path))
                    .with_context(|| format!("failed to read {}", path.display()))?;
                for entry in folder {
                    self.add_files_at(&path.join(entry?.file_name()), files)?;
                }
            }
        }
        Ok(())
    }

    /// The outermost folder around `file` that has nothing in the backup, with
    /// a `/` at the end, or else the file itself.
    fn outermost_local_only(&self, file: &str) -> String {
        parent_folders(file)
            .find(|folder| !self.folders.contains(&self.key(folder)))
            .map_or_else(|| file.to_string(), |folder| format!("{folder}/"))
    }
}

/// The files outside the backup that match the app's standard ignore lines. Git
/// does the matching, so a line means the same here as in `.gitignore`.
fn disposable_files(skills_dir: &Path) -> Result<Vec<String>> {
    let mut args = vec!["ls-files", "--others", "--ignored", "-z"];
    for line in STANDARD_IGNORES {
        args.extend(["--exclude", line]);
    }
    git_records(skills_dir, &args)
}

/// Runs a Git command that prints records separated by NUL, which is also how
/// it prints a path without quoting it.
fn git_records(skills_dir: &Path, args: &[&str]) -> Result<Vec<String>> {
    let output = git_command()
        .arg("-C")
        .arg(skills_dir)
        .args(args)
        .output()
        .context("failed to run git")?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args[0], error.trim());
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .map(|record| String::from_utf8_lossy(record).into_owned())
        .collect())
}

/// `path` as Git writes it, on Windows too.
fn with_slashes(path: &Path) -> String {
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    parts.join("/")
}

/// `a` and `a/b` for `a/b/c.md`.
fn parent_folders(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(end, _)| &path[..end])
}

fn name_paths(paths: &BTreeSet<String>) -> String {
    let named: Vec<&str> = paths
        .iter()
        .take(MAX_NAMED_PATHS)
        .map(String::as_str)
        .collect();
    let named = named.join(", ");
    match paths.len().saturating_sub(MAX_NAMED_PATHS) {
        0 => named,
        rest => format!("{named} and {rest} more"),
    }
}
