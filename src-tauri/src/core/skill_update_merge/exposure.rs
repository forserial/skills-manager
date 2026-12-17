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
//! only `.gitignore` files, so no file of the skill is ever copied, logged or
//! kept for "open both versions".
//!
//! A file counts as local-only when the rules in force ignore it and it is
//! not a file upstream shipped as it is (an unchanged baseline file), which
//! is upstream's to change. Without a baseline, every ignored file counts.

use anyhow::{bail, Context, Result};
use git2::Repository;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use super::ignore_files::keeps_every_rule;
use crate::core::baseline::{
    folded_sha256, ignore_files_of, same_ignore_files, slash_path, BaselineFile, IgnoreFile,
    GITIGNORE,
};
use crate::core::central_repo;

/// How many paths a message names before it only counts the rest.
const MAX_NAMED_PATHS: usize = 5;

/// Names that come back when the skill runs, as `removals` treats them.
fn is_regenerable(name: &str) -> bool {
    matches!(name, "__pycache__" | ".DS_Store" | "Thumbs.db") || name.ends_with(".pyc")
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

/// Stop an update that would replace a local-only file of `library` with
/// upstream's (a tracked file at its path, also when the names differ only
/// in case or Unicode form), or that would write what `written` says over a
/// local-only file it keeps: rules that no longer ignore it, or a copy of it
/// kept for a held merge. `upstream` is the staged upstream tree;
/// `baseline_files` is the baseline's content manifest, when known.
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
    let mut replaced = Vec::new();
    let mut kept = Vec::new();
    for path in local_only {
        match upstream_files.get(&case_fold(&path)) {
            Some(theirs) if !same_content(&library.join(&path), &upstream.join(theirs))? => {
                replaced.push(path)
            }
            Some(_) => {}
            None => kept.push(path),
        }
    }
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

/// Which local-only files of a folder a replacement checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckFiles {
    /// None: the folder still hashes to what was installed, so it holds
    /// nothing of its own. The hash leaves `.gitignore` out, and those are
    /// checked whatever this says.
    None,
    /// Those the new tree would replace with other content. One it lacks is
    /// listed for approval as a removal (#256), which asks first.
    Replaced,
    /// Those the new tree would replace or delete: nobody is asked.
    ReplacedOrDeleted,
}

/// Stop `action` (a reinstall, re-import or re-point writing `incoming` over
/// `existing`) when it would:
/// - drop an ignore rule of a `.gitignore` in `existing` that `incoming`
///   lacks, unless that file is upstream's own as `recorded` in the baseline;
/// - replace or delete a local-only file of `existing`, as `check` says.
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
    if check == CheckFiles::None {
        return Ok(());
    }
    let mut lost = Vec::new();
    for path in local_only_files(existing, baseline_files)? {
        let theirs = incoming.join(&path);
        let is_lost = if is_file(&theirs) {
            !same_content(&existing.join(&path), &theirs)?
        } else {
            check == CheckFiles::ReplacedOrDeleted
        };
        if is_lost {
            lost.push(path);
        }
    }
    let verb = match check {
        CheckFiles::ReplacedOrDeleted => "replace or remove",
        _ => "replace",
    };
    refuse_if_any(action, verb, &lost, &[])
}

/// The `.gitignore` files of `existing` whose rules `incoming` would drop.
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
    let mut dropped = Vec::new();
    for file in ignore_files_of(existing)? {
        if upstream_own.get(file.path.as_str()) == Some(&file.sha256.as_str()) {
            continue;
        }
        let ours = std::fs::read(existing.join(&file.path))
            .with_context(|| format!("failed to read {}", file.path))?;
        let theirs = read_if_present(&incoming.join(&file.path))?;
        if !keeps_every_rule(&theirs, &ours) {
            dropped.push(file.path);
        }
    }
    Ok(dropped)
}

