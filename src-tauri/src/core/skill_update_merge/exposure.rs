//! Files no backup holds, on update and replacement (sm-21g).
//!
//! A skill folder can hold files its `.gitignore` keeps out of the library
//! backup: an owner's private notes, say. They exist only on this disk. A
//! change to the folder must not lose them, put upstream's file over one, or
//! change the ignore rules so that the next backup commits one:
//! - [`ensure_update_keeps_local_only`] runs before an update writes the
//!   library or keeps a held merge, against what it would write;
//! - [`ensure_replacement_keeps_local_only`] runs before a reinstall,
//!   re-import or re-point writes a new tree over the folder.
//!
//! Each stops with the relative paths of the files concerned and nothing of
//! their content: the rules are asked of a throwaway repository that holds
//! only ignore rules, so no file of the skill is ever copied, logged or kept
//! for "open both versions".
//!
//! A file counts as local-only when the rules the library backup applies
//! ignore it (every source Git reads, see [`IgnoreRules`]) and it is neither
//! disposable nor a file upstream shipped as it is (an unchanged baseline
//! file), which is upstream's to change. Without a baseline, every ignored
//! file counts.

use anyhow::{bail, Context, Result};
use git2::{ConfigLevel, Repository};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use super::ignore_files::{exception_reaches_further, keeps_every_rule};
use crate::core::baseline::{
    folded_sha256, ignore_file_paths, ignore_files_of, same_ignore_files, slash_path, BaselineFile,
    IgnoreFile, GITIGNORE,
};
use crate::core::central_repo;
use crate::core::git_command::git_command;

/// How many paths a message names before it only counts the rest.
const MAX_NAMED_PATHS: usize = 5;

/// Names nobody would miss: what comes back when the skill runs, as
/// `removals` treats it, and what the library's standard ignore lines
/// (`git_backup::STANDARD_IGNORES`) leave out as disposable.
fn is_disposable(name: &str) -> bool {
    matches!(
        name,
        "__pycache__" | ".DS_Store" | "Thumbs.db" | ".skills-manager.lock"
    ) || name.ends_with(".pyc")
        || name.ends_with(".tmp")
}

/// What an update writes from the trees it built.
#[derive(Debug, Clone, Copy)]
pub enum Written<'a> {
    /// The tree it puts in place of the library copy: upstream's for an
    /// update that does not merge, the merged tree otherwise.
    Tree(&'a Path),
    /// Nothing in the library: a held merge keeps copies of these conflicted
    /// files for "open both versions", and its rules are checked again when
    /// the resolved merge is applied.
    HeldCopies(&'a [String]),
}

/// Stop an update that would put upstream's file at the path of a
/// local-only file of `library` (a tracked file there, also when the names
/// differ only in case or Unicode form, and also with the same bytes: it
/// would join the baseline as upstream's and lose its protection), or that
/// would write what `written` says over a local-only file it keeps: rules
/// that no longer ignore it, or a copy of it kept for a held merge.
/// `upstream` is the staged upstream tree; `baseline_files` is the
/// baseline's content manifest, when known.
pub fn ensure_update_keeps_local_only(
    library: &Path,
    upstream: &Path,
    written: Written<'_>,
    baseline_files: Option<&[BaselineFile]>,
) -> Result<()> {
    let local_only = local_only_files(library, baseline_files)?;
    if local_only.is_empty() {
        return Ok(());
    }
    let upstream_files = case_folded_files(upstream)?;
    let (replaced, kept): (Vec<String>, Vec<String>) = local_only
        .into_iter()
        .partition(|path| upstream_files.contains_key(&case_fold(path)));
    let (uncovered, copied) = match written {
        Written::Tree(tree) => (uncovered_files(library, tree, &kept)?, Vec::new()),
        Written::HeldCopies(paths) => {
            let copied = kept
                .into_iter()
                .filter(|path| paths.contains(path))
                .collect();
            (Vec::new(), copied)
        }
    };
    refuse_if_any("Update", "replace", &replaced, &uncovered)?;
    if !copied.is_empty() {
        bail!(
            "Update stopped: holding the merge would keep copies of files that no backup \
             holds: {} — move them out of the skill folder, then try again",
            name_paths(&copied)
        );
    }
    Ok(())
}

/// Which local-only files of a folder a replacement stops for. Which ones
/// the folder holds is always checked: the content hash cannot tell, as it
/// counts the files the rules ignore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckFiles {
    /// Those the new tree would replace with other bytes. One it lacks is
    /// listed for approval as a removal (#256), which asks first.
    Replaced,
    /// Those the new tree would replace or delete: nobody is asked.
    ReplacedOrDeleted,
}

