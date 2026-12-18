//! Universal checkpoint baselines, seeding, accept, and revert (sm-w5y.2).
//!
//! `local` and `import` skills have no upstream Git repository, so in-place
//! edits through symlinks (such as Hermes `skill_manage`) previously stayed
//! invisible (`LocalState::Untracked`). This module manages `Origin::Checkpoint`
//! baselines in `.skills-manager/fork-baseline.<skill_id>.json` backed by
//! `cache_dir()/baselines.git` (`refs/baselines/<skill_id>`), plus safe staged
//! reverts for both checkpointed and upstream-backed skills.

use anyhow::{bail, Context, Result};
use git2::{ConfigLevel, ObjectType, Oid, Repository, TreeWalkMode, TreeWalkResult};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use walkdir::WalkDir;

use super::{
    base_store_has_tree, base_store_path, build_record, folded_sha256, ignore_files_of,
    is_checkpoint_source, is_git_source, load_record, local_changes, slash_path, Baseline,
    BaselineFile, BaselineRecord, LocalChanges, LocalFileChange, LocalState, Origin, GITIGNORE,
};
use crate::core::audit_log::AuditDraft;
use crate::core::change_notes::MAX_NOTE_CHARS;
use crate::core::fork_files::{self, ForkConcern};
use crate::core::git_command::git_command;
use crate::core::repo_lock::RepoLock;
use crate::core::skill_placement;
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::skill_update_merge::exposure::{ensure_replacement_keeps_local_only, CheckFiles};
use crate::core::{central_repo, content_hash, file_watcher};

/// What happened to one skill during `seed_missing_local_checkpoints`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedCheckpointStatus {
    Seeded,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SeedCheckpointEntry {
    pub skill_id: String,
    pub name: String,
    pub source_type: String,
    pub status: SeedCheckpointStatus,
    pub revision: Option<String>,
    pub file_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SeedCheckpointsReport {
    pub ok: bool,
    pub dry_run: bool,
    pub seeded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub skills: Vec<SeedCheckpointEntry>,
}

/// Result of `accept_checkpoint` (or its `--dry-run` preview).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckpointResult {
    pub ok: bool,
    pub dry_run: bool,
    pub skill_id: String,
    pub name: String,
    pub previous_state: LocalState,
    pub previous_revision: Option<String>,
    pub revision: String,
    pub file_count: usize,
    pub accepted_files: Vec<LocalFileChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_note: Option<String>,
    pub content_hash_updated: bool,
}

/// Result of `revert_to_baseline` (or its `--dry-run` preview).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevertResult {
    pub ok: bool,
    pub dry_run: bool,
    pub skill_id: String,
    pub name: String,
    pub baseline_revision: String,
    pub baseline_origin: Origin,
    /// Existing files whose contents were (or would be) restored to baseline bytes.
    pub restored_files: Vec<String>,
    /// Files missing on disk that were (or would be) re-created from baseline.
    pub added_files: Vec<String>,
    /// Locally added files that were (or would be) deleted.
    pub deleted_files: Vec<String>,
    /// Ignored local-only files preserved intact across the revert.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub preserved_local_only: Vec<String>,
    /// Updated local-change summary after applying the revert (`None` on `dry_run`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_changes: Option<LocalChanges>,
    pub content_hash_updated: bool,
}

pub(crate) fn checkpoint_revision(hash_or_id: &str) -> String {
    let prefix = &hash_or_id[..hash_or_id.len().min(12)];
    format!("checkpoint:{prefix}")
}

fn normalize_checkpoint_note(note: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = note else {
        return Ok(None);
    };
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return Ok(None);
    }
    if normalized.chars().count() > MAX_NOTE_CHARS {
        bail!("a checkpoint note is one line of at most {MAX_NOTE_CHARS} characters");
    }
    Ok(Some(normalized))
}

/// Build and persist an `Origin::Checkpoint` baseline for `skill_id` from `dir`.
/// Caller holds the repo lock.
pub fn record_checkpoint_unlocked(
    skill_id: &str,
    dir: &Path,
    note: Option<&str>,
) -> Result<Baseline> {
    let note = normalize_checkpoint_note(note)?;
    let entries = content_hash::list_content_files_strict(dir)?;
    if entries.is_empty() {
        bail!("no content files under {}", dir.display());
    }
    let hash = content_hash::hash_entries(&entries);
    let revision = checkpoint_revision(&hash);
    let mut record = build_record(skill_id, &revision, Origin::Checkpoint, dir)?;
    record.checkpoint_note = note;
    fork_files::write_unlocked(ForkConcern::Baseline, skill_id, &record)?;
    Ok(record.baseline)
}

