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
//!
//! A restore also brings back the snapshot's ignore files. A file that only a
//! rule added since keeps out of the backup would then be committed and
//! pushed, so the restore stops for it too (sm-clv).
//!
//! "Use remote" moves the local skill folder aside rather than deleting it,
//! so that a file saved after its check is not lost either (sm-wm7).

mod checked_removal;
mod hidden_edits;
mod ignore_rules;
#[cfg(test)]
mod tests;
mod use_remote_recovery;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail};
use git2::{Delta, FileMode, Oid, Repository, Tree, TreeWalkMode, TreeWalkResult};
use unicode_normalization::UnicodeNormalization;

use super::git_backup::{self, STANDARD_IGNORES};
use super::git_command::git_command;
use hidden_edits::TrackedFile;
use ignore_rules::IgnoreRules;
#[cfg(test)]
pub(crate) use use_remote_recovery::{
    hooks as use_remote_hooks, recover_unlocked as recover_use_remote_unlocked,
    recover_waiting as recover_use_remote_waiting,
};
pub(crate) use use_remote_recovery::{UseRemoteRecovery, recover_at_startup as recover_use_remote_at_startup};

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

    let exposed = files_the_restore_lets_in(&repo, &safety, &target_tree)?;
    if !exposed.is_empty() {
        return Err(letting_in(&exposed));
    }
    Ok(())
}

/// Stops a restore that has checked out its snapshot and the app's own
/// ignore lines, when files that neither the index nor any rule holds are
/// on disk, apart from `app_files`. Each was kept out of the backup before,
/// or arrived during the restore: the next backup would take it (sm-clv).
pub(crate) fn ensure_restore_lets_nothing_in(skills_dir: &Path, app_files: &[&str]) -> Result<()> {
    let let_in: BTreeSet<String> = git_records(skills_dir, &["ls-files", "--others", "--exclude-standard", "-z"])?
        .into_iter()
        // A nested repository is listed as its folder. A backup holds only
        // its commit id.
        .filter(|path| !path.ends_with('/') && !app_files.contains(&path.as_str()))
        .collect();
    if !let_in.is_empty() {
        return Err(letting_in(&let_in));
    }
    Ok(())
}

/// The bytes a restore wrote to its own files, by their paths in the library.
#[derive(Default)]
pub(crate) struct WrittenFiles(BTreeMap<String, Vec<u8>>);

impl WrittenFiles {
    /// Notes what the restore just wrote to `path`. A file it left absent is
    /// not noted.
    pub(crate) fn note(&mut self, skills_dir: &Path, path: &str) -> Result<()> {
        match std::fs::read(skills_dir.join(path)) {
            Ok(bytes) => {
                self.0.insert(path.to_string(), bytes);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.0.remove(path);
            }
            Err(e) => return Err(e).with_context(|| format!("failed to read {path}")),
        }
        Ok(())
    }

    /// Whether `path` still holds what the restore wrote to it.
    fn is_unchanged(&self, skills_dir: &Path, path: &str) -> bool {
        self.0.get(path).is_some_and(|written| std::fs::read(skills_dir.join(path)).ok().as_ref() == Some(written))
    }
}

/// Stops the rollback of a failed restore from the tree `target_tree`, which
/// the index holds, to the safety snapshot `safety_tree` that would overwrite
/// or delete a file neither tree holds: one saved while the restore ran
/// (Codex #7). `read-tree --reset -u` writes every path the trees differ at
/// and every tracked file that differs from the index, and clears what is in
/// the way of either. Of the files the restore wrote itself, only those that
/// still hold what it wrote may go.
pub(crate) fn ensure_rollback_loses_nothing(
    skills_dir: &Path,
    safety_tree: Oid,
    target_tree: Oid,
    written: &WrittenFiles,
) -> Result<()> {
    let repo = open_repository(skills_dir)?;
    let (safety_tree, target_tree) = (repo.find_tree(safety_tree)?, repo.find_tree(target_tree)?);

    let mut rewritten = BTreeSet::new();
    for delta in repo.diff_tree_to_tree(Some(&target_tree), Some(&safety_tree), None)?.deltas() {
        for file in [delta.old_file(), delta.new_file()] {
            rewritten.extend(file.path_bytes().map(git_path_text));
        }
    }
    rewritten.extend(git_records(skills_dir, &["diff-files", "--name-only", "-z"])?);
    rewritten.extend(hidden_edits::assumed_unchanged(skills_dir)?);

    let mut saved = BTreeSet::new();
    for path in rewritten.iter().filter(|path| !written.is_unchanged(skills_dir, path)) {
        files_at_and_in_the_way(skills_dir, path, &mut saved)?;
    }
    for tree in [&target_tree, &safety_tree] {
        let held = files_held_by(skills_dir, tree, &saved)?;
        saved.retain(|file| !held.contains(file));
    }
    if !saved.is_empty() {
        bail!("{LOST_FILES} were saved while it ran: {}", name_paths(&saved));
    }
    Ok(())
}