/// Stop `action` (a reinstall, re-import or re-point writing `incoming` over
/// `existing`) when it would:
/// - drop an ignore rule of a `.gitignore` in `existing` that `incoming`
///   lacks or overrides, unless that file is upstream's own as `recorded` in
///   the baseline;
/// - replace or delete a local-only file of `existing`, as `check` says;
/// - keep a local-only file under rules that no longer ignore it.
///
/// `baseline_files` is the baseline's content manifest, when known.
pub fn ensure_replacement_keeps_local_only(
    action: &str,
    existing: &Path,
    incoming: &Path,
    recorded: Option<&[IgnoreFile]>,
    baseline_files: Option<&[BaselineFile]>,
    check: CheckFiles,
) -> Result<()> {
    let dropped = dropped_rule_files(existing, incoming, recorded)?;
    if !dropped.is_empty() {
        bail!(
            "{action} stopped: the new version's ignore rules lack rules of {} that keep files \
             out of the backup — add those rules to the new version, or move the files they \
             protect out of the skill folder and remove the rules, then try again",
            name_paths(&dropped)
        );
    }
    let mut lost = Vec::new();
    let mut kept = Vec::new();
    for path in local_only_files(existing, baseline_files)? {
        let theirs = incoming.join(&path);
        if !is_file(&theirs) {
            if check == CheckFiles::ReplacedOrDeleted {
                lost.push(path);
            }
        } else if same_bytes(&existing.join(&path), &theirs)? {
            kept.push(path);
        } else {
            lost.push(path);
        }
    }
    let uncovered = uncovered_files(existing, incoming, &kept)?;
    let verb = match check {
        CheckFiles::ReplacedOrDeleted => "replace or remove",
        CheckFiles::Replaced => "replace",
    };
    refuse_if_any(action, verb, &lost, &uncovered)
}

/// The `.gitignore` files of `existing` whose rules `incoming` would drop:
/// its file at the same path keeps fewer of them, or a `.gitignore` of its
/// further down adds or moves an exception, which could take an ignored
/// path back out.
fn dropped_rule_files(
    existing: &Path,
    incoming: &Path,
    recorded: Option<&[IgnoreFile]>,
) -> Result<Vec<String>> {
    let upstream_own: HashMap<&str, &str> = recorded
        .unwrap_or_default()
        .iter()
        .map(|file| (file.path.as_str(), file.sha256.as_str()))
        .collect();
    let incoming_files = ignore_file_paths(incoming)?;
    let mut dropped = Vec::new();
    for file in ignore_files_of(existing)? {
        if upstream_own.get(file.path.as_str()) == Some(&file.sha256.as_str()) {
            continue;
        }
        let ours = std::fs::read(existing.join(&file.path))
            .with_context(|| format!("failed to read {}", file.path))?;
        let theirs = read_if_present(&incoming.join(&file.path))?;
        if !keeps_every_rule(&theirs, &ours)
            || overridden_below(existing, incoming, &file.path, &incoming_files)?
        {
            dropped.push(file.path);
        }
    }
    Ok(dropped)
}