/// The files of `dir` that the rules in force ignore and that are not
/// upstream's unchanged files. Sorted.
fn local_only_files(dir: &Path, baseline_files: Option<&[BaselineFile]>) -> Result<Vec<String>> {
    let shipped: HashMap<&str, &str> = baseline_files
        .unwrap_or_default()
        .iter()
        .map(|file| (file.path.as_str(), file.sha256.as_str()))
        .collect();
    let paths = file_paths(dir)?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let rules = IgnoreRules::new(dir, dir)?;
    let mut local_only = Vec::new();
    for path in paths {
        if path.rsplit('/').next() == Some(GITIGNORE) || !rules.is_ignored(&path)? {
            continue;
        }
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

/// The files among `kept` that `candidate` keeps and its `.gitignore` files
/// would no longer ignore.
fn uncovered_files(library: &Path, candidate: &Path, kept: &[String]) -> Result<Vec<String>> {
    if kept.is_empty() || same_ignore_files(library, candidate)? {
        return Ok(Vec::new());
    }
    let rules = IgnoreRules::new(library, candidate)?;
    let mut uncovered = Vec::new();
    for path in kept {
        if is_file(&candidate.join(path)) && !rules.is_ignored(path)? {
            uncovered.push(path.clone());
        }
    }
    Ok(uncovered)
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

/// Every regular file under `dir` outside `.git` and regenerable names,
/// relative with `/` separators. Links are skipped, as the installer skips
/// them. Sorted.
fn file_paths(dir: &Path) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    let walk = WalkDir::new(dir).into_iter().filter_entry(|entry| {
        let name = entry.file_name().to_string_lossy();
        entry.depth() == 0 || (name != ".git" && !is_regenerable(&name))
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

/// A regular file, not a link to one: the installer copies no links.
fn is_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn same_content(left: &Path, right: &Path) -> Result<bool> {
    let read = |path: &Path| {
        std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))
    };
    Ok(folded_sha256(&read(left)?) == folded_sha256(&read(right)?))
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

/// The ignore rules the library backup applies to one skill folder: the
/// library's own `.gitignore`, then the `.gitignore` files of the folder.
/// Git is asked in a throwaway repository laid out like the library that
/// holds those files and nothing else, so its answer follows Git's own rules
/// (order, negation, directory patterns, nested files) without a file of the
/// skill being read or copied.
struct IgnoreRules {
    root: PathBuf,
    repo: Repository,
    /// Where the folder sits in the throwaway repository, as in the library.
    prefix: String,
}

impl IgnoreRules {
    /// The rules for `skill_dir` with the `.gitignore` files of `rules_dir`
    /// in place of its own (the same directory for the rules in force).
    fn new(skill_dir: &Path, rules_dir: &Path) -> Result<Self> {
        let root =
            std::env::temp_dir().join(format!("skills-manager-ignore-{}", uuid::Uuid::new_v4()));
        let skills_dir = central_repo::skills_dir();
        let (prefix, library_rules) = match skill_dir.strip_prefix(&skills_dir) {
            Ok(relative) if !relative.as_os_str().is_empty() => {
                (slash_path(relative), Some(skills_dir.join(GITIGNORE)))
            }
            _ => (folder_name(skill_dir), None),
        };
        let repo = match Repository::init(&root) {
            Ok(repo) => repo,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&root);
                return Err(err).context("failed to create a repository for ignore rules");
            }
        };
        let rules = Self { root, repo, prefix };
        if let Some(library_rules) = library_rules.filter(|path| path.is_file()) {
            std::fs::copy(&library_rules, rules.root.join(GITIGNORE))
                .with_context(|| format!("failed to read {}", library_rules.display()))?;
        }
        for file in ignore_files_of(rules_dir)? {
            let dest = rules.root.join(&rules.prefix).join(&file.path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(rules_dir.join(&file.path), &dest)
                .with_context(|| format!("failed to read {}", file.path))?;
        }
        Ok(rules)
    }

    fn is_ignored(&self, path: &str) -> Result<bool> {
        let in_repo = format!("{}/{path}", self.prefix);
        Ok(self.repo.is_path_ignored(Path::new(&in_repo))?)
    }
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
