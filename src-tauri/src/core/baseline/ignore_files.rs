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

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Component, Path};
use walkdir::WalkDir;

use super::{folded_sha256, is_checkpoint_source, is_git_source, Baseline, BaselineFile, Origin};
use crate::core::fork_files::{self, ForkConcern};
use crate::core::skill_store::SkillRecord;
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

/// Validate a relative POSIX path read from a synced baseline manifest or
/// base-store tree. Synced `fork-*.json` files arrive via Git backup and are
/// treated as untrusted input (CODEX-2).
pub(crate) fn validate_manifest_rel_path(path: &str) -> Result<()> {
    if path.is_empty() {
        bail!("baseline manifest contains an empty path");
    }
    if path.contains('\0') {
        bail!("baseline manifest path contains a NUL byte");
    }
    if path.contains('\\') {
        bail!("baseline manifest path must use '/' separators: {path:?}");
    }
    if path.starts_with('/')
        || path.ends_with('/')
        || Path::new(path).is_absolute()
        || has_windows_drive_prefix(path)
    {
        bail!("baseline manifest path must be a portable relative path: {path:?}");
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment == ".git" {
            bail!("baseline manifest contains invalid path segment: {path:?}");
        }
    }
    for component in Path::new(path).components() {
        if !matches!(component, Component::Normal(_)) {
            bail!("baseline manifest contains non-normal path component: {path:?}");
        }
    }
    Ok(())
}

/// Validate a `.gitignore` entry path inside a baseline record (CODEX-2).
pub(crate) fn validate_ignore_rel_path(path: &str) -> Result<()> {
    validate_manifest_rel_path(path)?;
    if path != GITIGNORE && !path.ends_with(&format!("/{GITIGNORE}")) {
        bail!("baseline gitignores entry must name a {GITIGNORE} file: {path:?}");
    }
    Ok(())
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Validate an untrusted `BaselineRecord` loaded from synced metadata before
/// any preview or mutation consumes it (CODEX-2).
pub(crate) fn validate_baseline_record(
    expected_skill_id: &str,
    record: &BaselineRecord,
) -> Result<()> {
    if record.baseline.skill_id != expected_skill_id {
        bail!(
            "baseline record for {expected_skill_id} names mismatched skill_id {:?}",
            record.baseline.skill_id
        );
    }
    let mut seen_files = HashSet::with_capacity(record.baseline.files.len());
    for file in &record.baseline.files {
        validate_manifest_rel_path(&file.path)?;
        if file.path == GITIGNORE || file.path.ends_with(&format!("/{GITIGNORE}")) {
            bail!("baseline content manifest must not include {GITIGNORE}: {:?}", file.path);
        }
        if !seen_files.insert(file.path.as_str()) {
            bail!("baseline content manifest contains duplicate path: {:?}", file.path);
        }
    }
    if let Some(ignores) = &record.gitignores {
        let mut seen_ignores = HashSet::with_capacity(ignores.len());
        for ignore in ignores {
            validate_ignore_rel_path(&ignore.path)?;
            if !seen_ignores.insert(ignore.path.as_str()) {
                bail!("baseline gitignores contains duplicate path: {:?}", ignore.path);
            }
        }
    }
    Ok(())
}

/// Load and validate an upstream (`ForkConcern::Baseline`) record.
pub fn load_upstream_record(skill_id: &str) -> Result<Option<BaselineRecord>> {
    let Some(record) = fork_files::read::<BaselineRecord>(ForkConcern::Baseline, skill_id)? else {
        return Ok(None);
    };
    validate_baseline_record(skill_id, &record)?;
    Ok(Some(record))
}

/// Load and validate a local checkpoint (`ForkConcern::Checkpoint`) record.
pub fn load_checkpoint_record(skill_id: &str) -> Result<Option<BaselineRecord>> {
    let Some(record) = fork_files::read::<BaselineRecord>(ForkConcern::Checkpoint, skill_id)?
    else {
        return Ok(None);
    };
    validate_baseline_record(skill_id, &record)?;
    if record.baseline.origin != Origin::Checkpoint {
        bail!(
            "checkpoint record for {skill_id} has non-checkpoint origin {:?}",
            record.baseline.origin
        );
    }
    Ok(Some(record))
}

/// Load the authoritative baseline record for `skill` according to its source
/// type (`ForkConcern::Checkpoint` for `local`/`import`, `ForkConcern::Baseline`
/// for `git`/`skillssh`).
pub fn load_record_for_skill(skill: &SkillRecord) -> Result<Option<BaselineRecord>> {
    if is_checkpoint_source(&skill.source_type) {
        load_checkpoint_record(&skill.id)
    } else if is_git_source(&skill.source_type) {
        load_upstream_record(&skill.id)
    } else {
        Ok(None)
    }
}

/// The skill's upstream baseline (`ForkConcern::Baseline`) with its
/// `.gitignore` files, or `None` when it has none. Local/import checkpoints
/// live separately in `ForkConcern::Checkpoint` (see [`load_checkpoint_record`]
/// and [`load_record_for_skill`]).
pub fn load_record(skill_id: &str) -> Result<Option<BaselineRecord>> {
    load_upstream_record(skill_id)
}

/// The baseline record of the skill in the library folder `folder`, found
/// through the library's skill metadata: for a caller that has a folder and
/// no skill, as a reinstall has. `None` without one.
pub fn record_for_folder(folder: &Path) -> Option<BaselineRecord> {
    let relative = central_repo::relative_below(folder, &central_repo::skills_dir())?;
    let key = sync_metadata::path_key(&central_repo::slash_separated(&relative));
    let records = std::fs::read_dir(sync_metadata::metadata_dir().join("skills")).ok()?;
    let (skill_id, source_type) = records.flatten().find_map(|entry| {
        let bytes = std::fs::read(entry.path()).ok()?;
        let meta: sync_metadata::SkillMetaFile = serde_json::from_slice(&bytes).ok()?;
        (meta.path_key == key).then_some((meta.skill_id, meta.source.source_type))
    })?;
    if is_checkpoint_source(&source_type) {
        load_checkpoint_record(&skill_id).ok().flatten()
    } else if is_git_source(&source_type) {
        load_upstream_record(&skill_id).ok().flatten()
    } else {
        load_record(&skill_id).ok().flatten()
    }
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