/// Whether a `.gitignore` of `incoming` in a folder below the one at `path`
/// has an exception that reaches further than in the same file of
/// `existing`, by [`exception_reaches_further`].
fn overridden_below(
    existing: &Path,
    incoming: &Path,
    path: &str,
    incoming_files: &[String],
) -> Result<bool> {
    let folder = path.strip_suffix(GITIGNORE).unwrap_or_default();
    for nested in incoming_files
        .iter()
        .filter(|nested| nested.as_str() != path && nested.starts_with(folder))
    {
        let theirs = std::fs::read(incoming.join(nested))
            .with_context(|| format!("failed to read {nested}"))?;
        if exception_reaches_further(&theirs, &read_if_present(&existing.join(nested))?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The files of `dir` that the rules in force ignore and that are not
/// upstream's unchanged files. Sorted.
pub(crate) fn local_only_files(
    dir: &Path,
    baseline_files: Option<&[BaselineFile]>,
) -> Result<Vec<String>> {
    let shipped: HashMap<&str, &str> = baseline_files
        .unwrap_or_default()
        .iter()
        .map(|file| (file.path.as_str(), file.sha256.as_str()))
        .collect();
    let paths: Vec<String> = file_paths(dir)?
        .into_iter()
        .filter(|path| path.rsplit('/').next() != Some(GITIGNORE))
        .collect();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let ignored = IgnoreRules::new(dir, dir)?.ignored(&paths)?;
    let mut local_only = Vec::new();
    for path in paths.into_iter().filter(|path| ignored.contains(path)) {
        if let Some(sha) = shipped.get(path.as_str()) {
            let bytes =
                std::fs::read(dir.join(&path)).with_context(|| format!("failed to read {path}"))?;
            if folded_sha256(&bytes) == *sha {
                continue;
            }
        }
        local_only.push(path);
    }
    Ok(local_only)
}

/// Same local-only classification as [`local_only_files`], operating on an
/// already-captured single-walk list of `(path, folded_sha256)` entries so
/// callers avoid a second disk walk or TOCTOU drift between observation and
/// ignore-rule evaluation (`CODEX-W2-2`, `CODEX-W2-6`).
pub(crate) fn local_only_files_for_observed(
    dir: &Path,
    observed_content: &[BaselineFile],
    has_dir_ignores: bool,
    baseline_files: Option<&[BaselineFile]>,
) -> Result<Vec<String>> {
    if observed_content.is_empty() {
        return Ok(Vec::new());
    }
    let in_library = central_repo::relative_below(dir, &central_repo::skills_dir())
        .is_some_and(|relative| !relative.as_os_str().is_empty());
    if !has_dir_ignores && !in_library {
        return Ok(Vec::new());
    }

    let shipped: HashMap<&str, &str> = baseline_files
        .unwrap_or_default()
        .iter()
        .map(|file| (file.path.as_str(), file.sha256.as_str()))
        .collect();
    let candidate_paths: Vec<String> = observed_content
        .iter()
        .filter(|file| {
            let name = file.path.rsplit('/').next().unwrap_or(&file.path);
            name != GITIGNORE && !file.path.split('/').any(is_disposable)
        })
        .map(|file| file.path.clone())
        .collect();
    if candidate_paths.is_empty() {
        return Ok(Vec::new());
    }

    let ignored = IgnoreRules::new(dir, dir)?.ignored(&candidate_paths)?;
    let mut local_only = Vec::new();
    for file in observed_content {
        if !ignored.contains(&file.path) {
            continue;
        }
        if shipped.get(file.path.as_str()) == Some(&file.sha256.as_str()) {
            continue;
        }
        local_only.push(file.path.clone());
    }
    local_only.sort();
    Ok(local_only)
}

/// The files among `kept` that `candidate` keeps and its `.gitignore` files
/// would no longer ignore.
fn uncovered_files(library: &Path, candidate: &Path, kept: &[String]) -> Result<Vec<String>> {
    let still_there: Vec<String> = kept
        .iter()
        .filter(|path| is_file(&candidate.join(path)))
        .cloned()
        .collect();
    if still_there.is_empty() || same_ignore_files(library, candidate)? {
        return Ok(Vec::new());
    }
    let ignored = IgnoreRules::new(library, candidate)?.ignored(&still_there)?;
    Ok(still_there
        .into_iter()
        .filter(|path| !ignored.contains(path))
        .collect())
}

/// Stop `action` when it would `verb` the `lost` files or leave the
/// `uncovered` files to the next backup.
fn refuse_if_any(action: &str, verb: &str, lost: &[String], uncovered: &[String]) -> Result<()> {
    let mut reasons = Vec::new();
    if !lost.is_empty() {
        reasons.push(format!(
            "it would {verb} files that no backup holds: {}",
            name_paths(lost)
        ));
    }
    if !uncovered.is_empty() {
        reasons.push(format!(
            "its ignore rules would no longer keep files that no backup holds out of the backup: {}",
            name_paths(uncovered)
        ));
    }
    if reasons.is_empty() {
        return Ok(());
    }
    bail!(
        "{action} stopped: {} — move them out of the skill folder, then try again",
        reasons.join("; ")
    )
}

/// Every regular file under `dir` outside `.git` and disposable names,
/// relative with `/` separators. Links are skipped, as the installer skips
/// them. Sorted.
fn file_paths(dir: &Path) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    let walk = WalkDir::new(dir).into_iter().filter_entry(|entry| {
        let name = entry.file_name().to_string_lossy();
        entry.depth() == 0 || (name != ".git" && !is_disposable(&name))
    });
    for entry in walk {
        let entry = entry.with_context(|| format!("failed to walk {}", dir.display()))?;
        if entry.file_type().is_file() {
            let relative = entry.path().strip_prefix(dir).unwrap_or(entry.path());
            paths.push(slash_path(relative));
        }
    }
    paths.sort();
    Ok(paths)
}

/// The files of `dir` by [`case_fold`], each with its path.
fn case_folded_files(dir: &Path) -> Result<HashMap<String, String>> {
    Ok(file_paths(dir)?
        .into_iter()
        .map(|path| (case_fold(&path), path))
        .collect())
}

/// One key for every spelling a case-insensitive or Unicode-normalizing file
/// system takes for one path. Wider than any one file system on purpose: a
/// collision found where there is none only stops an update.
fn case_fold(path: &str) -> String {
    path.nfc().collect::<String>().to_lowercase()
}

/// A file's bytes, empty when there is no file.
fn read_if_present(path: &Path) -> Result<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// The directory where Git keeps what a repository shares with its linked
/// worktrees, `info/exclude` among it: the one a linked worktree's
/// `git_dir` names in its `commondir` file, and `git_dir` itself otherwise.
/// (git2 0.19 has no `Repository::commondir`.)
fn common_dir(git_dir: &Path) -> Result<PathBuf> {
    let named = git_dir.join("commondir");
    match std::fs::read_to_string(&named) {
        Ok(common) => Ok(git_dir.join(common.trim_end_matches(['\n', '\r']))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(git_dir.to_path_buf()),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", named.display())),
    }
}

/// A regular file, not a link to one: the installer copies no links.
fn is_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

/// Byte for byte: a file whose line endings change is replaced too.
fn same_bytes(left: &Path, right: &Path) -> Result<bool> {
    let read = |path: &Path| {
        std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))
    };
    Ok(read(left)? == read(right)?)
}

fn name_paths(paths: &[String]) -> String {
    let named = paths
        .iter()
        .take(MAX_NAMED_PATHS)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match paths.len().saturating_sub(MAX_NAMED_PATHS) {
        0 => named,
        rest => format!("{named} and {rest} more"),
    }
}

/// The ignore rules the library backup applies to one skill folder, from
/// every source Git reads for it: the library repository's
/// `core.excludesFile` and `info/exclude`, the `.gitignore` files from the
/// library down to the folder, then those of the folder, matched with the
/// library's `core.ignorecase` and `core.precomposeunicode`. They are laid
/// out in a throwaway repository like the library's that holds them and
/// nothing else, and Git itself is asked there, so the answer follows its
/// own rules (precedence, order, negation, directory patterns, nested
/// files) without a file of the skill being read or copied. libgit2 is not
/// asked: it drops an exception that undoes no rule of its own file, where
/// Git lets it undo one from a file above. A folder outside the library has
/// only its own `.gitignore` files.
struct IgnoreRules {
    root: PathBuf,
    /// Where the folder sits in the throwaway repository, as in the library.
    prefix: String,
}

impl IgnoreRules {
    /// The rules for `skill_dir` with the `.gitignore` files of `rules_dir`
    /// in place of its own (the same directory for the rules in force).
    fn new(skill_dir: &Path, rules_dir: &Path) -> Result<Self> {
        let root =
            std::env::temp_dir().join(format!("skills-manager-ignore-{}", uuid::Uuid::new_v4()));
        let repo = match Repository::init(&root) {
            Ok(repo) => repo,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&root);
                return Err(err).context("failed to create a repository for ignore rules");
            }
        };
        let skills_dir = central_repo::skills_dir();
        let in_library = central_repo::relative_below(skill_dir, &skills_dir)
            .filter(|relative| !relative.as_os_str().is_empty());
        let prefix = in_library
            .as_deref()
            .map_or_else(|| folder_name(skill_dir), central_repo::slash_separated);
        let rules = Self { root, prefix };
        if in_library.is_some() {
            rules.add_library_rules(&repo, &skills_dir)?;
        }
        for file in ignore_files_of(rules_dir)? {
            let dest = rules.root.join(&rules.prefix).join(&file.path);
            copy_rules(&rules_dir.join(&file.path), &dest)?;
        }
        Ok(rules)
    }

    /// The library's rules above the folder: its `.gitignore` files on the
    /// way down, and what its repository adds, when it has one. `repo` is
    /// the throwaway repository.
    fn add_library_rules(&self, repo: &Repository, skills_dir: &Path) -> Result<()> {
        let parents = self
            .prefix
            .rsplit_once('/')
            .map_or("", |(parents, _)| parents);
        let mut folder = String::new();
        let mut folders = vec![String::new()];
        for part in parents.split('/').filter(|part| !part.is_empty()) {
            folder.push_str(part);
            folder.push('/');
            folders.push(folder.clone());
        }
        for folder in folders {
            let rules = format!("{folder}{GITIGNORE}");
            if skills_dir.join(&rules).is_file() {
                copy_rules(&skills_dir.join(&rules), &self.root.join(&rules))?;
            }
        }

        let Ok(library) = Repository::open(skills_dir) else {
            return Ok(());
        };
        let exclude = common_dir(library.path())?.join("info").join("exclude");
        if exclude.is_file() {
            copy_rules(&exclude, &repo.path().join("info").join("exclude"))?;
        }
        let settings = library
            .config()
            .context("failed to read the library's Git settings")?;
        let mut config = repo
            .config()
            .and_then(|config| config.open_level(ConfigLevel::Local))
            .context("failed to set up the repository for ignore rules")?;
        // Git takes a relative excludes file from the top of the work tree.
        if let Ok(excludes) = settings.get_path("core.excludesfile") {
            let excludes = skills_dir.join(excludes);
            config.set_str("core.excludesfile", &excludes.to_string_lossy())?;
        }
        for name in ["core.ignorecase", "core.precomposeunicode"] {
            config.set_bool(name, settings.get_bool(name).unwrap_or(false))?;
        }
        Ok(())
    }

    /// Which of `paths`, relative to the folder, the rules ignore.
    fn ignored(&self, paths: &[String]) -> Result<HashSet<String>> {
        let mut child = git_command()
            .arg("-C")
            .arg(&self.root)
            .args(["check-ignore", "--no-index", "-z", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to run git check-ignore")?;
        let mut stdin = child
            .stdin
            .take()
            .context("git check-ignore takes no input")?;
        let input: Vec<u8> = paths
            .iter()
            .flat_map(|path| format!("{}/{path}\0", self.prefix).into_bytes())
            .collect();
        // Written while the answer is read: either pipe can fill and wait
        // for the other.
        let (written, output) = std::thread::scope(|scope| {
            let writer = scope.spawn(move || stdin.write_all(&input));
            let output = child.wait_with_output();
            let written = writer
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the writer stopped")));
            (written, output)
        });
        let output = output.context("failed to run git check-ignore")?;
        // 0: some path is ignored; 1: none is.
        if !matches!(output.status.code(), Some(0 | 1)) {
            let error = String::from_utf8_lossy(&output.stderr);
            bail!("git check-ignore failed: {}", error.trim());
        }
        written.context("failed to write to git check-ignore")?;
        let in_folder = format!("{}/", self.prefix);
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|record| std::str::from_utf8(record).ok())
            .filter_map(|path| path.strip_prefix(&in_folder))
            .map(str::to_string)
            .collect())
    }
}

/// Copy an ignore-rules file to `dest` in the throwaway repository.
fn copy_rules(source: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, dest).with_context(|| format!("failed to read {}", source.display()))?;
    Ok(())
}

impl Drop for IgnoreRules {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn folder_name(dir: &Path) -> String {
    dir.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "skill".to_string())
}

#[cfg(test)]
mod tests;
