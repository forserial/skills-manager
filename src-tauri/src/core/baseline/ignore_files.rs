//! A skill's `.gitignore` files in its baseline (sm-21g).
//!
//! The content hash leaves `.gitignore` out of a skill's content, and that
//! hash is stored for every skill, in every copy-mode deployment record and
//! in each baseline. Counting `.gitignore` there would make every installed
//! skill and every deployed copy read as changed after an upgrade. So the
//! hash stays as it is, and a baseline records the skill's `.gitignore`
//! files beside its content manifest, in the same file under `gitignores`,
//! with upstream's text as the base of a later three-way merge.
//!
//! The rules in a `.gitignore` decide what the library backup leaves out. An
//! owner who adds `private.md` to one keeps a private file out of every
//! commit, so an update must never put upstream's copy over that edit
//! without asking.
//!
//! Three states, told apart by `gitignores`:
//! - absent: written before sm-21g. Such a baseline cannot tell an owner's
//!   edit from upstream's own file, so it reports no `.gitignore` change and
//!   an untouched skill is not shown as edited. An update, which has
//!   upstream's file at hand, decides there instead.
//! - empty: upstream had no `.gitignore`.
//! - one entry per `.gitignore` file in the skill, nested ones included.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use walkdir::WalkDir;

use super::{folded_sha256, Baseline, BaselineFile};
use crate::core::fork_files::{self, ForkConcern};
use crate::core::{central_repo, sync_metadata};

pub const GITIGNORE: &str = ".gitignore";

/// One `.gitignore` file of the staged tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoreFile {
    /// Relative to the skill directory, with `/` separators.
    pub path: String,
    /// SHA-256 with CRLF folded to LF, as for content files.
    pub sha256: String,
    /// Upstream's text, the base of a three-way merge. `None` when the file
    /// is not UTF-8, which is then never merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl IgnoreFile {
    pub fn manifest_entry(&self) -> BaselineFile {
        BaselineFile {
            path: self.path.clone(),
            sha256: self.sha256.clone(),
        }
    }
}

/// A baseline file as written since sm-21g: the [`Baseline`] fields, the
/// `.gitignore` files, and any checkpoint note (sm-w5y.2). Not fields of
/// [`Baseline`], whose readers keep working on every file this writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineRecord {
    #[serde(flatten)]
    pub baseline: Baseline,
    /// `None` when not recorded (a baseline from before sm-21g).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gitignores: Option<Vec<IgnoreFile>>,
    /// Optional owner note explaining the current checkpoint (`Origin::Checkpoint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_note: Option<String>,
}

impl BaselineRecord {
    /// The recorded `.gitignore` files as a manifest, `None` when not recorded.
    pub fn ignore_manifest(&self) -> Option<Vec<BaselineFile>> {
        self.gitignores
            .as_ref()
            .map(|files| files.iter().map(IgnoreFile::manifest_entry).collect())
    }

    pub fn summary(&self) -> super::BaselineSummary {
        super::BaselineSummary {
            checkpoint_note: self.checkpoint_note.clone(),
            ..self.baseline.summary()
        }
    }
}

/// The skill's baseline with its `.gitignore` files, or `None` when it has
/// no baseline.
pub fn load_record(skill_id: &str) -> Result<Option<BaselineRecord>> {
    fork_files::read(ForkConcern::Baseline, skill_id)
}

/// The baseline record of the skill in the library folder `folder`, found
/// through the library's skill metadata: for a caller that has a folder and
/// no skill, as a reinstall has. `None` without one.
pub fn record_for_folder(folder: &Path) -> Option<BaselineRecord> {
    let relative = central_repo::relative_below(folder, &central_repo::skills_dir())?;
    let key = sync_metadata::path_key(&central_repo::slash_separated(&relative));
    let records = std::fs::read_dir(sync_metadata::metadata_dir().join("skills")).ok()?;
    let skill_id = records.flatten().find_map(|entry| {
        let bytes = std::fs::read(entry.path()).ok()?;
        let meta: sync_metadata::SkillMetaFile = serde_json::from_slice(&bytes).ok()?;
        (meta.path_key == key).then_some(meta.skill_id)
    })?;
    load_record(&skill_id).ok().flatten()
}

/// Relative paths of every `.gitignore` file under `dir`, outside `.git`,
/// sorted. Enumerated strictly, like `manifest_of`: a directory that cannot
/// be read is an error, never a file missing from the list.
pub fn ignore_file_paths(dir: &Path) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    let walk = WalkDir::new(dir)
        .into_iter()
        .filter_entry(|entry| !(entry.file_type().is_dir() && entry.file_name() == ".git"));
    for entry in walk {
        let entry = entry.with_context(|| format!("failed to walk {}", dir.display()))?;
        if entry.file_type().is_file() && entry.file_name() == GITIGNORE {
            let relative = entry.path().strip_prefix(dir).unwrap_or(entry.path());
            paths.push(slash_path(relative));
        }
    }
    paths.sort();
    Ok(paths)
}

/// The `.gitignore` files under `dir`, with their text.
pub fn ignore_files_of(dir: &Path) -> Result<Vec<IgnoreFile>> {
    ignore_file_paths(dir)?
        .into_iter()
        .map(|path| {
            let file = dir.join(&path);
            let bytes = std::fs::read(&file)
                .with_context(|| format!("failed to read {}", file.display()))?;
            Ok(IgnoreFile {
                sha256: folded_sha256(&bytes),
                text: String::from_utf8(bytes).ok(),
                path,
            })
        })
        .collect()
}

/// The `.gitignore` files under `dir` as a manifest, like `manifest_of`.
pub fn ignore_manifest_of(dir: &Path) -> Result<Vec<BaselineFile>> {
    Ok(ignore_files_of(dir)?
        .iter()
        .map(IgnoreFile::manifest_entry)
        .collect())
}

/// One digest of the `.gitignore` files under `dir`: their paths and
/// contents, line endings aside.
pub fn ignore_files_digest(dir: &Path) -> Result<String> {
    Ok(ignore_manifest_digest(&ignore_manifest_of(dir)?))
}

/// [`ignore_files_digest`] of a folder whose manifest is `files`.
pub fn ignore_manifest_digest(files: &[BaselineFile]) -> String {
    let mut hasher = Sha256::new();
    for file in files {
        hasher.update(file.path.as_bytes());
        hasher.update([0]);
        hasher.update(file.sha256.as_bytes());
        hasher.update([b'\n']);
    }
    hex::encode(hasher.finalize())
}

/// Whether two trees hold the same `.gitignore` files, line endings aside.
pub fn same_ignore_files(left: &Path, right: &Path) -> Result<bool> {
    Ok(ignore_manifest_of(left)? == ignore_manifest_of(right)?)
}

/// `path` with `/` separators on every platform.
pub(crate) fn slash_path(path: &Path) -> String {
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    parts.join("/")
}

#[cfg(test)]
mod tests;