/// Convert an existing baseline (e.g. when a `git` skill transitions to `local`
/// via `keep-local`) to `Origin::Checkpoint` while preserving its base tree and
/// file manifest so any pre-existing local edits stay visible until checkpointed.
/// If no baseline exists on disk, snapshots `central_path` as a fresh checkpoint.
/// Caller holds the repo lock.
pub fn convert_to_checkpoint_unlocked(skill_id: &str, central_path: &Path) -> Result<Baseline> {
    let Some(mut record) = load_record(skill_id)? else {
        return record_checkpoint_unlocked(skill_id, central_path, None);
    };
    if record.baseline.origin == Origin::Checkpoint {
        return Ok(record.baseline);
    }

    let basis = record
        .baseline
        .tree_id
        .as_deref()
        .or(record.baseline.content_hash.as_deref())
        .unwrap_or(record.baseline.revision.as_str())
        .to_string();
    record.baseline.origin = Origin::Checkpoint;
    record.baseline.revision = checkpoint_revision(&basis);
    record.baseline.recorded_at = chrono::Utc::now().timestamp();
    fork_files::write_unlocked(ForkConcern::Baseline, skill_id, &record)?;
    Ok(record.baseline)
}

/// Snapshot every `local` or `import` skill that currently lacks an
/// `Origin::Checkpoint` baseline. Zero network calls, idempotent, and safe
/// under `RepoLock`. When `dry_run` is true, computes the exact report without
/// modifying disk, `baselines.git`, or SQLite.
pub fn seed_missing_local_checkpoints(
    store: &SkillStore,
    dry_run: bool,
) -> Result<SeedCheckpointsReport> {
    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("seed local skill checkpoints")?)
    };

    let mut targets: Vec<SkillRecord> = store
        .get_all_skills_strict()?
        .into_iter()
        .filter(|skill| is_checkpoint_source(&skill.source_type))
        .collect();
    targets.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));

    let mut entries = Vec::with_capacity(targets.len());
    for skill in &targets {
        let existing = match load_record(&skill.id) {
            Ok(record) => record.filter(|r| r.baseline.origin == Origin::Checkpoint),
            Err(err) => {
                log::warn!("unreadable baseline for {} during seed: {err:#}", skill.id);
                None
            }
        };
        if let Some(existing) = existing {
            entries.push(SeedCheckpointEntry {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                source_type: skill.source_type.clone(),
                status: SeedCheckpointStatus::Skipped,
                revision: Some(existing.baseline.revision),
                file_count: Some(existing.baseline.files.len()),
                message: Some("already has a checkpoint baseline".to_string()),
            });
            continue;
        }

        let dir = Path::new(&skill.central_path);
        if !dir.is_dir() {
            entries.push(SeedCheckpointEntry {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                source_type: skill.source_type.clone(),
                status: SeedCheckpointStatus::Failed,
                revision: None,
                file_count: None,
                message: Some(format!("library copy is missing: {}", dir.display())),
            });
            continue;
        }

        let entry = if dry_run {
            match content_hash::list_content_files_strict(dir) {
                Ok(files) if !files.is_empty() => {
                    let hash = content_hash::hash_entries(&files);
                    SeedCheckpointEntry {
                        skill_id: skill.id.clone(),
                        name: skill.name.clone(),
                        source_type: skill.source_type.clone(),
                        status: SeedCheckpointStatus::Seeded,
                        revision: Some(checkpoint_revision(&hash)),
                        file_count: Some(files.len()),
                        message: None,
                    }
                }
                Ok(_) => SeedCheckpointEntry {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    source_type: skill.source_type.clone(),
                    status: SeedCheckpointStatus::Failed,
                    revision: None,
                    file_count: None,
                    message: Some(format!("no content files under {}", dir.display())),
                },
                Err(err) => SeedCheckpointEntry {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    source_type: skill.source_type.clone(),
                    status: SeedCheckpointStatus::Failed,
                    revision: None,
                    file_count: None,
                    message: Some(format!("{err:#}")),
                },
            }
        } else {
            match record_checkpoint_unlocked(&skill.id, dir, None) {
                Ok(baseline) => {
                    if let Some(live_hash) = baseline.content_hash.as_deref() {
                        let _ = refresh_skill_content_hash(store, skill, live_hash);
                    }
                    SeedCheckpointEntry {
                        skill_id: skill.id.clone(),
                        name: skill.name.clone(),
                        source_type: skill.source_type.clone(),
                        status: SeedCheckpointStatus::Seeded,
                        revision: Some(baseline.revision),
                        file_count: Some(baseline.files.len()),
                        message: None,
                    }
                }
                Err(err) => SeedCheckpointEntry {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    source_type: skill.source_type.clone(),
                    status: SeedCheckpointStatus::Failed,
                    revision: None,
                    file_count: None,
                    message: Some(format!("{err:#}")),
                },
            }
        };
        entries.push(entry);
    }

    let count = |status| entries.iter().filter(|e| e.status == status).count();
    Ok(SeedCheckpointsReport {
        ok: count(SeedCheckpointStatus::Failed) == 0,
        dry_run,
        seeded: count(SeedCheckpointStatus::Seeded),
        skipped: count(SeedCheckpointStatus::Skipped),
        failed: count(SeedCheckpointStatus::Failed),
        skills: entries,
    })
}