/// Adds the files on disk at `path`, below it when it is a folder, and in
/// place of a folder above it. A path this system has no name for counts as
/// one of them.
fn files_at_and_in_the_way(skills_dir: &Path, path: &str, files: &mut BTreeSet<String>) -> Result<()> {
    let Some(relative) = native(Path::new(""), path) else {
        files.insert(path.to_string());
        return Ok(());
    };
    for folder in parent_folders(path) {
        let is_file = native(skills_dir, folder)
            .and_then(|folder| std::fs::symlink_metadata(folder).ok())
            .is_some_and(|found| !found.is_dir());
        if is_file {
            files.insert(folder.to_string());
            return Ok(());
        }
    }
    let mut found = Vec::new();
    collect_files(skills_dir, &relative, &mut found)?;
    files.extend(found);
    Ok(())
}

/// The files of `files` whose bytes on disk `tree` holds at their paths.
fn files_held_by(skills_dir: &Path, tree: &Tree, files: &BTreeSet<String>) -> Result<HashSet<String>> {
    let tracked: Vec<TrackedFile> = files
        .iter()
        .filter_map(|file| {
            let entry = tree.get_path(&native(Path::new(""), file)?).ok()?;
            holds_bytes(entry.filemode()).then(|| TrackedFile { path: file.clone(), blob: entry.id() })
        })
        .collect();
    let edits = hidden_edits::find(skills_dir, &tracked)?;
    Ok(tracked
        .into_iter()
        .map(|file| file.path)
        .filter(|file| !edits.changed.contains(file))
        .collect())
}

fn letting_in(paths: &BTreeSet<String>) -> anyhow::Error {
    anyhow::anyhow!(
        "Restore stopped: the snapshot's ignore rules would let {LOST_FILES} into the backup: {} \
         — move them out of the library, then try again",
        name_paths(paths)
    )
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
        if let (Some(path), true) = (old.path_bytes(), holds_bytes(i32::from(old.mode()))) {
            rewritten.push(TrackedFile { path: git_path_text(path), blob: old.id() });
        }
    }

    for path in hidden_edits::assumed_unchanged(skills_dir)? {
        let Some(relative) = native(Path::new(""), &path) else {
            // No name for it here to read it by: it counts as changed.
            rewritten.push(TrackedFile { path, blob: Oid::zero() });
            continue;
        };
        let Ok(entry) = safety_tree.get_path(&relative) else {
            continue;
        };
        if holds_bytes(entry.filemode()) {
            rewritten.push(TrackedFile { path, blob: entry.id() });
        }
    }
    Ok(rewritten)
}

/// The local-only files that the ignore rules a restore to `target_tree`
/// leaves on disk no longer keep out of the backup, named as
/// [`SafetySnapshot::outermost_local_only`] names them.
///
/// The rules after the restore are the target tree's ignore files, the
/// untracked ones the checkout leaves alone, the library's root file as the
/// restore rebuilds it, and the user's own. Git matches them in a repository
/// of their own: the live `.gitignore` files are still the ones before the
/// restore, whatever the index says.
fn files_the_restore_lets_in(
    repo: &Repository,
    safety: &SafetySnapshot,
    target_tree: &Tree,
) -> Result<BTreeSet<String>> {
    let skills_dir = safety.skills_dir;
    let ignored = git_records(skills_dir, &["ls-files", "--others", "--ignored", "--exclude-standard", "-z"])?;
    let disposable: HashSet<String> = disposable_files(skills_dir)?
        .iter()
        .map(|file| safety.key(file))
        .collect();
    let private: Vec<String> = ignored
        .iter()
        // A nested repository is listed as its folder. A backup holds only
        // its commit id.
        .filter(|file| !file.ends_with('/') && !disposable.contains(&safety.key(file)))
        .cloned()
        .collect();
    if private.is_empty() {
        return Ok(BTreeSet::new());
    }

    let rules = IgnoreRules::new(skills_dir)?;
    for file in ignored.iter().filter(|file| is_ignore_file(file)) {
        let on_disk = native(skills_dir, file).with_context(|| format!("cannot read {file} here"))?;
        rules.write(file, &std::fs::read(on_disk)?)?;
    }
    let mut root_rules = String::new();
    let mut failure = None;
    target_tree.walk(TreeWalkMode::PreOrder, |folder, entry| {
        let path = format!("{folder}{}", git_path_text(entry.name_bytes()));
        if !is_ignore_file(&path) || !holds_bytes(entry.filemode()) {
            return TreeWalkResult::Ok;
        }
        let written = repo.find_blob(entry.id()).map_err(anyhow::Error::from).and_then(|blob| {
            if path == ".gitignore" {
                root_rules = String::from_utf8_lossy(blob.content()).into_owned();
                Ok(())
            } else {
                rules.write(&path, blob.content())
            }
        });
        match written {
            Ok(()) => TreeWalkResult::Ok,
            Err(e) => {
                failure = Some(e);
                TreeWalkResult::Abort
            }
        }
    })?;
    if let Some(e) = failure {
        return Err(e.context("failed to read the snapshot's ignore files"));
    }
    let section = git_backup::oversized_section_lines(skills_dir, &oversized_after_restore(safety, target_tree))?;
    rules.write(".gitignore", git_backup::root_gitignore_after_restore(&root_rules, &section).as_bytes())?;

    let still_ignored = rules.ignored(&private)?;
    Ok(private
        .iter()
        .filter(|file| !still_ignored.contains(*file))
        .map(|file| safety.outermost_local_only(file))
        .collect())
}

