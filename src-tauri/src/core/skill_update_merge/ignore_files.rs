//! Merge a skill's `.gitignore` files on update (sm-21g).
//!
//! The content plan leaves `.gitignore` out, as the content hash does, so
//! the merged tree starts with upstream's copies. This decides each of them
//! with the same table as content files, against the `.gitignore` files the
//! baseline recorded, and writes the result into the merged tree:
//! - an owner's edit is kept, and one that upstream also changed is merged
//!   three ways with the recorded upstream text as the base, so a rule the
//!   owner added survives every later update too;
//! - a baseline from before they were recorded has none of its own. The
//!   update fetches upstream's files at the baseline's revision as the base
//!   when a library file differs from upstream's. When that fails, a library
//!   file equal to upstream's is its own base, and one that differs is kept
//!   when it already has every rule of upstream's in order (an owner who only
//!   added patterns) and is a conflict otherwise.
//!
//! The new baseline records upstream's files, never the merged ones, so the
//! next update still sees the owner's rules as the owner's.

use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::build::{copy_file, merge_text, remove_file, sha_of, to_crlf, uses_crlf, write_file};
use super::plan::{is_text, plan_manifests, FileAction};
use super::{ConflictKind, MergeConflict};
use crate::core::baseline::{ignore_manifest_of, BaselineFile, IgnoreFile};

/// What merging the `.gitignore` files did.
#[derive(Debug, Default)]
pub(super) struct IgnoreMerge {
    pub merged: Vec<String>,
    pub kept_local: Vec<String>,
    pub conflicts: Vec<MergeConflict>,
}

/// Whether the library's `.gitignore` files need merging although the skill
/// has no local change on record: its baseline did not record them, and one
/// differs from upstream's.
pub(super) fn unrecorded_differ(
    recorded: Option<&[IgnoreFile]>,
    library: &Path,
    upstream: &Path,
) -> Result<bool> {
    if recorded.is_some() {
        return Ok(false);
    }
    let upstream = index(&ignore_manifest_of(upstream)?);
    Ok(ignore_manifest_of(library)?
        .iter()
        .any(|file| upstream.get(&file.path) != Some(&file.sha256)))
}

/// Decide every `.gitignore` path of `library` and `upstream` against the
/// `recorded` baseline files, writing the result into `merged`, which starts
/// as a copy of `upstream`.
pub(super) fn merge(
    recorded: Option<&[IgnoreFile]>,
    library: &Path,
    upstream: &Path,
    merged: &Path,
) -> Result<IgnoreMerge> {
    let local_files = ignore_manifest_of(library)?;
    let upstream_files = ignore_manifest_of(upstream)?;
    let base_files = match recorded {
        Some(files) => files.iter().map(IgnoreFile::manifest_entry).collect(),
        None => unchanged_files(&local_files, &upstream_files),
    };
    let base_texts = recorded_texts(recorded);
    let plan = plan_manifests(&base_files, &local_files, &upstream_files, |path| {
        Ok(is_text(&read(library, path)?) && is_text(&read(upstream, path)?))
    })?;

    let mut result = IgnoreMerge::default();
    for entry in &plan.entries {
        let path = entry.path.as_str();
        let kind = match entry.action {
            FileAction::Keep | FileAction::TakeEither => {
                copy_file(&library.join(path), &merged.join(path))?;
                continue;
            }
            FileAction::KeepLocal => {
                copy_file(&library.join(path), &merged.join(path))?;
                result.kept_local.push(path.to_string());
                continue;
            }
            FileAction::TakeUpstream | FileAction::Delete | FileAction::BothDeleted => continue,
            FileAction::StaysDeleted => {
                remove_file(merged, path)?;
                continue;
            }
            FileAction::Merge => {
                let Some(base) = base_texts.get(path) else {
                    result
                        .conflicts
                        .push(conflict(path, ConflictKind::Text, library, upstream)?);
                    continue;
                };
                let local = read(library, path)?;
                match merge_text(base, &local, &read(upstream, path)?)? {
                    Some(text) => {
                        let text = if uses_crlf(&local) {
                            to_crlf(&text)
                        } else {
                            text
                        };
                        write_file(&merged.join(path), &text)?;
                        result.merged.push(path.to_string());
                        continue;
                    }
                    None => ConflictKind::Text,
                }
            }
            FileAction::Hold(ConflictKind::AddedBoth)
                if keeps_every_rule(&read(library, path)?, &read(upstream, path)?) =>
            {
                copy_file(&library.join(path), &merged.join(path))?;
                result.kept_local.push(path.to_string());
                continue;
            }
            FileAction::Hold(kind) => kind,
        };
        result
            .conflicts
            .push(conflict(path, kind, library, upstream)?);
    }
    Ok(result)
}