/// Accept the current central library files of a `local` or `import` skill as
/// its new `Origin::Checkpoint` baseline, optionally recording a summary note
/// and refreshing `skills.content_hash` in SQLite.
///
/// Refuses upstream-backed (`git` / `skillssh`) skills so their upstream 3-way
/// merge baseline is never overwritten.
pub fn accept_checkpoint(
    store: &SkillStore,
    skill_id: &str,
    note: Option<&str>,
    dry_run: bool,
) -> Result<CheckpointResult> {
    let normalized_note = normalize_checkpoint_note(note)?;
    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("accept skill checkpoint")?)
    };

    let skill = store
        .get_skill_by_id(skill_id)?
        .with_context(|| format!("skill not found: {skill_id}"))?;

    if is_git_source(&skill.source_type) {
        bail!(
            "cannot checkpoint {} ({}): git and skills.sh skills track their upstream revision as baseline so 3-way merges stay intact; annotate intentional local edits with `skills changes note {} <path> <note>` instead",
            skill.name,
            skill.source_type,
            skill.name
        );
    }
    if !is_checkpoint_source(&skill.source_type) {
        bail!(
            "cannot checkpoint {} ({}): only local and import skills use checkpoint baselines",
            skill.name,
            skill.source_type
        );
    }

    let dir = Path::new(&skill.central_path);
    if !dir.is_dir() {
        bail!(
            "library copy of {} is missing: {}",
            skill.name,
            dir.display()
        );
    }
    if has_pending_conflict(store, &skill.id)? {
        bail!(
            "cannot checkpoint {}: a library sync conflict on this skill is pending; resolve it first",
            skill.name
        );
    }

    let previous = local_changes(store, &skill)?;
    let entries = content_hash::list_content_files_strict(dir)?;
    if entries.is_empty() {
        bail!("no content files under {}", dir.display());
    }
    let live_hash = content_hash::hash_entries(&entries);
    let new_revision = checkpoint_revision(&live_hash);
    let content_hash_updated = skill.content_hash.as_deref() != Some(live_hash.as_str());

    if dry_run {
        return Ok(CheckpointResult {
            ok: true,
            dry_run: true,
            skill_id: skill.id,
            name: skill.name,
            previous_state: previous.state,
            previous_revision: previous.baseline_revision,
            revision: new_revision,
            file_count: entries.len(),
            accepted_files: previous.files,
            checkpoint_note: normalized_note,
            content_hash_updated,
        });
    }

    let baseline = record_checkpoint_unlocked(&skill.id, dir, normalized_note.as_deref())?;
    // Per-file notes describe diffs against the previous baseline; once the new
    // checkpoint matches disk, clear stale per-file notes cleanly.
    if let Err(err) = fork_files::remove_unlocked(ForkConcern::Notes, &skill.id) {
        log::warn!("could not clear stale change notes for {}: {err:#}", skill.id);
    }
    if content_hash_updated {
        refresh_skill_content_hash(store, &skill, &live_hash)?;
    }

    let detail = match &normalized_note {
        Some(text) => format!(
            "checkpoint {} ({} file(s)): {text}",
            baseline.revision,
            previous.files.len()
        ),
        None => format!(
            "checkpoint {} ({} file(s))",
            baseline.revision,
            previous.files.len()
        ),
    };
    store.log_audit(
        AuditDraft::new("checkpoint")
            .skill(skill.id.clone(), skill.name.clone())
            .detail(detail)
            .ok(),
    );

    Ok(CheckpointResult {
        ok: true,
        dry_run: false,
        skill_id: skill.id,
        name: skill.name,
        previous_state: previous.state,
        previous_revision: previous.baseline_revision,
        revision: baseline.revision,
        file_count: baseline.files.len(),
        accepted_files: previous.files,
        checkpoint_note: normalized_note,
        content_hash_updated,
    })
}