fn is_ignore_file(path: &str) -> bool {
    path == ".gitignore" || path.ends_with("/.gitignore")
}

/// The oversized skill folders that the restore keeps out of the backup: those
/// the target tree does not track and that hold no file the safety snapshot
/// holds, so the checkout leaves them as they are. Should the restore's own
/// pass keep out fewer, [`ensure_restore_lets_nothing_in`] stops it.
fn oversized_after_restore(safety: &SafetySnapshot, target_tree: &Tree) -> Vec<String> {
    let (folders, _) = git_backup::oversized_skill_dirs(safety.skills_dir, git_backup::skill_size_limit());
    folders
        .into_iter()
        .map(|(folder, _)| folder)
        .filter(|folder| {
            target_tree.get_path(Path::new(folder)).is_err()
                && !safety.folders.contains(&safety.key(folder))
        })
        .collect()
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
/// it prints a path without quoting it. Paths in them are in the form of
/// [`git_path_text`].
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
        .map(git_path_text)
        .collect())
}

/// Runs `command` with `input` on its standard input. Git answers path by
/// path while it reads them, so its output is read as the input is written:
/// a pipe left full on either side would stop both for good, with the
/// library locked.
fn output_with_input(command: &mut Command, input: &[u8]) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run git")?;
    let mut stdin = child.stdin.take().context("git takes no input")?;
    let (written, output) = std::thread::scope(|scope| {
        // The input closes when the thread ends, and Git then finishes.
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output();
        (writer.join(), output)
    });
    let output = output.context("failed to run git")?;
    written
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        .context("failed to pass the paths to git")?;
    Ok(output)
}

/// A path as Git holds it, as text that keeps every byte: UTF-8 stays as it
/// is, and any other byte becomes a NUL and its two hex digits. No path holds
/// a NUL, so no two paths share a text, and [`native`] finds the very file.
fn git_path_text(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        for byte in chunk.invalid() {
            let _ = write!(text, "\0{byte:02x}");
        }
    }
    text
}

/// The bytes of a path that [`git_path_text`] wrote.
fn git_path_bytes(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut parts = text.split('\0');
    bytes.extend_from_slice(parts.next().unwrap_or_default().as_bytes());
    for part in parts {
        let (hex, rest) = part.split_at(2.min(part.len()));
        bytes.extend(u8::from_str_radix(hex, 16).ok());
        bytes.extend_from_slice(rest.as_bytes());
    }
    bytes
}

/// Where the file at `path`, in the form of [`git_path_text`], is under
/// `root`: by its very bytes on Unix. Elsewhere a path that is not UTF-8 has
/// no name to find it by, and `None` says so: never a file of a name close
/// to it.
fn native(root: &Path, path: &str) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(root.join(std::ffi::OsStr::from_bytes(&git_path_bytes(path))))
    }
    #[cfg(not(unix))]
    {
        (!path.contains('\0')).then(|| root.join(path))
    }
}

/// The paths in the library of the files and links at or below `path` under
/// `root`, a folder laid out as the library is.
fn collect_files(root: &Path, path: &Path, files: &mut Vec<String>) -> Result<()> {
    let found = match std::fs::symlink_metadata(root.join(path)) {
        Ok(found) => found,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    if !found.is_dir() {
        files.push(with_slashes(path));
        return Ok(());
    }
    let entries = std::fs::read_dir(root.join(path))
        .with_context(|| format!("failed to read {}", path.display()))?;
    for entry in entries {
        collect_files(root, &path.join(entry?.file_name()), files)?;
    }
    Ok(())
}

/// `path` as Git writes it, on Windows too, in the form of [`git_path_text`].
fn with_slashes(path: &Path) -> String {
    let parts: Vec<_> = path.iter().map(|part| git_path_text(part.as_encoded_bytes())).collect();
    parts.join("/")
}

/// `a` and `a/b` for `a/b/c.md`.
fn parent_folders(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(end, _)| &path[..end])
}

fn name_paths(paths: &BTreeSet<String>) -> String {
    // A byte that is not UTF-8 shows as `\xNN`.
    let named: Vec<String> = paths
        .iter()
        .take(MAX_NAMED_PATHS)
        .map(|path| path.replace('\0', "\\x"))
        .collect();
    let named = named.join(", ");
    match paths.len().saturating_sub(MAX_NAMED_PATHS) {
        0 => named,
        rest => format!("{named} and {rest} more"),
    }
}