/// The texts of the `recorded` `.gitignore` files, by path.
pub(super) fn recorded_texts(recorded: Option<&[IgnoreFile]>) -> HashMap<String, Vec<u8>> {
    recorded
        .unwrap_or_default()
        .iter()
        .filter_map(|file| Some((file.path.clone(), file.text.clone()?.into_bytes())))
        .collect()
}

/// For a baseline that did not record them: the `.gitignore` files that are
/// the same in the library and upstream, which stand in for the base.
fn unchanged_files(local: &[BaselineFile], upstream: &[BaselineFile]) -> Vec<BaselineFile> {
    let upstream = index(upstream);
    local
        .iter()
        .filter(|file| upstream.get(&file.path) == Some(&file.sha256))
        .cloned()
        .collect()
}

/// Whether `kept` ignores whatever `other` ignores: it has every rule line
/// of `other` in the same order, and each line it adds is a pattern, never
/// an exception (`!`) that could take a path back out. Git lets the last
/// matching line decide, so only a line added after it can change a path's
/// answer, and a pattern only ignores more. Blank lines and comments are no
/// rules.
pub(super) fn keeps_every_rule(kept: &[u8], other: &[u8]) -> bool {
    let kept = String::from_utf8_lossy(kept);
    let other = String::from_utf8_lossy(other);
    let mut wanted = rule_lines(&other).peekable();
    for rule in rule_lines(&kept) {
        if wanted.peek() == Some(&rule) {
            wanted.next();
        } else if is_exception(rule) {
            return false;
        }
    }
    wanted.peek().is_none()
}

/// Whether an exception (`!` line) of `new` could take back out a path that
/// `old` leaves ignored: `old` lacks it, or a pattern that follows it in
/// `old` no longer follows it in `new`. Git lets the last matching line
/// decide, so an exception reaches only the paths no pattern after it
/// matches.
pub(super) fn exception_reaches_further(new: &[u8], old: &[u8]) -> bool {
    let new = String::from_utf8_lossy(new);
    let old = String::from_utf8_lossy(old);
    let new_rules: Vec<&str> = rule_lines(&new).collect();
    let old_rules: Vec<&str> = rule_lines(&old).collect();
    let reaches_further = |at: usize, exception: &str| {
        let Some(was_at) = old_rules.iter().rposition(|rule| *rule == exception) else {
            return true;
        };
        let follows_now: HashSet<&str> = new_rules[at + 1..].iter().copied().collect();
        old_rules[was_at + 1..]
            .iter()
            .any(|rule| !is_exception(rule) && !follows_now.contains(rule))
    };
    new_rules
        .iter()
        .enumerate()
        .any(|(at, rule)| is_exception(rule) && reaches_further(at, rule))
}

fn is_exception(rule: &str) -> bool {
    rule.starts_with('!')
}

/// The rule lines of a `.gitignore`, without line endings.
fn rule_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
}

fn index(files: &[BaselineFile]) -> HashMap<String, String> {
    files
        .iter()
        .map(|file| (file.path.clone(), file.sha256.clone()))
        .collect()
}

fn read(dir: &Path, path: &str) -> Result<Vec<u8>> {
    let file = dir.join(path);
    std::fs::read(&file).with_context(|| format!("failed to read {}", file.display()))
}

fn conflict(
    path: &str,
    kind: ConflictKind,
    library: &Path,
    upstream: &Path,
) -> Result<MergeConflict> {
    Ok(MergeConflict {
        path: path.to_string(),
        kind,
        local_sha256: sha_of(library, path)?,
        upstream_sha256: sha_of(upstream, path)?,
    })
}

#[cfg(test)]
mod tests;