/// Restore a skill (or selected relative paths) back to its recorded baseline
/// tree stored in `cache_dir()/baselines.git`. Works for both `Origin::Checkpoint`
/// (`local`/`import`) and upstream (`git`/`skillssh`) skills.
///
/// Always builds the candidate tree in an owner-only staging directory and runs
/// `ensure_replacement_keeps_local_only` (even on `dry_run`) so ignored
/// local-only files are never clobbered or exposed to future backups.
pub fn revert_to_baseline(
    store: &SkillStore,
    skill_id: &str,
    paths: Option<&[String]>,
    dry_run: bool,
) -> Result<RevertResult> {
    let selected = match paths {
        Some(raw) => Some(validate_revert_paths(raw)?),
        None => None,
    };

    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("revert skill to baseline")?)
    };

    let skill = store
        .get_skill_by_id(skill_id)?
        .with_context(|| format!("skill not found: {skill_id}"))?;
    let library = Path::new(&skill.central_path);
    if !library.is_dir() {
        bail!(
            "library copy of {} is missing: {}",
            skill.name,
            library.display()
        );
    }
    if has_pending_conflict(store, &skill.id)? {
        bail!(
            "cannot revert {}: a library sync conflict on this skill is pending; resolve it first",
            skill.name
        );
    }

    let record = load_valid_record(&skill)?;
    let tree_id = record
        .baseline
        .tree_id
        .as_deref()
        .filter(|tid| base_store_has_tree(tid))
        .with_context(|| missing_base_tree_message(&skill))?;

    let base_blobs = read_base_tree_blobs(tree_id)?;
    let base_ignores = recorded_ignore_bytes(&record);
    let current_files = read_current_tracked_files(library)?;
    let preserved_local_only = ignored_local_only_files(library, &record.baseline.files)?;

    let stage = StagedRevert::new(library)?;
    let staged = stage.contents();
    std::fs::create_dir_all(&staged)
        .with_context(|| format!("failed to create {}", staged.display()))?;

    let plan = match selected {
        Some(requested) => stage_partial_revert(
            &skill,
            library,
            &staged,
            &requested,
            &record,
            &base_blobs,
            &base_ignores,
            &current_files,
            &preserved_local_only,
        )?,
        None => stage_full_revert(
            library,
            &staged,
            &record,
            &base_blobs,
            &base_ignores,
            &current_files,
            &preserved_local_only,
        )?,
    };

    // Authoritative safety gate on BOTH dry-run and real execution: refuse if
    // reverting would overwrite/remove any local-only file or drop a `.gitignore`
    // rule that keeps local-only files out of the backup.
    ensure_replacement_keeps_local_only(
        "Revert",
        library,
        &staged,
        record.gitignores.as_deref(),
        Some(&record.baseline.files),
        CheckFiles::ReplacedOrDeleted,
    )?;

    let staged_hash = content_hash::hash_directory(&staged)?;
    let content_hash_updated = skill.content_hash.as_deref() != Some(staged_hash.as_str());

    if dry_run {
        return Ok(RevertResult {
            ok: true,
            dry_run: true,
            skill_id: skill.id,
            name: skill.name,
            baseline_revision: record.baseline.revision,
            baseline_origin: record.baseline.origin,
            restored_files: plan.restored_files,
            added_files: plan.added_files,
            deleted_files: plan.deleted_files,
            preserved_local_only: plan.preserved_local_only,
            local_changes: None,
            content_hash_updated,
        });
    }

    let has_disk_changes = !plan.restored_files.is_empty()
        || !plan.added_files.is_empty()
        || !plan.deleted_files.is_empty();
    if has_disk_changes {
        file_watcher::mute_self_writes(&stage.root);
        file_watcher::mute_self_writes(library);
        crate::commands::skills::swap_skill_directory(&staged, library)
            .map_err(|err| anyhow::anyhow!(err.message))?;
    }

    let live_hash = content_hash::hash_directory(library)?;
    let db_updated = skill.content_hash.as_deref() != Some(live_hash.as_str());
    if db_updated {
        refresh_skill_content_hash(store, &skill, &live_hash)?;
    }
    if has_disk_changes {
        crate::commands::skills::resync_copy_targets(store, &skill.id)
            .map_err(|err| anyhow::anyhow!(err.message))?;
    }

    let updated_skill = store.get_skill_by_id(&skill.id)?.unwrap_or(skill.clone());
    let updated_changes = local_changes(store, &updated_skill).ok();
    reconcile_notes_unlocked(&skill.id, updated_changes.as_ref());

    let detail = format!(
        "reverted to {} ({} restored, {} added, {} deleted)",
        record.baseline.revision,
        plan.restored_files.len(),
        plan.added_files.len(),
        plan.deleted_files.len()
    );
    store.log_audit(
        AuditDraft::new("revert")
            .skill(skill.id.clone(), skill.name.clone())
            .detail(detail)
            .ok(),
    );

    Ok(RevertResult {
        ok: true,
        dry_run: false,
        skill_id: skill.id,
        name: skill.name,
        baseline_revision: record.baseline.revision,
        baseline_origin: record.baseline.origin,
        restored_files: plan.restored_files,
        added_files: plan.added_files,
        deleted_files: plan.deleted_files,
        preserved_local_only: plan.preserved_local_only,
        local_changes: updated_changes,
        content_hash_updated: db_updated,
    })
}

// ── staging & revert helpers ──

struct RevertPlan {
    restored_files: Vec<String>,
    added_files: Vec<String>,
    deleted_files: Vec<String>,
    preserved_local_only: Vec<String>,
}

/// Owns a private `0700` sibling staging directory beside the library skill so
/// local-only files carried into staging are never exposed in shared `/tmp`.
struct StagedRevert {
    root: PathBuf,
}

impl StagedRevert {
    fn new(library: &Path) -> Result<Self> {
        let root = skill_placement::staged_sibling(library);
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent)?;
        }
        create_owner_only_dir(&root)
            .with_context(|| format!("failed to create staging folder {}", root.display()))?;
        Ok(Self { root })
    }

    fn contents(&self) -> PathBuf {
        self.root.join("skill")
    }
}

impl Drop for StagedRevert {
    fn drop(&mut self) {
        if self.root.symlink_metadata().is_ok() {
            if let Err(err) = std::fs::remove_dir_all(&self.root) {
                log::warn!("could not remove {}: {err}", self.root.display());
            }
        }
    }
}

#[cfg(unix)]
fn create_owner_only_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_owner_only_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

fn validate_revert_paths(raw_paths: &[String]) -> Result<BTreeSet<String>> {
    if raw_paths.is_empty() {
        bail!("at least one file path is required when reverting specific files");
    }
    let mut validated = BTreeSet::new();
    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("revert path must not be empty");
        }
        if trimmed.contains('\0') {
            bail!("invalid revert path: contains NUL byte");
        }
        if trimmed.starts_with('/')
            || trimmed.starts_with('\\')
            || Path::new(trimmed).is_absolute()
            || has_windows_drive_prefix(trimmed)
        {
            bail!("revert path must be relative to the skill directory: {raw}");
        }
        let normalized = trimmed.replace('\\', "/");
        if normalized.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
            bail!("invalid revert path (traversal or empty segment): {raw}");
        }
        for component in Path::new(&normalized).components() {
            if !matches!(component, Component::Normal(_)) {
                bail!("invalid revert path: {raw}");
            }
        }
        if normalized == ".git" || normalized.starts_with(".git/") {
            bail!("cannot revert internal .git path: {raw}");
        }
        validated.insert(normalized);
    }
    Ok(validated)
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn load_valid_record(skill: &SkillRecord) -> Result<BaselineRecord> {
    if !is_git_source(&skill.source_type) && !is_checkpoint_source(&skill.source_type) {
        bail!(
            "cannot revert {} ({}): this skill type does not have a baseline",
            skill.name,
            skill.source_type
        );
    }
    let record = load_record(&skill.id)?;
    let valid = if is_checkpoint_source(&skill.source_type) {
        record.filter(|r| r.baseline.origin == Origin::Checkpoint)
    } else {
        record
    };
    valid.with_context(|| {
        if is_checkpoint_source(&skill.source_type) {
            format!(
                "cannot revert {}: no checkpoint baseline recorded yet (run `skills checkpoint --seed-missing` or `skills checkpoint {}`)",
                skill.name, skill.name
            )
        } else {
            format!(
                "cannot revert {}: baseline unknown (run `skills baseline rebuild {}` first)",
                skill.name, skill.name
            )
        }
    })
}

fn missing_base_tree_message(skill: &SkillRecord) -> String {
    if is_checkpoint_source(&skill.source_type) {
        format!(
            "cannot revert {}: checkpoint base tree is not in this device's local base store",
            skill.name
        )
    } else {
        format!(
            "cannot revert {}: baseline tree is not in this device's local base store; run `skills baseline rebuild {}` first",
            skill.name, skill.name
        )
    }
}

fn read_base_tree_blobs(tree_id: &str) -> Result<BTreeMap<String, (Vec<u8>, bool)>> {
    let repo = Repository::open_bare(base_store_path())
        .context("failed to open local baseline object store")?;
    let tree = repo
        .find_tree(Oid::from_str(tree_id)?)
        .with_context(|| format!("baseline tree {tree_id} not found in local base store"))?;
    let mut blobs = BTreeMap::new();
    let mut walk_err: Option<anyhow::Error> = None;
    tree.walk(TreeWalkMode::PreOrder, |dir, entry| {
        if entry.kind() != Some(ObjectType::Blob) {
            return TreeWalkResult::Ok;
        }
        let Some(name) = entry.name() else {
            return TreeWalkResult::Ok;
        };
        let rel = format!("{dir}{name}");
        match repo.find_blob(entry.id()) {
            Ok(blob) => {
                let executable = entry.filemode() == 0o100755;
                blobs.insert(rel, (blob.content().to_vec(), executable));
                TreeWalkResult::Ok
            }
            Err(err) => {
                walk_err = Some(err.into());
                TreeWalkResult::Abort
            }
        }
    })?;
    if let Some(err) = walk_err {
        return Err(err);
    }
    Ok(blobs)
}

fn recorded_ignore_bytes(record: &BaselineRecord) -> BTreeMap<String, Option<Vec<u8>>> {
    record
        .gitignores
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|file| (file.path.clone(), file.text.as_ref().map(|t| t.as_bytes().to_vec())))
        .collect()
}

fn read_current_tracked_files(library: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in content_hash::list_content_files_strict(library)? {
        let bytes = std::fs::read(&entry.path)
            .with_context(|| format!("failed to read {}", entry.path.display()))?;
        files.insert(entry.relative_path, bytes);
    }
    for ignore in ignore_files_of(library)? {
        let path = library.join(&ignore.path);
        let bytes = std::fs::read(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        files.insert(ignore.path, bytes);
    }
    Ok(files)
}

#[allow(clippy::too_many_arguments)]
fn stage_partial_revert(
    skill: &SkillRecord,
    library: &Path,
    staged: &Path,
    requested: &BTreeSet<String>,
    record: &BaselineRecord,
    base_blobs: &BTreeMap<String, (Vec<u8>, bool)>,
    base_ignores: &BTreeMap<String, Option<Vec<u8>>>,
    current_files: &BTreeMap<String, Vec<u8>>,
    preserved_local_only: &BTreeSet<String>,
) -> Result<RevertPlan> {
    // Validate every requested path exists in either baseline or current tree.
    for path in requested {
        let is_ignore = is_ignore_path(path);
        if is_ignore && record.gitignores.is_none() {
            bail!(
                "cannot revert {path}: this baseline of {} did not record .gitignore files",
                skill.name
            );
        }
        let in_base = if is_ignore {
            base_ignores.contains_key(path)
        } else {
            base_blobs.contains_key(path)
        };
        let in_current = current_files.contains_key(path) || library.join(path).is_file();
        if !in_base && !in_current {
            bail!(
                "unknown path for {}: {path} is not present in the baseline or current skill directory",
                skill.name
            );
        }
    }

    // Copy the entire current library tree into staging so untouched files
    // (including ignored local-only files) stay intact.
    copy_directory_contents(library, staged)?;

    let mut restored_files = Vec::new();
    let mut added_files = Vec::new();
    let mut deleted_files = Vec::new();

    for path in requested {
        let is_ignore = is_ignore_path(path);
        if is_ignore {
            if let Some(maybe_bytes) = base_ignores.get(path) {
                let bytes = maybe_bytes.as_ref().with_context(|| {
                    format!("cannot revert non-UTF-8 baseline .gitignore: {path}")
                })?;
                write_staged_file(staged, path, bytes, false)?;
                classify_restore_change(
                    path,
                    bytes,
                    current_files.get(path),
                    &mut restored_files,
                    &mut added_files,
                );
            } else {
                remove_staged_file(staged, path)?;
                if current_files.contains_key(path) {
                    deleted_files.push(path.clone());
                }
            }
            continue;
        }

        if let Some((bytes, executable)) = base_blobs.get(path) {
            write_staged_file(staged, path, bytes, *executable)?;
            classify_restore_change(
                path,
                bytes,
                current_files.get(path),
                &mut restored_files,
                &mut added_files,
            );
        } else {
            remove_staged_file(staged, path)?;
            if current_files.contains_key(path) || library.join(path).is_file() {
                deleted_files.push(path.clone());
            }
        }
    }

    let preserved: Vec<String> = preserved_local_only
        .iter()
        .filter(|path| !requested.contains(*path))
        .cloned()
        .collect();

    Ok(RevertPlan {
        restored_files,
        added_files,
        deleted_files,
        preserved_local_only: preserved,
    })
}

fn stage_full_revert(
    library: &Path,
    staged: &Path,
    record: &BaselineRecord,
    base_blobs: &BTreeMap<String, (Vec<u8>, bool)>,
    base_ignores: &BTreeMap<String, Option<Vec<u8>>>,
    current_files: &BTreeMap<String, Vec<u8>>,
    preserved_local_only: &BTreeSet<String>,
) -> Result<RevertPlan> {
    let mut restored_files = Vec::new();
    let mut added_files = Vec::new();
    let mut deleted_files = Vec::new();
    let mut kept_local_only = Vec::new();

    for (path, (bytes, executable)) in base_blobs {
        write_staged_file(staged, path, bytes, *executable)?;
        classify_restore_change(
            path,
            bytes,
            current_files.get(path),
            &mut restored_files,
            &mut added_files,
        );
    }

    if record.gitignores.is_some() {
        for (path, maybe_bytes) in base_ignores {
            let bytes = maybe_bytes.as_ref().with_context(|| {
                format!("cannot revert non-UTF-8 baseline .gitignore: {path}")
            })?;
            write_staged_file(staged, path, bytes, false)?;
            classify_restore_change(
                path,
                bytes,
                current_files.get(path),
                &mut restored_files,
                &mut added_files,
            );
        }
    } else {
        // Legacy baseline did not record `.gitignore` files: preserve the
        // existing ones rather than silently dropping owner ignore rules.
        for ignore in ignore_files_of(library)? {
            let bytes = std::fs::read(library.join(&ignore.path))?;
            write_staged_file(staged, &ignore.path, &bytes, false)?;
        }
    }

    // Carry over ignored local-only files that do not collide with any baseline
    // file path; colliding paths stay at baseline bytes so the exposure guard
    // catches and refuses clobbering them.
    for rel in preserved_local_only {
        if base_blobs.contains_key(rel) {
            continue;
        }
        let src = library.join(rel);
        if src.is_file() {
            copy_single_file(&src, &staged.join(rel))?;
            kept_local_only.push(rel.clone());
        }
    }

    for path in current_files.keys() {
        let is_ignore = is_ignore_path(path);
        let in_staged = if is_ignore {
            record.gitignores.is_none() || base_ignores.contains_key(path)
        } else {
            base_blobs.contains_key(path) || preserved_local_only.contains(path)
        };
        if !in_staged {
            deleted_files.push(path.clone());
        }
    }

    restored_files.sort();
    added_files.sort();
    deleted_files.sort();
    kept_local_only.sort();

    Ok(RevertPlan {
        restored_files,
        added_files,
        deleted_files,
        preserved_local_only: kept_local_only,
    })
}

fn classify_restore_change(
    path: &str,
    base_bytes: &[u8],
    current_bytes: Option<&Vec<u8>>,
    restored: &mut Vec<String>,
    added: &mut Vec<String>,
) {
    match current_bytes {
        None => added.push(path.to_string()),
        Some(now) if folded_sha256(now) != folded_sha256(base_bytes) => {
            restored.push(path.to_string());
        }
        Some(_) => {}
    }
}

fn is_ignore_path(path: &str) -> bool {
    path == GITIGNORE || path.ends_with(&format!("/{GITIGNORE}"))
}

fn write_staged_file(staged: &Path, rel: &str, bytes: &[u8], _executable: bool) -> Result<()> {
    let dest = staged.join(rel);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&dest, bytes).with_context(|| format!("failed to write {}", dest.display()))?;
    #[cfg(unix)]
    if _executable {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn remove_staged_file(staged: &Path, rel: &str) -> Result<()> {
    let dest = staged.join(rel);
    if dest.is_file() {
        std::fs::remove_file(&dest)
            .with_context(|| format!("failed to remove {}", dest.display()))?;
        let mut cursor = dest.parent();
        while let Some(dir) = cursor {
            if dir == staged {
                break;
            }
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
            cursor = dir.parent();
        }
    }
    Ok(())
}

fn copy_directory_contents(src_root: &Path, dst_root: &Path) -> Result<()> {
    let walk = WalkDir::new(src_root)
        .into_iter()
        .filter_entry(|entry| !(entry.file_type().is_dir() && entry.file_name() == ".git"));
    for entry in walk {
        let entry = entry.with_context(|| format!("failed to walk {}", src_root.display()))?;
        if entry.depth() == 0 {
            continue;
        }
        let rel = entry.path().strip_prefix(src_root).unwrap_or(entry.path());
        let dest = dst_root.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&dest)?;
        } else if entry.file_type().is_file() {
            copy_single_file(entry.path(), &dest)?;
        }
    }
    Ok(())
}

fn copy_single_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst).with_context(|| format!("failed to copy {}", src.display()))?;
    #[cfg(unix)]
    {
        let perms = std::fs::metadata(src)?.permissions();
        std::fs::set_permissions(dst, perms)?;
    }
    Ok(())
}

fn has_pending_conflict(store: &SkillStore, skill_id: &str) -> Result<bool> {
    Ok(store
        .list_pending_conflicts()?
        .into_iter()
        .any(|row| row.skill_id == skill_id))
}

fn refresh_skill_content_hash(store: &SkillStore, skill: &SkillRecord, live_hash: &str) -> Result<()> {
    let mut updated = skill.clone();
    updated.content_hash = Some(live_hash.to_string());
    updated.updated_at = chrono::Utc::now().timestamp_millis();
    store.upsert_skill(&updated)
}

/// Drop per-file notes for paths that are no longer changed after a revert.
/// Caller holds the repo lock.
fn reconcile_notes_unlocked(skill_id: &str, changes: Option<&LocalChanges>) {
    let Some(changes) = changes else {
        return;
    };
    if !changes.baseline_known() {
        return;
    }
    let Ok(notes) = crate::core::change_notes::load(skill_id) else {
        return;
    };
    if notes.is_empty() {
        return;
    }
    let changed: HashSet<&str> = changes.files.iter().map(|f| f.path.as_str()).collect();
    if notes.iter().all(|n| changed.contains(n.path.as_str())) {
        return;
    }
    let kept: Vec<_> = notes
        .into_iter()
        .filter(|n| changed.contains(n.path.as_str()))
        .collect();
    if kept.is_empty() {
        let _ = fork_files::remove_unlocked(ForkConcern::Notes, skill_id);
        return;
    }
    #[derive(Serialize)]
    struct NotesFile {
        skill_id: String,
        notes: Vec<crate::core::change_notes::ChangeNote>,
    }
    let _ = fork_files::write_unlocked(
        ForkConcern::Notes,
        skill_id,
        &NotesFile {
            skill_id: skill_id.to_string(),
            notes: kept,
        },
    );
}

// ── ignored local-only file discovery (mirrors skill_update_merge::exposure) ──

fn is_disposable(name: &str) -> bool {
    matches!(
        name,
        "__pycache__" | ".DS_Store" | "Thumbs.db" | ".skills-manager.lock"
    ) || name.ends_with(".pyc")
        || name.ends_with(".tmp")
}

/// Regular files in `library` that Git's active ignore rules exclude and that
/// are not unchanged baseline files.
fn ignored_local_only_files(
    library: &Path,
    baseline_files: &[BaselineFile],
) -> Result<BTreeSet<String>> {
    let shipped: HashMap<&str, &str> = baseline_files
        .iter()
        .map(|f| (f.path.as_str(), f.sha256.as_str()))
        .collect();

    let mut paths = Vec::new();
    let walk = WalkDir::new(library).into_iter().filter_entry(|entry| {
        let name = entry.file_name().to_string_lossy();
        entry.depth() == 0 || (name != ".git" && !is_disposable(&name))
    });
    for entry in walk {
        let entry = entry.with_context(|| format!("failed to walk {}", library.display()))?;
        if entry.file_type().is_file() {
            let rel = slash_path(entry.path().strip_prefix(library).unwrap_or(entry.path()));
            if !is_ignore_path(&rel) {
                paths.push(rel);
            }
        }
    }
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }

    let ignored = check_ignored_in_library(library, &paths)?;
    let mut local_only = BTreeSet::new();
    for path in paths.into_iter().filter(|p| ignored.contains(p)) {
        if let Some(sha) = shipped.get(path.as_str()) {
            let bytes = std::fs::read(library.join(&path))
                .with_context(|| format!("failed to read {path}"))?;
            if folded_sha256(&bytes) == *sha {
                continue;
            }
        }
        local_only.insert(path);
    }
    Ok(local_only)
}

fn check_ignored_in_library(skill_dir: &Path, paths: &[String]) -> Result<HashSet<String>> {
    let root =
        std::env::temp_dir().join(format!("skills-manager-revert-ignore-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<HashSet<String>> {
        let repo = Repository::init(&root)
            .context("failed to create a repository for ignore rules")?;
        let skills_dir = central_repo::skills_dir();
        let in_library = central_repo::relative_below(skill_dir, &skills_dir)
            .filter(|relative| !relative.as_os_str().is_empty());
        let prefix = in_library.as_deref().map_or_else(
            || {
                skill_dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "skill".to_string())
            },
            central_repo::slash_separated,
        );

        if in_library.is_some() {
            add_library_ignore_rules(&repo, &root, &prefix, &skills_dir)?;
        }
        for file in ignore_files_of(skill_dir)? {
            let dest = root.join(&prefix).join(&file.path);
            copy_rule_file(&skill_dir.join(&file.path), &dest)?;
        }

        let mut child = git_command()
            .arg("-C")
            .arg(&root)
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
            .flat_map(|path| format!("{prefix}/{path}\0").into_bytes())
            .collect();
        let (written, output) = std::thread::scope(|scope| {
            let writer = scope.spawn(move || stdin.write_all(&input));
            let output = child.wait_with_output();
            let written = writer
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the writer stopped")));
            (written, output)
        });
        let output = output.context("failed to run git check-ignore")?;
        if !matches!(output.status.code(), Some(0 | 1)) {
            let error = String::from_utf8_lossy(&output.stderr);
            bail!("git check-ignore failed: {}", error.trim());
        }
        written.context("failed to write to git check-ignore")?;

        let in_folder = format!("{prefix}/");
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|record| std::str::from_utf8(record).ok())
            .filter_map(|path| path.strip_prefix(&in_folder))
            .map(str::to_string)
            .collect())
    })();
    let _ = std::fs::remove_dir_all(&root);
    result
}

fn add_library_ignore_rules(
    repo: &Repository,
    temp_root: &Path,
    prefix: &str,
    skills_dir: &Path,
) -> Result<()> {
    let parents = prefix.rsplit_once('/').map_or("", |(parents, _)| parents);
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
            copy_rule_file(&skills_dir.join(&rules), &temp_root.join(&rules))?;
        }
    }

    let Ok(library) = Repository::open(skills_dir) else {
        return Ok(());
    };
    let git_dir = library.path();
    let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(common) => git_dir.join(common.trim_end_matches(['\n', '\r'])),
        Err(_) => git_dir.to_path_buf(),
    };
    let exclude = common_dir.join("info").join("exclude");
    if exclude.is_file() {
        copy_rule_file(&exclude, &repo.path().join("info").join("exclude"))?;
    }
    let settings = library
        .config()
        .context("failed to read the library's Git settings")?;
    let mut config = repo
        .config()
        .and_then(|config| config.open_level(ConfigLevel::Local))
        .context("failed to set up the repository for ignore rules")?;
    if let Ok(excludes) = settings.get_path("core.excludesfile") {
        let excludes = skills_dir.join(excludes);
        config.set_str("core.excludesfile", &excludes.to_string_lossy())?;
    }
    for name in ["core.ignorecase", "core.precomposeunicode"] {
        config.set_bool(name, settings.get_bool(name).unwrap_or(false))?;
    }
    Ok(())
}

fn copy_rule_file(source: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, dest).with_context(|| format!("failed to read {}", source.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests;
