//! Universal checkpoint baselines, seeding, accept, and revert (sm-w5y.2).
//!
//! `local` and `import` skills have no upstream Git repository, so in-place
//! edits through symlinks (such as Hermes `skill_manage`) previously stayed
//! invisible (`LocalState::Untracked`). This module manages `Origin::Checkpoint`
//! baselines in `.skills-manager/fork-checkpoint.<skill_id>.json` (kept
//! separate from upstream `fork-baseline.<skill_id>.json` so older builds never
//! prune synced checkpoints during startup recovery, CODEX-8), backed by
//! `cache_dir()/baselines.git` (`refs/baselines/<skill_id>`), plus safe staged
//! and surgical reverts for both checkpointed and upstream-backed skills.

use anyhow::{bail, Context, Result};
use git2::{ConfigLevel, ObjectType, Oid, Repository, TreeWalkMode, TreeWalkResult};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use super::{
    base_store_has_tree, base_store_path, folded_sha256, forget_replaced_ignore_files,
    ignore_files_of, ignore_manifest_of, is_checkpoint_source, is_git_source,
    load_checkpoint_record, load_record_for_skill, load_upstream_record, local_changes,
    remember_replaced_ignore_files, replaced_ignore_files, slash_path, validate_baseline_record,
    validate_ignore_rel_path, validate_manifest_rel_path, BaseStore, Baseline, BaselineFile,
    BaselineRecord, LocalChanges, LocalFileChange, LocalState, Origin, TreeNode, GITIGNORE,
};
use crate::core::audit_log::AuditDraft;
use crate::core::change_notes::MAX_NOTE_CHARS;
use crate::core::fork_files::{self, ForkConcern};
use crate::core::git_command::git_command;
use crate::core::repo_lock::RepoLock;
use crate::core::skill_placement;
use crate::core::skill_store::{SkillRecord, SkillStore, SkillTargetRecord};
use crate::core::skill_update_merge::exposure::{ensure_replacement_keeps_local_only, CheckFiles};
use crate::core::{central_repo, content_hash, file_watcher, sync_engine};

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
    /// Existing files whose contents (or mode/case spelling) were (or would be) restored.
    pub restored_files: Vec<String>,
    /// Files missing on disk that were (or would be) re-created from baseline.
    pub added_files: Vec<String>,
    /// Locally added files that were (or would be) deleted.
    pub deleted_files: Vec<String>,
    /// Ignored local-only files preserved intact across the revert.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub preserved_local_only: Vec<String>,
    /// Copy-mode deployment targets left untouched because they have independent
    /// local edits or protected local-only files (CODEX-5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_diverged_targets: Vec<String>,
    /// Updated local-change summary after applying the revert (`None` on `dry_run`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_changes: Option<LocalChanges>,
    pub content_hash_updated: bool,
}

pub(crate) fn checkpoint_revision(hash_or_id: &str) -> String {
    // Char-safe truncation so non-ASCII fallback revisions never panic (AGY-8).
    let prefix: String = hash_or_id.chars().take(12).collect();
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

/// Strict library containment check (CODEX-1): `central_path` must be a real
/// directory strictly inside `central_repo::skills_dir()`, never an outside
/// path or a symlink alias. Used identically by preview and apply.
fn validated_library_dir(skill_name: &str, central_path: &str) -> Result<PathBuf> {
    let path = crate::commands::skills::library_dir(central_path)
        .map_err(|err| anyhow::anyhow!(err.message))?;
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("library copy of {skill_name} is missing: {}", path.display());
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    };
    if meta.file_type().is_symlink() {
        bail!(
            "library copy of {skill_name} is a symlink ({}); Skills Manager will not modify an aliased skill folder",
            path.display()
        );
    }
    if !meta.file_type().is_dir() {
        bail!("library copy of {skill_name} is not a directory: {}", path.display());
    }
    // Re-check physical containment after statting the live entry.
    if !central_repo::is_strictly_inside(&path, &central_repo::skills_dir()) {
        bail!(
            "This skill is recorded outside the library ({central_path}); Skills Manager will not modify that folder"
        );
    }
    Ok(path)
}

/// One atomic single-pass snapshot of a local/import skill directory (CODEX-6).
/// Every artifact (`files`, `gitignores`, `content_hash`, `revision`, and
/// `BaseStore` blobs) is derived from the exact same read of each file.
struct CheckpointSnapshot {
    record: BaselineRecord,
    content_hash: String,
    tree_nodes: Option<TreeNode>,
    base_store: Option<BaseStore>,
}

fn capture_checkpoint_snapshot(
    skill_id: &str,
    dir: &Path,
    note: Option<String>,
    write_store: bool,
) -> Result<CheckpointSnapshot> {
    fork_files::path_for(ForkConcern::Checkpoint, skill_id)?;
    let entries = content_hash::list_content_files_strict(dir)?;
    if entries.is_empty() {
        bail!("no content files under {}", dir.display());
    }

    let base_store = if write_store {
        Some(BaseStore::open().context("failed to open local baseline object store")?)
    } else {
        None
    };

    let mut files = Vec::with_capacity(entries.len());
    let mut tree = TreeNode::default();
    let mut raw_hasher = Sha256::new();

    for entry in &entries {
        validate_manifest_rel_path(&entry.relative_path)?;
        let bytes = std::fs::read(&entry.path)
            .with_context(|| format!("failed to read {}", entry.path.display()))?;

        // Match `content_hash::hash_entries_reading` byte-for-byte from this
        // single read so DB content_hash, revision, manifest, and tree blobs
        // all reflect one consistent snapshot.
        raw_hasher.update(entry.relative_path.as_bytes());
        raw_hasher.update(&bytes);
        #[cfg(unix)]
        if let Some(bits) = entry.exec_bits {
            raw_hasher.update(&bits.to_le_bytes());
        }

        files.push(BaselineFile {
            path: entry.relative_path.clone(),
            sha256: folded_sha256(&bytes),
        });

        if let Some(base) = &base_store {
            let oid = base
                .repo
                .blob(&bytes)
                .with_context(|| format!("failed to write blob for {}", entry.relative_path))?;
            tree.insert(&entry.relative_path, oid, entry.is_executable());
        }
    }

    let gitignores = ignore_files_of(dir)?;
    let live_hash = hex::encode(raw_hasher.finalize());
    let revision = checkpoint_revision(&live_hash);

    let record = BaselineRecord {
        baseline: Baseline {
            skill_id: skill_id.to_string(),
            revision,
            origin: Origin::Checkpoint,
            recorded_at: chrono::Utc::now().timestamp(),
            tree_id: None,
            content_hash: Some(live_hash.clone()),
            files,
        },
        gitignores: Some(gitignores),
        checkpoint_note: note,
    };
    validate_baseline_record(skill_id, &record)?;

    Ok(CheckpointSnapshot {
        record,
        content_hash: live_hash,
        tree_nodes: write_store.then_some(tree),
        base_store,
    })
}

/// Commit a captured checkpoint snapshot into `baselines.git` and atomically
/// write `.skills-manager/fork-checkpoint.<skill_id>.json`. Restores the
/// previous ref in `baselines.git` if writing the manifest fails (CODEX-6).
fn publish_checkpoint_snapshot_unlocked(
    skill_id: &str,
    mut snapshot: CheckpointSnapshot,
) -> Result<BaselineRecord> {
    let base = snapshot
        .base_store
        .take()
        .context("checkpoint snapshot missing base store")?;
    let tree = snapshot
        .tree_nodes
        .take()
        .context("checkpoint snapshot missing tree")?;

    let previous_ref = base.read_ref_target(skill_id);
    let tree_oid = base
        .commit_tree(skill_id, &snapshot.record.baseline.revision, &tree)
        .context("failed to persist checkpoint tree in local base store")?;
    snapshot.record.baseline.tree_id = Some(tree_oid.to_string());
    validate_baseline_record(skill_id, &snapshot.record)?;

    if let Err(err) = fork_files::write_unlocked(ForkConcern::Checkpoint, skill_id, &snapshot.record)
    {
        base.restore_ref_target(skill_id, previous_ref);
        return Err(err).context("failed to write checkpoint manifest");
    }
    Ok(snapshot.record)
}

/// Build and persist an `Origin::Checkpoint` baseline for `skill_id` from `dir`.
/// Requires a verified tree and durable ref in `baselines.git` (CODEX-6).
/// Caller holds the repo lock.
pub fn record_checkpoint_unlocked(
    skill_id: &str,
    dir: &Path,
    note: Option<&str>,
) -> Result<Baseline> {
    let dir_str = dir.to_string_lossy();
    let validated = validated_library_dir(skill_id, &dir_str)?;
    let note = normalize_checkpoint_note(note)?;
    let snapshot = capture_checkpoint_snapshot(skill_id, &validated, note, true)?;
    let record = publish_checkpoint_snapshot_unlocked(skill_id, snapshot)?;
    Ok(record.baseline)
}

/// Convert an existing upstream baseline (`fork-baseline.<id>.json`) to a
/// durable local checkpoint (`fork-checkpoint.<id>.json`) while preserving its
/// base tree and file manifest so pre-existing local edits stay visible until
/// checkpointed (CODEX-7, CODEX-8, M2).
///
/// Fails closed if an existing baseline or checkpoint is unreadable, or if
/// `baselines.git` cannot verify/pin a recoverable tree (including when an
/// upstream baseline was recorded with `tree_id = None` and local edits are
/// already present). If the recorded tree is absent from `baselines.git` but
/// the live library copy still matches the upstream baseline, captures and
/// pins the live tree so the resulting checkpoint is revertible. If no
/// upstream baseline exists, snapshots `central_path` as a fresh checkpoint.
/// Caller holds the repo lock.
pub fn convert_to_checkpoint_unlocked(skill_id: &str, central_path: &Path) -> Result<Baseline> {
    if let Some(existing) = load_checkpoint_record(skill_id)? {
        let Some(tree_id) = existing.baseline.tree_id.as_deref() else {
            bail!(
                "existing checkpoint for {skill_id} has no local base tree and cannot be reverted"
            );
        };
        let base = BaseStore::open().context("failed to open local baseline object store")?;
        base.ensure_tree_pinned(skill_id, &existing.baseline.revision, tree_id)?;
        return Ok(existing.baseline);
    }

    let Some(mut record) = load_upstream_record(skill_id)? else {
        return record_checkpoint_unlocked(skill_id, central_path, None);
    };

    let basis = record
        .baseline
        .tree_id
        .as_deref()
        .or(record.baseline.content_hash.as_deref())
        .unwrap_or(record.baseline.revision.as_str())
        .to_string();
    let new_revision = checkpoint_revision(&basis);
    record.baseline.origin = Origin::Checkpoint;
    record.baseline.revision = new_revision.clone();
    record.baseline.recorded_at = chrono::Utc::now().timestamp();
    validate_baseline_record(skill_id, &record)?;

    let base = BaseStore::open().context("failed to open local baseline object store")?;
    if let Some(tree_id) = record.baseline.tree_id.as_deref() {
        let tree_oid = Oid::from_str(tree_id)
            .with_context(|| format!("invalid baseline tree id {tree_id:?} for {skill_id}"))?;
        if base.repo.find_tree(tree_oid).is_ok() {
            let base_blobs = read_base_tree_blobs(tree_id)?;
            verify_manifest_matches_base_blobs(skill_id, &record.baseline.files, &base_blobs)?;

            let previous_ref = base.read_ref_target(skill_id);
            base.ensure_tree_pinned(skill_id, &new_revision, tree_id)?;
            if let Err(err) = fork_files::write_unlocked(ForkConcern::Checkpoint, skill_id, &record)
            {
                base.restore_ref_target(skill_id, previous_ref);
                return Err(err).context("failed to write converted checkpoint manifest");
            }
            return Ok(record.baseline);
        }
    }

    // No recoverable tree in `baselines.git`: only synthesize a checkpoint tree
    // from the live library copy when it still matches the upstream baseline.
    drop(base);
    let validated = validated_library_dir(skill_id, &central_path.to_string_lossy())?;
    let snapshot = capture_checkpoint_snapshot(skill_id, &validated, None, true)?;
    if !snapshot_matches_baseline_record(&snapshot.record, &record) {
        bail!(
            "cannot convert upstream baseline for {skill_id} to a local checkpoint: base tree is unavailable in local base store and local edits are present"
        );
    }
    let published = publish_checkpoint_snapshot_unlocked(skill_id, snapshot)?;
    Ok(published.baseline)
}

fn snapshot_matches_baseline_record(live: &BaselineRecord, recorded: &BaselineRecord) -> bool {
    let live_files: BTreeMap<&str, &str> = live
        .baseline
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.sha256.as_str()))
        .collect();
    let recorded_files: BTreeMap<&str, &str> = recorded
        .baseline
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.sha256.as_str()))
        .collect();
    if live_files != recorded_files {
        return false;
    }

    if let Some(expected_ignores) = recorded.gitignores.as_deref() {
        let live_ignores: BTreeMap<&str, &str> = live
            .gitignores
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|file| (file.path.as_str(), file.sha256.as_str()))
            .collect();
        let recorded_ignores: BTreeMap<&str, &str> = expected_ignores
            .iter()
            .map(|file| (file.path.as_str(), file.sha256.as_str()))
            .collect();
        if live_ignores != recorded_ignores {
            return false;
        }
    }
    true
}

/// Snapshot every `local` or `import` skill that currently lacks a
/// `fork-checkpoint.<skill_id>.json` baseline. Zero network calls, idempotent,
/// and safe under `RepoLock`. When `dry_run` is true, computes the exact report
/// without modifying disk, `baselines.git`, or SQLite.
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

    let pending: HashSet<String> = store
        .list_pending_conflicts()?
        .into_iter()
        .map(|row| row.skill_id)
        .collect();

    let mut entries = Vec::with_capacity(targets.len());
    for skill in &targets {
        match load_checkpoint_record(&skill.id) {
            Ok(Some(existing)) => {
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
            Err(err) => {
                // Never overwrite an unreadable existing checkpoint (CODEX-6).
                entries.push(SeedCheckpointEntry {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    source_type: skill.source_type.clone(),
                    status: SeedCheckpointStatus::Failed,
                    revision: None,
                    file_count: None,
                    message: Some(format!("unreadable existing checkpoint: {err:#}")),
                });
                continue;
            }
            Ok(None) => {}
        }

        if pending.contains(&skill.id) {
            entries.push(SeedCheckpointEntry {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                source_type: skill.source_type.clone(),
                status: SeedCheckpointStatus::Skipped,
                revision: None,
                file_count: None,
                message: Some(
                    "a library sync conflict on this skill is pending; resolve it first"
                        .to_string(),
                ),
            });
            continue;
        }

        if crate::core::source_state::has_pending_source_transition(&skill.id) {
            entries.push(SeedCheckpointEntry {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                source_type: skill.source_type.clone(),
                status: SeedCheckpointStatus::Skipped,
                revision: None,
                file_count: None,
                message: Some(
                    "a source transition is pending on this skill; finish recovery first"
                        .to_string(),
                ),
            });
            continue;
        }

        let dir = match validated_library_dir(&skill.name, &skill.central_path) {
            Ok(dir) => dir,
            Err(err) => {
                entries.push(SeedCheckpointEntry {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    source_type: skill.source_type.clone(),
                    status: SeedCheckpointStatus::Failed,
                    revision: None,
                    file_count: None,
                    message: Some(format!("{err:#}")),
                });
                continue;
            }
        };

        let entry = if dry_run {
            match capture_checkpoint_snapshot(&skill.id, &dir, None, false) {
                Ok(snapshot) => SeedCheckpointEntry {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    source_type: skill.source_type.clone(),
                    status: SeedCheckpointStatus::Seeded,
                    revision: Some(snapshot.record.baseline.revision),
                    file_count: Some(snapshot.record.baseline.files.len()),
                    message: None,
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
            let result = capture_checkpoint_snapshot(&skill.id, &dir, None, true)
                .and_then(|snap| {
                    let live_hash = snap.content_hash.clone();
                    let record = publish_checkpoint_snapshot_unlocked(&skill.id, snap)?;
                    Ok((record, live_hash))
                });
            match result {
                Ok((record, live_hash)) => {
                    let _ = refresh_skill_content_hash(store, skill, &live_hash);
                    SeedCheckpointEntry {
                        skill_id: skill.id.clone(),
                        name: skill.name.clone(),
                        source_type: skill.source_type.clone(),
                        status: SeedCheckpointStatus::Seeded,
                        revision: Some(record.baseline.revision),
                        file_count: Some(record.baseline.files.len()),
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
/// merge baseline is never overwritten. Derives revision, manifest, blobs, and
/// DB content hash from one single read pass and requires a verified base tree
/// and durable ref in `baselines.git` (CODEX-6).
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

    let dir = validated_library_dir(&skill.name, &skill.central_path)?;
    if has_pending_conflict(store, &skill.id)? {
        bail!(
            "cannot checkpoint {}: a library sync conflict on this skill is pending; resolve it first",
            skill.name
        );
    }

    let existing = match load_checkpoint_record(&skill.id) {
        Ok(record) => (record, false),
        Err(err) => {
            log::warn!(
                "replacing unreadable checkpoint baseline for {} on explicit accept: {err:#}",
                skill.id
            );
            (None, true)
        }
    };

    let snapshot = capture_checkpoint_snapshot(&skill.id, &dir, normalized_note.clone(), !dry_run)?;
    let (previous_state, previous_revision, accepted_files) =
        previous_diff_against_snapshot(&existing, &snapshot.record);
    let live_hash = snapshot.content_hash.clone();
    let content_hash_updated = skill.content_hash.as_deref() != Some(live_hash.as_str());

    if dry_run {
        return Ok(CheckpointResult {
            ok: true,
            dry_run: true,
            skill_id: skill.id,
            name: skill.name,
            previous_state,
            previous_revision,
            revision: snapshot.record.baseline.revision,
            file_count: snapshot.record.baseline.files.len(),
            accepted_files,
            checkpoint_note: normalized_note,
            content_hash_updated,
        });
    }

    // Re-verify library containment right before persisting (CODEX-1).
    let _ = validated_library_dir(&skill.name, &skill.central_path)?;
    let published = publish_checkpoint_snapshot_unlocked(&skill.id, snapshot)?;

    // Clear stale per-file notes only AFTER the new checkpoint persisted.
    if let Err(err) = fork_files::remove_unlocked(ForkConcern::Notes, &skill.id) {
        log::warn!("could not clear stale change notes for {}: {err:#}", skill.id);
    }
    if content_hash_updated {
        refresh_skill_content_hash(store, &skill, &live_hash)?;
    }

    let detail = match &normalized_note {
        Some(text) => format!(
            "checkpoint {} ({} file(s)): {text}",
            published.baseline.revision,
            accepted_files.len()
        ),
        None => format!(
            "checkpoint {} ({} file(s))",
            published.baseline.revision,
            accepted_files.len()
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
        previous_state,
        previous_revision,
        revision: published.baseline.revision,
        file_count: published.baseline.files.len(),
        accepted_files,
        checkpoint_note: normalized_note,
        content_hash_updated,
    })
}

fn previous_diff_against_snapshot(
    existing: &(Option<BaselineRecord>, bool),
    next: &BaselineRecord,
) -> (LocalState, Option<String>, Vec<LocalFileChange>) {
    match existing {
        (None, true) => (LocalState::BaselineUnknown, None, Vec::new()),
        (None, false) => (LocalState::Untracked, None, Vec::new()),
        (Some(prev), _) => {
            let mut changes =
                super::file_changes(&prev.baseline.files, &next.baseline.files);
            if let (Some(prev_ig), Some(next_ig)) = (prev.ignore_manifest(), next.ignore_manifest())
            {
                changes.extend(super::file_changes(&prev_ig, &next_ig));
                changes.sort_by(|a, b| a.path.cmp(&b.path));
            }
            let state = if changes.is_empty() {
                LocalState::Clean
            } else {
                LocalState::Changed
            };
            (state, Some(prev.baseline.revision.clone()), changes)
        }
    }
}

/// Restore a skill (or selected relative paths) back to its recorded baseline
/// tree stored in `cache_dir()/baselines.git`. Works for both `Origin::Checkpoint`
/// (`local`/`import`) and upstream (`git`/`skillssh`) skills.
///
/// Safety properties enforced identically on `--dry-run` and apply:
/// - Strict library containment verified before read/stage and again before publish (CODEX-1).
/// - All synced manifest and `.gitignore` paths validated before any write (CODEX-2).
/// - `--dry-run` stages only inside a private `0700` folder outside `central_repo::skills_dir()` (AGY-1).
/// - Partial revert applies surgically in-place to selected paths only, preserving
///   every unselected file, symlink, nested `.git`, and directory mode (CODEX-3, AGY-9).
/// - Volume case-sensitivity-aware operand resolution with explicit two-step
///   case-only rename (CODEX-4).
/// - Unix executable mode included in plan comparison and restored cleanly (CODEX-21).
/// - Concurrent external edits detected before publication / swap rollback (CODEX-9).
/// - Diverged global copy targets are preserved and reported in `skipped_diverged_targets`;
///   clean copy targets refresh even on `.gitignore`-only reverts or retries (CODEX-5, AGY-9).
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
    let library = validated_library_dir(&skill.name, &skill.central_path)?;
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
    verify_manifest_matches_base_blobs(&skill.name, &record.baseline.files, &base_blobs)?;
    let base_ignores = recorded_ignore_bytes(&record)?;
    let case_insensitive = dir_is_case_insensitive(&library);
    let pre_revert_lib_hash = content_hash::hash_directory(&library)?;
    let pre_revert_lib_ignores = ignore_manifest_of(&library)?;
    let current_files = read_current_tracked_files(&library)?;
    let preserved_local_only = ignored_local_only_files(&library, &record.baseline.files)?;

    match selected {
        Some(requested) => revert_partial(
            store,
            &skill,
            &library,
            &requested,
            &record,
            &base_blobs,
            &base_ignores,
            &current_files,
            &preserved_local_only,
            case_insensitive,
            &pre_revert_lib_hash,
            &pre_revert_lib_ignores,
            dry_run,
        ),
        None => revert_full(
            store,
            &skill,
            &library,
            &record,
            &base_blobs,
            &base_ignores,
            &current_files,
            &preserved_local_only,
            case_insensitive,
            &pre_revert_lib_hash,
            &pre_revert_lib_ignores,
            dry_run,
        ),
    }
}

// ── partial (surgical in-place) revert ──

#[allow(clippy::too_many_arguments)]
fn revert_partial(
    store: &SkillStore,
    skill: &SkillRecord,
    library: &Path,
    requested: &BTreeSet<String>,
    record: &BaselineRecord,
    base_blobs: &BTreeMap<String, (Vec<u8>, bool)>,
    base_ignores: &BTreeMap<String, Option<Vec<u8>>>,
    current_files: &BTreeMap<String, CurrentFile>,
    preserved_local_only: &BTreeSet<String>,
    case_insensitive: bool,
    pre_revert_lib_hash: &str,
    pre_revert_lib_ignores: &[BaselineFile],
    dry_run: bool,
) -> Result<RevertResult> {
    let actions = resolve_partial_actions(
        skill,
        library,
        requested,
        record,
        base_blobs,
        base_ignores,
        current_files,
        case_insensitive,
    )?;

    // Snapshot the pre-stage state of ONLY selected paths for concurrent-edit
    // verification right before in-place application (CODEX-9).
    let pre_selected_snapshots = capture_selected_snapshots(library, &actions)?;

    // Build an isolated 0700 exposure-check candidate OUTSIDE central_repo::skills_dir()
    // so neither dry-run nor partial apply ever writes temp folders into skills_dir() (AGY-1).
    let exposure_stage = StagedRevert::new_private_outside_library()?;
    let candidate = exposure_stage.contents();
    std::fs::create_dir_all(&candidate)
        .with_context(|| format!("failed to create {}", candidate.display()))?;
    copy_regular_files_for_exposure(library, &candidate)?;

    let mut restored_files = Vec::new();
    let mut added_files = Vec::new();
    let mut deleted_files = Vec::new();
    let mut affected_paths = BTreeSet::new();

    for action in &actions {
        match action {
            SelectedAction::Write {
                base_path,
                disk_path,
                bytes,
                executable,
                kind,
                ..
            } => {
                if let Some(old) = disk_path {
                    if old != base_path && case_insensitive {
                        remove_staged_file(&candidate, old)?;
                    }
                    affected_paths.insert(old.clone());
                }
                affected_paths.insert(base_path.clone());
                let existing_mode = disk_path
                    .as_deref()
                    .and_then(|p| current_files.get(p))
                    .and_then(|f| f.unix_mode);
                write_staged_file(&candidate, base_path, bytes, *executable, existing_mode)?;
                match kind {
                    RestoreKind::Add => added_files.push(base_path.clone()),
                    RestoreKind::Restore => restored_files.push(base_path.clone()),
                    RestoreKind::Unchanged => {}
                }
            }
            SelectedAction::Delete { disk_path, .. } => {
                affected_paths.insert(disk_path.clone());
                remove_staged_file(&candidate, disk_path)?;
                deleted_files.push(disk_path.clone());
            }
        }
    }

    restored_files.sort();
    added_files.sort();
    deleted_files.sort();

    // Authoritative safety gate on BOTH dry-run and real apply.
    ensure_replacement_keeps_local_only(
        "Revert",
        library,
        &candidate,
        record.gitignores.as_deref(),
        Some(&record.baseline.files),
        CheckFiles::ReplacedOrDeleted,
    )?;

    let post_ignores = ignore_manifest_of(&candidate)?;
    let staged_hash = content_hash::hash_directory(&candidate)?;
    let content_hash_updated = skill.content_hash.as_deref() != Some(staged_hash.as_str());

    let preserved: Vec<String> = preserved_local_only
        .iter()
        .filter(|path| !path_in_set(path, &affected_paths, case_insensitive))
        .cloned()
        .collect();

    let copy_plan = plan_copy_target_refresh(
        store,
        &skill.id,
        library,
        &candidate,
        record,
        pre_revert_lib_hash,
        pre_revert_lib_ignores,
        &staged_hash,
        &post_ignores,
    )?;

    if dry_run {
        return Ok(RevertResult {
            ok: true,
            dry_run: true,
            skill_id: skill.id.clone(),
            name: skill.name.clone(),
            baseline_revision: record.baseline.revision.clone(),
            baseline_origin: record.baseline.origin,
            restored_files,
            added_files,
            deleted_files,
            preserved_local_only: preserved,
            skipped_diverged_targets: copy_plan.skipped_diverged,
            local_changes: None,
            content_hash_updated,
        });
    }

    #[cfg(test)]
    invoke_before_publish_hook(library);

    // Re-verify library containment and selected-path concurrent-edit guard
    // immediately before touching the live skill folder (CODEX-1, CODEX-9).
    let _ = validated_library_dir(&skill.name, &skill.central_path)?;
    verify_selected_snapshots_unchanged(library, &pre_selected_snapshots)?;

    let has_disk_changes =
        !restored_files.is_empty() || !added_files.is_empty() || !deleted_files.is_empty();
    let ignores_changed = pre_revert_lib_ignores != post_ignores.as_slice();
    if ignores_changed {
        remember_replaced_ignore_files(&skill.id, pre_revert_lib_ignores, &post_ignores)?;
    }

    if has_disk_changes {
        file_watcher::mute_self_writes(library);
        apply_partial_actions_in_place(library, &actions, current_files, case_insensitive)?;
    }

    drop(exposure_stage);

    finish_revert_after_publish(
        store,
        skill,
        library,
        record,
        pre_revert_lib_hash,
        pre_revert_lib_ignores,
        restored_files,
        added_files,
        deleted_files,
        preserved,
    )
}

// ── full revert ──

#[allow(clippy::too_many_arguments)]
fn revert_full(
    store: &SkillStore,
    skill: &SkillRecord,
    library: &Path,
    record: &BaselineRecord,
    base_blobs: &BTreeMap<String, (Vec<u8>, bool)>,
    base_ignores: &BTreeMap<String, Option<Vec<u8>>>,
    current_files: &BTreeMap<String, CurrentFile>,
    preserved_local_only: &BTreeSet<String>,
    case_insensitive: bool,
    pre_revert_lib_hash: &str,
    pre_revert_lib_ignores: &[BaselineFile],
    dry_run: bool,
) -> Result<RevertResult> {
    // Reject ambiguous case collisions inside a synthetic baseline on case-insensitive volumes (CODEX-4).
    if case_insensitive {
        ensure_no_baseline_case_collisions(base_blobs, base_ignores)?;
    }

    // Capture full raw inventory BEFORE staging for both unrepresented-entry
    // preflight (CODEX-3) and concurrent-edit verification at swap time (CODEX-9).
    let pre_inventory = FullInventory::capture(library)?;
    preflight_full_revert_unrepresented(&pre_inventory)?;

    // AGY-1: dry-run stages ONLY outside `central_repo::skills_dir()`; real full
    // revert mutes `file_watcher` BEFORE creating its sibling stage.
    let stage = if dry_run {
        StagedRevert::new_private_outside_library()?
    } else {
        StagedRevert::new_in_library(library)?
    };
    let staged = stage.contents();
    std::fs::create_dir_all(&staged)
        .with_context(|| format!("failed to create {}", staged.display()))?;

    let plan = stage_full_revert(
        library,
        &staged,
        record,
        base_blobs,
        base_ignores,
        current_files,
        preserved_local_only,
        case_insensitive,
    )?;

    // Authoritative safety gate on BOTH dry-run and real apply.
    ensure_replacement_keeps_local_only(
        "Revert",
        library,
        &staged,
        record.gitignores.as_deref(),
        Some(&record.baseline.files),
        CheckFiles::ReplacedOrDeleted,
    )?;

    let post_ignores = ignore_manifest_of(&staged)?;
    let staged_hash = content_hash::hash_directory(&staged)?;
    let content_hash_updated = skill.content_hash.as_deref() != Some(staged_hash.as_str());

    let copy_plan = plan_copy_target_refresh(
        store,
        &skill.id,
        library,
        &staged,
        record,
        pre_revert_lib_hash,
        pre_revert_lib_ignores,
        &staged_hash,
        &post_ignores,
    )?;

    if dry_run {
        return Ok(RevertResult {
            ok: true,
            dry_run: true,
            skill_id: skill.id.clone(),
            name: skill.name.clone(),
            baseline_revision: record.baseline.revision.clone(),
            baseline_origin: record.baseline.origin,
            restored_files: plan.restored_files,
            added_files: plan.added_files,
            deleted_files: plan.deleted_files,
            preserved_local_only: plan.preserved_local_only,
            skipped_diverged_targets: copy_plan.skipped_diverged,
            local_changes: None,
            content_hash_updated,
        });
    }

    #[cfg(test)]
    invoke_before_publish_hook(library);

    // Re-verify library containment immediately before swap (CODEX-1).
    let _ = validated_library_dir(&skill.name, &skill.central_path)?;

    let has_disk_changes = !plan.restored_files.is_empty()
        || !plan.added_files.is_empty()
        || !plan.deleted_files.is_empty();
    let ignores_changed = pre_revert_lib_ignores != post_ignores.as_slice();
    if ignores_changed {
        remember_replaced_ignore_files(&skill.id, pre_revert_lib_ignores, &post_ignores)?;
    }

    if has_disk_changes {
        file_watcher::mute_self_writes(&stage.root);
        file_watcher::mute_self_writes(library);
        swap_skill_directory_checking_concurrent_writes(&staged, library, &pre_inventory)?;
    }

    drop(stage);

    finish_revert_after_publish(
        store,
        skill,
        library,
        record,
        pre_revert_lib_hash,
        pre_revert_lib_ignores,
        plan.restored_files,
        plan.added_files,
        plan.deleted_files,
        plan.preserved_local_only,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_revert_after_publish(
    store: &SkillStore,
    skill: &SkillRecord,
    library: &Path,
    record: &BaselineRecord,
    pre_revert_lib_hash: &str,
    pre_revert_lib_ignores: &[BaselineFile],
    restored_files: Vec<String>,
    added_files: Vec<String>,
    deleted_files: Vec<String>,
    preserved_local_only: Vec<String>,
) -> Result<RevertResult> {
    let live_hash = content_hash::hash_directory(library)?;
    let live_ignores = ignore_manifest_of(library)?;
    let db_updated = skill.content_hash.as_deref() != Some(live_hash.as_str());
    if db_updated {
        refresh_skill_content_hash(store, skill, &live_hash)?;
    }

    // Always evaluate copy targets (even when library itself had no changes,
    // so a retry after an interrupted resync refreshes stale clean copies, CODEX-5).
    let skipped_diverged_targets = apply_copy_target_refresh(
        store,
        &skill.id,
        library,
        record,
        pre_revert_lib_hash,
        pre_revert_lib_ignores,
        &live_hash,
        &live_ignores,
    )?;

    let updated_skill = store.get_skill_by_id(&skill.id)?.unwrap_or_else(|| skill.clone());
    let updated_changes = local_changes(store, &updated_skill).ok();
    reconcile_notes_unlocked(&skill.id, updated_changes.as_ref());

    let detail = format!(
        "reverted to {} ({} restored, {} added, {} deleted)",
        record.baseline.revision,
        restored_files.len(),
        added_files.len(),
        deleted_files.len()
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
        skill_id: skill.id.clone(),
        name: skill.name.clone(),
        baseline_revision: record.baseline.revision.clone(),
        baseline_origin: record.baseline.origin,
        restored_files,
        added_files,
        deleted_files,
        preserved_local_only,
        skipped_diverged_targets,
        local_changes: updated_changes,
        content_hash_updated: db_updated,
    })
}

// ── copy-target divergence protection & refresh (CODEX-5, AGY-9) ──

struct CopyRefreshPlan {
    clean_to_refresh: Vec<SkillTargetRecord>,
    already_matching_stale_hash: Vec<SkillTargetRecord>,
    skipped_diverged: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn plan_copy_target_refresh(
    store: &SkillStore,
    skill_id: &str,
    library: &Path,
    candidate_library: &Path,
    record: &BaselineRecord,
    pre_revert_lib_hash: &str,
    pre_revert_lib_ignores: &[BaselineFile],
    post_revert_lib_hash: &str,
    post_revert_lib_ignores: &[BaselineFile],
) -> Result<CopyRefreshPlan> {
    let targets = store.get_targets_for_skill(skill_id)?;
    let replaced_ignores = replaced_ignore_files(skill_id).unwrap_or_default();

    let mut clean_to_refresh = Vec::new();
    let mut already_matching_stale_hash = Vec::new();
    let mut skipped_diverged = Vec::new();

    for target in targets {
        if target.mode != "copy" {
            continue;
        }
        let target_path = Path::new(&target.target_path);
        let state = sync_engine::classify_target(target_path, Some(library))?;
        match state {
            sync_engine::TargetState::Absent => {
                clean_to_refresh.push(target);
            }
            sync_engine::TargetState::RealDir => {
                if copy_target_has_protected_metadata(target_path) {
                    skipped_diverged.push(target.target_path.clone());
                    continue;
                }
                let copy_hash = match content_hash::hash_directory(target_path) {
                    Ok(hash) => hash,
                    Err(_) => {
                        skipped_diverged.push(target.target_path.clone());
                        continue;
                    }
                };
                let copy_ignores = match ignore_manifest_of(target_path) {
                    Ok(ignores) => ignores,
                    Err(_) => {
                        skipped_diverged.push(target.target_path.clone());
                        continue;
                    }
                };

                // Already matches post-revert library (both content and .gitignore).
                if copy_hash == post_revert_lib_hash && copy_ignores == post_revert_lib_ignores {
                    if target.source_hash.as_deref() != Some(post_revert_lib_hash) {
                        already_matching_stale_hash.push(target);
                    }
                    continue;
                }

                // Clean copy check: live content must match the last synced hash
                // (or pre-revert library hash) AND its ignore rules must match
                // pre-revert, replaced-pending, or post-revert ignore rules.
                let content_clean = target
                    .source_hash
                    .as_deref()
                    .is_some_and(|h| h == copy_hash)
                    || copy_hash == pre_revert_lib_hash;
                let ignores_clean = copy_ignores == pre_revert_lib_ignores
                    || copy_ignores == post_revert_lib_ignores
                    || replaced_ignores.iter().any(|old| old == &copy_ignores);

                if !content_clean || !ignores_clean {
                    skipped_diverged.push(target.target_path.clone());
                    continue;
                }

                // Protect local-only ignored files inside the agent copy too.
                let exposure_ok = ensure_replacement_keeps_local_only(
                    "Revert copy refresh",
                    target_path,
                    candidate_library,
                    record.gitignores.as_deref(),
                    Some(&record.baseline.files),
                    CheckFiles::ReplacedOrDeleted,
                )
                .is_ok();
                if !exposure_ok {
                    skipped_diverged.push(target.target_path.clone());
                    continue;
                }

                clean_to_refresh.push(target);
            }
            sync_engine::TargetState::ForeignLink
            | sync_engine::TargetState::RealFile
            | sync_engine::TargetState::LinkToSource => {
                skipped_diverged.push(target.target_path.clone());
            }
        }
    }

    skipped_diverged.sort();
    Ok(CopyRefreshPlan {
        clean_to_refresh,
        already_matching_stale_hash,
        skipped_diverged,
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_copy_target_refresh(
    store: &SkillStore,
    skill_id: &str,
    library: &Path,
    record: &BaselineRecord,
    pre_revert_lib_hash: &str,
    pre_revert_lib_ignores: &[BaselineFile],
    live_hash: &str,
    live_ignores: &[BaselineFile],
) -> Result<Vec<String>> {
    let plan = plan_copy_target_refresh(
        store,
        skill_id,
        library,
        library,
        record,
        pre_revert_lib_hash,
        pre_revert_lib_ignores,
        live_hash,
        live_ignores,
    )?;

    for target in plan.already_matching_stale_hash {
        let updated_target = SkillTargetRecord {
            synced_at: Some(chrono::Utc::now().timestamp_millis()),
            status: "ok".to_string(),
            last_error: None,
            source_hash: Some(live_hash.to_string()),
            ..target
        };
        store.insert_target(&updated_target)?;
    }

    let mut skipped_diverged = plan.skipped_diverged;

    for target in plan.clean_to_refresh {
        let target_path = Path::new(&target.target_path);
        if target_path.symlink_metadata().is_ok_and(|meta| meta.file_type().is_dir())
            && copy_target_has_protected_metadata(target_path)
        {
            skipped_diverged.push(target.target_path.clone());
            continue;
        }
        sync_engine::sync_skill(
            library,
            target_path,
            sync_engine::SyncMode::Copy,
            sync_engine::ReplacePolicy::Recorded {
                mode: target.mode.as_str(),
            },
        )?;
        let updated_target = SkillTargetRecord {
            synced_at: Some(chrono::Utc::now().timestamp_millis()),
            status: "ok".to_string(),
            last_error: None,
            source_hash: Some(live_hash.to_string()),
            ..target
        };
        store.insert_target(&updated_target)?;
    }

    skipped_diverged.sort();
    skipped_diverged.dedup();
    // All clean copies are now caught up; clear pending ignore-rule markers.
    forget_replaced_ignore_files(skill_id)?;
    Ok(skipped_diverged)
}

/// Whether a live copy-mode deployment directory contains `.git` metadata
/// (at root or nested) or unrepresented symlinks/special entries that
/// `sync_skill` would destroy on replacement (B1). Fails closed on walk error.
fn copy_target_has_protected_metadata(target_path: &Path) -> bool {
    for entry in WalkDir::new(target_path).min_depth(1).follow_links(false) {
        let Ok(entry) = entry else {
            return true;
        };
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
        {
            return true;
        }
        let ft = entry.file_type();
        if ft.is_symlink() || (!ft.is_file() && !ft.is_dir()) {
            return true;
        }
        #[cfg(windows)]
        if ft.is_dir() && junction::exists(entry.path()).unwrap_or(false) {
            return true;
        }
    }
    false
}

// ── staging, case resolution, mode restoration & concurrent guards ──

struct RevertPlan {
    restored_files: Vec<String>,
    added_files: Vec<String>,
    deleted_files: Vec<String>,
    preserved_local_only: Vec<String>,
}

struct CurrentFile {
    bytes: Vec<u8>,
    executable: bool,
    unix_mode: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoreKind {
    Unchanged,
    Restore,
    Add,
}

enum SelectedAction {
    Write {
        base_path: String,
        disk_path: Option<String>,
        bytes: Vec<u8>,
        executable: bool,
        kind: RestoreKind,
    },
    Delete {
        disk_path: String,
    },
}

/// Pure restore decision shared by partial/full revert and unit-testable for
/// Unix executable mode bits on every platform (CODEX-4, CODEX-21).
pub(crate) fn classify_restore_action(
    base_path: &str,
    base_bytes: &[u8],
    base_executable: bool,
    current: Option<(&str, &[u8], bool)>,
    check_exec_mode: bool,
) -> RestoreKind {
    match current {
        None => RestoreKind::Add,
        Some((disk_path, now_bytes, now_exec)) => {
            if disk_path != base_path
                || folded_sha256(now_bytes) != folded_sha256(base_bytes)
                || (check_exec_mode && now_exec != base_executable)
            {
                RestoreKind::Restore
            } else {
                RestoreKind::Unchanged
            }
        }
    }
}

/// Owns a private `0700` staging directory, either outside `central_repo::skills_dir()`
/// (for `--dry-run` and partial exposure checks, AGY-1) or beside `library`
/// (for full atomic swap, muted BEFORE creation, AGY-1).
struct StagedRevert {
    root: PathBuf,
    in_library: bool,
}

impl StagedRevert {
    fn new_private_outside_library() -> Result<Self> {
        let parent = central_repo::cache_dir().join("revert-staging");
        std::fs::create_dir_all(&parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let root = parent.join(format!("stage-{}", uuid::Uuid::new_v4()));
        create_owner_only_dir(&root)
            .with_context(|| format!("failed to create staging folder {}", root.display()))?;
        Ok(Self {
            root,
            in_library: false,
        })
    }

    fn new_in_library(library: &Path) -> Result<Self> {
        let root = skill_placement::staged_sibling(library);
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // AGY-1: mute watcher BEFORE creating the staged sibling in skills_dir().
        file_watcher::mute_self_writes(&root);
        create_owner_only_dir(&root)
            .with_context(|| format!("failed to create staging folder {}", root.display()))?;
        Ok(Self {
            root,
            in_library: true,
        })
    }

    fn contents(&self) -> PathBuf {
        self.root.join("skill")
    }
}

impl Drop for StagedRevert {
    fn drop(&mut self) {
        if self.root.symlink_metadata().is_ok() {
            if self.in_library {
                file_watcher::mute_self_writes(&self.root);
            }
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
        if normalized
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == ".." || seg == ".git")
        {
            bail!("invalid revert path (traversal, .git, or empty segment): {raw}");
        }
        for component in Path::new(&normalized).components() {
            if !matches!(component, Component::Normal(_)) {
                bail!("invalid revert path: {raw}");
            }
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
    let record = load_record_for_skill(skill)?;
    record.with_context(|| {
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
        if let Err(err) = validate_manifest_rel_path(&rel) {
            walk_err = Some(err);
            return TreeWalkResult::Abort;
        }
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

/// Verify that the synced baseline manifest's file set and folded SHA-256
/// digests match the blobs loaded from `BaseStore` before approving any revert
/// preview or apply (M1).
fn verify_manifest_matches_base_blobs(
    skill_name: &str,
    manifest_files: &[BaselineFile],
    base_blobs: &BTreeMap<String, (Vec<u8>, bool)>,
) -> Result<()> {
    let mut manifest_map: BTreeMap<&str, &str> = BTreeMap::new();
    for entry in manifest_files {
        if manifest_map
            .insert(entry.path.as_str(), entry.sha256.as_str())
            .is_some()
        {
            bail!(
                "cannot revert {skill_name}: baseline manifest contains duplicate path {:?}",
                entry.path
            );
        }
    }

    if manifest_map.len() != base_blobs.len() {
        bail!(
            "cannot revert {skill_name}: baseline manifest ({} files) does not match local base tree ({} files)",
            manifest_map.len(),
            base_blobs.len()
        );
    }

    for (path, (bytes, _)) in base_blobs {
        let Some(&recorded_sha) = manifest_map.get(path.as_str()) else {
            bail!(
                "cannot revert {skill_name}: local base tree path {path:?} is missing from baseline manifest"
            );
        };
        let actual_sha = folded_sha256(bytes);
        if actual_sha != recorded_sha {
            bail!(
                "cannot revert {skill_name}: baseline manifest digest for {path:?} ({recorded_sha}) contradicts local base tree ({actual_sha})"
            );
        }
    }
    Ok(())
}

fn recorded_ignore_bytes(record: &BaselineRecord) -> Result<BTreeMap<String, Option<Vec<u8>>>> {
    let mut out = BTreeMap::new();
    for file in record.gitignores.as_deref().unwrap_or_default() {
        validate_ignore_rel_path(&file.path)?;
        out.insert(
            file.path.clone(),
            file.text.as_ref().map(|t| t.as_bytes().to_vec()),
        );
    }
    Ok(out)
}

fn read_current_tracked_files(library: &Path) -> Result<BTreeMap<String, CurrentFile>> {
    let mut files = BTreeMap::new();
    for entry in content_hash::list_content_files_strict(library)? {
        let bytes = std::fs::read(&entry.path)
            .with_context(|| format!("failed to read {}", entry.path.display()))?;
        let unix_mode = file_unix_mode(&entry.path);
        let executable = entry.is_executable();
        files.insert(
            entry.relative_path,
            CurrentFile {
                bytes,
                executable,
                unix_mode,
            },
        );
    }
    for ignore in ignore_files_of(library)? {
        let path = library.join(&ignore.path);
        let bytes =
            std::fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
        let unix_mode = file_unix_mode(&path);
        files.insert(
            ignore.path,
            CurrentFile {
                bytes,
                executable: unix_mode.is_some_and(|m| (m & 0o111) != 0),
                unix_mode,
            },
        );
    }
    Ok(files)
}

#[cfg(unix)]
fn file_unix_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn file_unix_mode(_path: &Path) -> Option<u32> {
    None
}

/// Read-only probe of whether `dir`'s volume resolves filenames case-insensitively
/// (CODEX-4, AGY-1: zero writes inside `central_repo::skills_dir()`).
fn dir_is_case_insensitive(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return cfg!(any(target_os = "windows", target_os = "macos"));
    };
    let names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let exact: HashSet<&str> = names.iter().map(String::as_str).collect();

    for name in &names {
        if let Some(flipped) = find_unlisted_case_variant(name, &exact) {
            return std::fs::symlink_metadata(dir.join(flipped)).is_ok();
        }
    }
    cfg!(any(target_os = "windows", target_os = "macos"))
}

fn find_unlisted_case_variant(name: &str, exact: &HashSet<&str>) -> Option<String> {
    let flip_char = |c: char| -> char {
        if c.is_ascii_lowercase() {
            c.to_ascii_uppercase()
        } else if c.is_ascii_uppercase() {
            c.to_ascii_lowercase()
        } else {
            c
        }
    };
    let all_flipped: String = name.chars().map(flip_char).collect();
    if all_flipped != name && !exact.contains(all_flipped.as_str()) {
        return Some(all_flipped);
    }
    // Fall back to flipping a single ASCII letter if the fully flipped name
    // happens to coexist on a case-sensitive volume.
    for (idx, ch) in name.char_indices() {
        if ch.is_ascii_alphabetic() {
            let mut variant = String::with_capacity(name.len());
            variant.push_str(&name[..idx]);
            variant.push(flip_char(ch));
            variant.push_str(&name[idx + ch.len_utf8()..]);
            if !exact.contains(variant.as_str()) {
                return Some(variant);
            }
        }
    }
    None
}

fn case_fold_key(path: &str) -> String {
    path.nfc().collect::<String>().to_lowercase()
}

fn path_in_set(path: &str, set: &BTreeSet<String>, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return set.contains(path);
    }
    let needle = case_fold_key(path);
    set.iter().any(|candidate| case_fold_key(candidate) == needle)
}

fn lookup_matching_keys<'a>(
    keys: impl IntoIterator<Item = &'a String>,
    operand: &str,
    case_insensitive: bool,
) -> Result<Option<String>> {
    if !case_insensitive {
        return Ok(keys.into_iter().find(|k| k.as_str() == operand).cloned());
    }
    let needle = case_fold_key(operand);
    let matches: Vec<&String> = keys
        .into_iter()
        .filter(|k| case_fold_key(k) == needle)
        .collect();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches[0].clone())),
        _ => {
            let names: Vec<&str> = matches.iter().map(|s| s.as_str()).collect();
            bail!(
                "ambiguous case-insensitive path {operand:?}: matches multiple entries ({})",
                names.join(", ")
            );
        }
    }
}

fn ensure_no_baseline_case_collisions(
    base_blobs: &BTreeMap<String, (Vec<u8>, bool)>,
    base_ignores: &BTreeMap<String, Option<Vec<u8>>>,
) -> Result<()> {
    let mut seen: HashMap<String, &str> = HashMap::new();
    for path in base_blobs.keys().chain(base_ignores.keys()) {
        let folded = case_fold_key(path);
        if let Some(existing) = seen.insert(folded, path.as_str()) {
            bail!(
                "baseline contains case-colliding paths on this case-insensitive volume: {existing:?} and {path:?}"
            );
        }
    }
    Ok(())
}

/// Resolve every `--file` operand to its canonical baseline/disk identity using
/// the volume's actual case-comparison rules (CODEX-4), rejecting non-regular
/// targets and symlinked intermediate ancestors (CODEX-3).
#[allow(clippy::too_many_arguments)]
fn resolve_partial_actions(
    skill: &SkillRecord,
    library: &Path,
    requested: &BTreeSet<String>,
    record: &BaselineRecord,
    base_blobs: &BTreeMap<String, (Vec<u8>, bool)>,
    base_ignores: &BTreeMap<String, Option<Vec<u8>>>,
    current_files: &BTreeMap<String, CurrentFile>,
    case_insensitive: bool,
) -> Result<Vec<SelectedAction>> {
    if case_insensitive {
        ensure_no_baseline_case_collisions(base_blobs, base_ignores)?;
    }

    // Walk all on-disk entries (exact OS spelling) to also find ignored/untracked
    // regular files and catch non-regular entries cleanly.
    let disk_entries = enumerate_on_disk_entries(library)?;
    let mut actions = Vec::new();
    let mut seen_targets = BTreeSet::new();

    for operand in requested {
        let base_blob_match =
            lookup_matching_keys(base_blobs.keys(), operand, case_insensitive)?;
        let base_ignore_match =
            lookup_matching_keys(base_ignores.keys(), operand, case_insensitive)?;
        if base_blob_match.is_some() && base_ignore_match.is_some() {
            bail!("ambiguous path {operand:?}: present in both baseline content and gitignores");
        }
        let disk_match =
            lookup_matching_keys(disk_entries.keys(), operand, case_insensitive)?;

        if let Some(base_path) = base_ignore_match {
            if record.gitignores.is_none() {
                bail!(
                    "cannot revert {operand}: this baseline of {} did not record .gitignore files",
                    skill.name
                );
            }
            let canonical_key = if case_insensitive {
                case_fold_key(&base_path)
            } else {
                base_path.clone()
            };
            if !seen_targets.insert(canonical_key) {
                continue;
            }
            ensure_writable_selected_target(library, &base_path, disk_match.as_deref(), &disk_entries)?;
            let bytes = base_ignores
                .get(&base_path)
                .and_then(|v| v.as_ref())
                .with_context(|| format!("cannot revert non-UTF-8 baseline .gitignore: {base_path}"))?
                .clone();
            let current = disk_match
                .as_deref()
                .and_then(|p| current_files.get(p).map(|f| (p, f.bytes.as_slice(), f.executable)));
            let kind = classify_restore_action(&base_path, &bytes, false, current, false);
            actions.push(SelectedAction::Write {
                base_path,
                disk_path: disk_match,
                bytes,
                executable: false,
                kind,
            });
            continue;
        }

        if let Some(base_path) = base_blob_match {
            let canonical_key = if case_insensitive {
                case_fold_key(&base_path)
            } else {
                base_path.clone()
            };
            if !seen_targets.insert(canonical_key) {
                continue;
            }
            ensure_writable_selected_target(library, &base_path, disk_match.as_deref(), &disk_entries)?;
            let (bytes, executable) = base_blobs
                .get(&base_path)
                .expect("matched baseline blob must exist");
            let current = disk_match
                .as_deref()
                .and_then(|p| current_files.get(p).map(|f| (p, f.bytes.as_slice(), f.executable)));
            let kind = classify_restore_action(
                &base_path,
                bytes,
                *executable,
                current,
                cfg!(unix),
            );
            actions.push(SelectedAction::Write {
                base_path,
                disk_path: disk_match,
                bytes: bytes.clone(),
                executable: *executable,
                kind,
            });
            continue;
        }

        // Not in baseline: only valid if it exists on disk as a regular file.
        if is_ignore_path(operand) && record.gitignores.is_none() {
            bail!(
                "cannot revert {operand}: this baseline of {} did not record .gitignore files",
                skill.name
            );
        }
        let Some(disk_path) = disk_match else {
            bail!(
                "unknown path for {}: {operand} is not present in the baseline or current skill directory",
                skill.name
            );
        };
        if is_ignore_path(&disk_path) && record.gitignores.is_none() {
            bail!(
                "cannot revert {disk_path}: this baseline of {} did not record .gitignore files",
                skill.name
            );
        }
        let kind = disk_entries.get(&disk_path).copied().unwrap_or(DiskEntryKind::Other);
        if kind != DiskEntryKind::RegularFile {
            bail!(
                "cannot revert {disk_path}: selected path is not a regular file (leave symlinks and directories untouched or remove them manually)"
            );
        }
        let canonical_key = if case_insensitive {
            case_fold_key(&disk_path)
        } else {
            disk_path.clone()
        };
        if !seen_targets.insert(canonical_key) {
            continue;
        }
        actions.push(SelectedAction::Delete { disk_path });
    }

    Ok(actions)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskEntryKind {
    RegularFile,
    Dir,
    Symlink,
    Other,
}

fn enumerate_on_disk_entries(library: &Path) -> Result<BTreeMap<String, DiskEntryKind>> {
    let mut entries = BTreeMap::new();
    let walk = WalkDir::new(library)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !(entry.file_type().is_dir() && entry.file_name() == ".git"));
    for entry in walk {
        let entry = entry.with_context(|| format!("failed to walk {}", library.display()))?;
        let rel = slash_path(entry.path().strip_prefix(library).unwrap_or(entry.path()));
        let ft = entry.file_type();
        let kind = if ft.is_symlink() {
            DiskEntryKind::Symlink
        } else if ft.is_dir() {
            DiskEntryKind::Dir
        } else if ft.is_file() {
            DiskEntryKind::RegularFile
        } else {
            DiskEntryKind::Other
        };
        entries.insert(rel, kind);
    }
    Ok(entries)
}

fn ensure_writable_selected_target(
    library: &Path,
    base_path: &str,
    disk_path: Option<&str>,
    disk_entries: &BTreeMap<String, DiskEntryKind>,
) -> Result<()> {
    if let Some(existing) = disk_path {
        if let Some(kind) = disk_entries.get(existing) {
            if *kind != DiskEntryKind::RegularFile {
                bail!(
                    "cannot revert {base_path}: existing path {existing} is not a regular file"
                );
            }
        }
    }
    ensure_no_symlink_ancestors(library, base_path)
}

fn ensure_no_symlink_ancestors(root: &Path, rel: &str) -> Result<()> {
    let mut cursor = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for seg in &parts[..parts.len().saturating_sub(1)] {
        cursor.push(seg);
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!(
                    "refusing to write {rel}: parent directory {} is a symlink",
                    cursor.display()
                );
            }
            Ok(meta) if !meta.file_type().is_dir() => {
                bail!(
                    "refusing to write {rel}: parent {} is not a directory",
                    cursor.display()
                );
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

// ── concurrent-edit snapshots (CODEX-9) ──

#[derive(Debug, Clone, PartialEq, Eq)]
struct SelectedPathSnapshot {
    check_path: String,
    exists: bool,
    is_regular_file: bool,
    raw_sha256: Option<String>,
    unix_mode: Option<u32>,
}

fn capture_one_selected_snapshot(library: &Path, rel: &str) -> Result<SelectedPathSnapshot> {
    let full = library.join(rel);
    match std::fs::symlink_metadata(&full) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(SelectedPathSnapshot {
            check_path: rel.to_string(),
            exists: false,
            is_regular_file: false,
            raw_sha256: None,
            unix_mode: None,
        }),
        Err(err) => Err(err).with_context(|| format!("failed to inspect {}", full.display())),
        Ok(meta) => {
            let is_regular_file = meta.file_type().is_file();
            let raw_sha256 = if is_regular_file {
                let bytes = std::fs::read(&full)
                    .with_context(|| format!("failed to read {}", full.display()))?;
                Some(hex::encode(Sha256::digest(&bytes)))
            } else {
                None
            };
            let unix_mode = file_unix_mode(&full);
            Ok(SelectedPathSnapshot {
                check_path: rel.to_string(),
                exists: true,
                is_regular_file,
                raw_sha256,
                unix_mode,
            })
        }
    }
}

fn capture_selected_snapshots(
    library: &Path,
    actions: &[SelectedAction],
) -> Result<Vec<SelectedPathSnapshot>> {
    let mut paths = BTreeSet::new();
    for action in actions {
        match action {
            SelectedAction::Write {
                base_path,
                disk_path,
                ..
            } => {
                paths.insert(base_path.clone());
                if let Some(old) = disk_path {
                    paths.insert(old.clone());
                }
            }
            SelectedAction::Delete { disk_path } => {
                paths.insert(disk_path.clone());
            }
        }
    }
    paths
        .iter()
        .map(|rel| capture_one_selected_snapshot(library, rel))
        .collect()
}

fn verify_selected_snapshots_unchanged(
    library: &Path,
    expected: &[SelectedPathSnapshot],
) -> Result<()> {
    for snap in expected {
        let now = capture_one_selected_snapshot(library, &snap.check_path)?;
        if now != *snap {
            bail!(
                "Revert stopped: {} changed externally while staging the revert; retry after external edits finish",
                snap.check_path
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InventoryEntry {
    File { raw_sha256: String, unix_mode: Option<u32> },
    Dir { unix_mode: Option<u32> },
    Symlink { target: PathBuf },
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FullInventory {
    entries: BTreeMap<String, InventoryEntry>,
}

impl FullInventory {
    fn capture(root: &Path) -> Result<Self> {
        let mut entries = BTreeMap::new();
        for entry in WalkDir::new(root).min_depth(1).follow_links(false) {
            let entry = entry.with_context(|| format!("failed to walk {}", root.display()))?;
            let rel = slash_path(entry.path().strip_prefix(root).unwrap_or(entry.path()));
            let ft = entry.file_type();
            let item = if ft.is_symlink() {
                let target = std::fs::read_link(entry.path())
                    .with_context(|| format!("failed to read link {}", entry.path().display()))?;
                InventoryEntry::Symlink { target }
            } else if ft.is_dir() {
                InventoryEntry::Dir {
                    unix_mode: file_unix_mode(entry.path()),
                }
            } else if ft.is_file() {
                let bytes = std::fs::read(entry.path())
                    .with_context(|| format!("failed to read {}", entry.path().display()))?;
                InventoryEntry::File {
                    raw_sha256: hex::encode(Sha256::digest(&bytes)),
                    unix_mode: file_unix_mode(entry.path()),
                }
            } else {
                InventoryEntry::Other
            };
            entries.insert(rel, item);
        }
        Ok(Self { entries })
    }
}

/// Full revert preflight (CODEX-3): refuse before touching the skill directory
/// when it contains unrepresented non-regular entries (symlinks, special files)
/// or nested `.git` metadata that baselines cannot represent or classify.
fn preflight_full_revert_unrepresented(inventory: &FullInventory) -> Result<()> {
    let mut unrepresented = Vec::new();
    for (rel, item) in &inventory.entries {
        let is_git_meta = rel == ".git"
            || rel.ends_with("/.git")
            || rel.starts_with(".git/")
            || rel.contains("/.git/");
        if is_git_meta {
            // Report the top-level `.git` entry rather than every object inside it.
            if rel == ".git" || rel.ends_with("/.git") {
                unrepresented.push(rel.clone());
            }
            continue;
        }
        if matches!(item, InventoryEntry::Symlink { .. } | InventoryEntry::Other) {
            unrepresented.push(rel.clone());
        }
    }
    if !unrepresented.is_empty() {
        unrepresented.sort();
        unrepresented.dedup();
        bail!(
            "Revert stopped: full revert cannot safely replace or classify unrepresented entries ({}) — move them out of the skill folder or use --file <path> to revert specific files",
            unrepresented.join(", ")
        );
    }
    Ok(())
}

/// Atomic full-directory swap that checks the displaced backup against the
/// pre-stage `FullInventory` BEFORE publishing `staged` and BEFORE deleting
/// `backup` (CODEX-9). If an external writer modified `library` during staging,
/// rolls `backup` back to `library` cleanly and refuses the swap.
fn swap_skill_directory_checking_concurrent_writes(
    staged: &Path,
    library: &Path,
    pre_inventory: &FullInventory,
) -> Result<()> {
    let backup = library.with_file_name(format!(
        ".{}.backup-{}",
        library
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "skill".to_string()),
        uuid::Uuid::new_v4()
    ));

    // Preserve root directory mode on Unix.
    #[cfg(unix)]
    if let Ok(meta) = std::fs::symlink_metadata(library) {
        if meta.is_dir() {
            std::fs::set_permissions(staged, meta.permissions())?;
        }
    }

    file_watcher::mute_self_writes(&backup);
    std::fs::rename(library, &backup)
        .with_context(|| format!("failed to move {} to backup", library.display()))?;

    // Inspect the now-detached backup directory to catch any late external edit
    // that landed between staging and the rename above.
    let backup_matches = FullInventory::capture(&backup)
        .map(|actual| actual == *pre_inventory)
        .unwrap_or(false);
    if !backup_matches {
        if let Err(rollback_err) = std::fs::rename(&backup, library) {
            log::error!(
                "concurrent revert rollback failed (original kept at {}): {rollback_err}",
                backup.display()
            );
        }
        bail!(
            "Revert stopped: the skill directory changed externally while staging the revert; retry after external edits finish"
        );
    }

    if let Err(err) = std::fs::rename(staged, library) {
        if backup.exists() {
            let _ = std::fs::rename(&backup, library);
        }
        return Err(err).with_context(|| format!("failed to place reverted {}", library.display()));
    }

    if let Err(err) = std::fs::remove_dir_all(&backup) {
        log::warn!(
            "reverted {} but could not remove backup {}: {err}",
            library.display(),
            backup.display()
        );
    }
    Ok(())
}

// ── surgical in-place partial apply ──

fn apply_partial_actions_in_place(
    library: &Path,
    actions: &[SelectedAction],
    current_files: &BTreeMap<String, CurrentFile>,
    case_insensitive: bool,
) -> Result<()> {
    for action in actions {
        match action {
            SelectedAction::Write {
                base_path,
                disk_path,
                bytes,
                executable,
                kind,
            } => {
                if *kind == RestoreKind::Unchanged {
                    continue;
                }
                ensure_no_symlink_ancestors(library, base_path)?;
                let existing_mode = disk_path
                    .as_deref()
                    .and_then(|p| current_files.get(p))
                    .and_then(|f| f.unix_mode);
                write_in_place_atomic(
                    library,
                    base_path,
                    disk_path.as_deref(),
                    bytes,
                    *executable,
                    existing_mode,
                    case_insensitive,
                )?;
            }
            SelectedAction::Delete { disk_path } => {
                let target = confined_dest(library, disk_path)?;
                let meta = std::fs::symlink_metadata(&target)
                    .with_context(|| format!("failed to inspect {}", target.display()))?;
                if !meta.file_type().is_file() {
                    bail!("refusing to delete non-regular entry {}", target.display());
                }
                std::fs::remove_file(&target)
                    .with_context(|| format!("failed to remove {}", target.display()))?;
                prune_empty_parents(&target, library);
            }
        }
    }
    Ok(())
}

fn write_in_place_atomic(
    library: &Path,
    base_path: &str,
    disk_path: Option<&str>,
    bytes: &[u8],
    executable: bool,
    existing_mode: Option<u32>,
    case_insensitive: bool,
) -> Result<()> {
    // Handle case-only parent directory spelling differences first (e.g. `refs/a.md` -> `Refs/a.md`).
    if case_insensitive {
        if let Some(old) = disk_path {
            if old != base_path {
                rename_case_only_parent_dirs(library, old, base_path)?;
            }
        }
    }

    let dest = confined_dest(library, base_path)?;
    let parent = dest
        .parent()
        .context("destination file has no parent directory")?;
    std::fs::create_dir_all(parent)?;

    let tmp = parent.join(format!(".sm-revert-{}.tmp", uuid::Uuid::new_v4()));
    let write_res = (|| -> Result<()> {
        {
            let mut file = std::fs::File::create(&tmp)
                .with_context(|| format!("failed to create {}", tmp.display()))?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        apply_file_executable_bit(&tmp, executable, existing_mode)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    let needs_case_leaf_rename = case_insensitive
        && disk_path.is_some_and(|old| {
            let old_leaf = old.rsplit('/').next().unwrap_or(old);
            let new_leaf = base_path.rsplit('/').next().unwrap_or(base_path);
            old_leaf != new_leaf && case_fold_key(old_leaf) == case_fold_key(new_leaf)
        });

    if needs_case_leaf_rename {
        // Explicit two-step case rename so Windows/macOS directory enumeration
        // reports the exact baseline spelling (CODEX-4).
        let old_leaf = disk_path
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap_or(base_path);
        let old_path = parent.join(old_leaf);
        let case_backup = parent.join(format!(".sm-case-{}.tmp", uuid::Uuid::new_v4()));
        std::fs::rename(&old_path, &case_backup)
            .with_context(|| format!("failed to rename {} for case change", old_path.display()))?;
        if let Err(err) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::rename(&case_backup, &old_path);
            let _ = std::fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("failed to place {}", dest.display()));
        }
        let _ = std::fs::remove_file(&case_backup);
    } else if let Err(err) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("failed to replace {}", dest.display()));
    }

    Ok(())
}

fn rename_case_only_parent_dirs(library: &Path, old_rel: &str, new_rel: &str) -> Result<()> {
    let old_parts: Vec<&str> = old_rel.split('/').collect();
    let new_parts: Vec<&str> = new_rel.split('/').collect();
    if old_parts.len() != new_parts.len() {
        return Ok(());
    }
    let mut cursor = library.to_path_buf();
    for (&old_seg, &new_seg) in old_parts[..old_parts.len().saturating_sub(1)]
        .iter()
        .zip(new_parts[..new_parts.len().saturating_sub(1)].iter())
    {
        if old_seg != new_seg && case_fold_key(old_seg) == case_fold_key(new_seg) {
            let from = cursor.join(old_seg);
            let mid = cursor.join(format!(".sm-case-dir-{}", uuid::Uuid::new_v4()));
            let to = cursor.join(new_seg);
            if from.symlink_metadata().is_ok() {
                std::fs::rename(&from, &mid)?;
                if let Err(err) = std::fs::rename(&mid, &to) {
                    let _ = std::fs::rename(&mid, &from);
                    return Err(err.into());
                }
            }
        }
        cursor.push(new_seg);
    }
    Ok(())
}

// ── full revert staging ──

#[allow(clippy::too_many_arguments)]
fn stage_full_revert(
    library: &Path,
    staged: &Path,
    record: &BaselineRecord,
    base_blobs: &BTreeMap<String, (Vec<u8>, bool)>,
    base_ignores: &BTreeMap<String, Option<Vec<u8>>>,
    current_files: &BTreeMap<String, CurrentFile>,
    preserved_local_only: &BTreeSet<String>,
    case_insensitive: bool,
) -> Result<RevertPlan> {
    let mut restored_files = Vec::new();
    let mut added_files = Vec::new();
    let mut deleted_files = Vec::new();
    let mut kept_local_only = Vec::new();
    let mut matched_current_paths = BTreeSet::new();

    for (path, (bytes, executable)) in base_blobs {
        let disk_match = lookup_matching_keys(current_files.keys(), path, case_insensitive)?;
        let existing_mode = disk_match
            .as_deref()
            .and_then(|p| current_files.get(p))
            .and_then(|f| f.unix_mode);
        write_staged_file(staged, path, bytes, *executable, existing_mode)?;
        let current = disk_match
            .as_deref()
            .and_then(|p| current_files.get(p).map(|f| (p, f.bytes.as_slice(), f.executable)));
        let kind = classify_restore_action(path, bytes, *executable, current, cfg!(unix));
        if let Some(matched) = disk_match {
            matched_current_paths.insert(matched);
        }
        match kind {
            RestoreKind::Add => added_files.push(path.clone()),
            RestoreKind::Restore => restored_files.push(path.clone()),
            RestoreKind::Unchanged => {}
        }
    }

    if record.gitignores.is_some() {
        for (path, maybe_bytes) in base_ignores {
            let bytes = maybe_bytes
                .as_ref()
                .with_context(|| format!("cannot revert non-UTF-8 baseline .gitignore: {path}"))?;
            let disk_match = lookup_matching_keys(current_files.keys(), path, case_insensitive)?;
            let existing_mode = disk_match
                .as_deref()
                .and_then(|p| current_files.get(p))
                .and_then(|f| f.unix_mode);
            write_staged_file(staged, path, bytes, false, existing_mode)?;
            let current = disk_match
                .as_deref()
                .and_then(|p| current_files.get(p).map(|f| (p, f.bytes.as_slice(), f.executable)));
            let kind = classify_restore_action(path, bytes, false, current, false);
            if let Some(matched) = disk_match {
                matched_current_paths.insert(matched);
            }
            match kind {
                RestoreKind::Add => added_files.push(path.clone()),
                RestoreKind::Restore => restored_files.push(path.clone()),
                RestoreKind::Unchanged => {}
            }
        }
    } else {
        // Legacy baseline did not record `.gitignore` files: preserve existing ones.
        for ignore in ignore_files_of(library)? {
            let src = library.join(&ignore.path);
            let bytes = std::fs::read(&src)?;
            write_staged_file(staged, &ignore.path, &bytes, false, file_unix_mode(&src))?;
            matched_current_paths.insert(ignore.path);
        }
    }

    // Carry over ignored local-only files that do not collide with any baseline
    // file path; colliding paths stay at baseline bytes so the exposure guard
    // catches and refuses clobbering them.
    for rel in preserved_local_only {
        if lookup_matching_keys(base_blobs.keys(), rel, case_insensitive)?.is_some() {
            continue;
        }
        let src = library.join(rel);
        if src.symlink_metadata().is_ok_and(|m| m.file_type().is_file()) {
            let dest = confined_dest(staged, rel)?;
            copy_single_file(&src, &dest)?;
            kept_local_only.push(rel.clone());
            matched_current_paths.insert(rel.clone());
        }
    }

    // Preserve existing child directory modes on Unix for directories present
    // in both `library` and `staged` (CODEX-21).
    #[cfg(unix)]
    preserve_shared_dir_modes(library, staged)?;

    for path in current_files.keys() {
        if matched_current_paths.contains(path) {
            continue;
        }
        deleted_files.push(path.clone());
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

#[cfg(unix)]
fn preserve_shared_dir_modes(library: &Path, staged: &Path) -> Result<()> {
    for entry in WalkDir::new(staged).min_depth(1).follow_links(false) {
        let entry = entry?;
        if !entry.file_type().is_dir() {
            continue;
        }
        let rel = entry.path().strip_prefix(staged).unwrap_or(entry.path());
        let src = library.join(rel);
        if let Ok(meta) = std::fs::symlink_metadata(&src) {
            if meta.file_type().is_dir() {
                std::fs::set_permissions(entry.path(), meta.permissions())?;
            }
        }
    }
    Ok(())
}

fn is_ignore_path(path: &str) -> bool {
    path == GITIGNORE || path.ends_with(&format!("/{GITIGNORE}"))
}

/// Validate `rel` and ensure the joined destination remains strictly confined
/// inside `root` (CODEX-2).
fn confined_dest(root: &Path, rel: &str) -> Result<PathBuf> {
    validate_manifest_rel_path(rel)?;
    let dest = root.join(rel);
    if !dest.starts_with(root) || dest == root {
        bail!("destination path escapes root: {rel:?}");
    }
    ensure_no_symlink_ancestors(root, rel)?;
    Ok(dest)
}

fn write_staged_file(
    staged: &Path,
    rel: &str,
    bytes: &[u8],
    executable: bool,
    existing_mode: Option<u32>,
) -> Result<()> {
    let dest = confined_dest(staged, rel)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&dest, bytes).with_context(|| format!("failed to write {}", dest.display()))?;
    apply_file_executable_bit(&dest, executable, existing_mode)?;
    Ok(())
}

#[cfg(unix)]
fn apply_file_executable_bit(
    dest: &Path,
    executable: bool,
    existing_mode: Option<u32>,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let target_mode = match existing_mode {
        Some(mode) => {
            let perms = mode & 0o777;
            if executable {
                // Grant execute bits only where read bits exist (preserves 0600 -> 0700).
                let exec_mask = (perms & 0o444) >> 2;
                perms | exec_mask | 0o100
            } else {
                perms & !0o111
            }
        }
        None => {
            if executable {
                0o755
            } else {
                0o644
            }
        }
    };
    std::fs::set_permissions(dest, std::fs::Permissions::from_mode(target_mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn apply_file_executable_bit(
    _dest: &Path,
    _executable: bool,
    _existing_mode: Option<u32>,
) -> Result<()> {
    Ok(())
}

fn remove_staged_file(staged: &Path, rel: &str) -> Result<()> {
    let dest = confined_dest(staged, rel)?;
    if dest.symlink_metadata().is_ok_and(|m| m.file_type().is_file()) {
        std::fs::remove_file(&dest)
            .with_context(|| format!("failed to remove {}", dest.display()))?;
        prune_empty_parents(&dest, staged);
    }
    Ok(())
}

fn prune_empty_parents(removed_file: &Path, stop_root: &Path) {
    let mut cursor = removed_file.parent();
    while let Some(dir) = cursor {
        if dir == stop_root {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        cursor = dir.parent();
    }
}

/// Copy only regular files (excluding `.git`) into a scratch directory used
/// exclusively for exposure-guard evaluation and post-revert hash preview.
fn copy_regular_files_for_exposure(src_root: &Path, dst_root: &Path) -> Result<()> {
    let walk = WalkDir::new(src_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !(entry.file_type().is_dir() && entry.file_name() == ".git"));
    for entry in walk {
        let entry = entry.with_context(|| format!("failed to walk {}", src_root.display()))?;
        if entry.depth() == 0 {
            continue;
        }
        if entry.file_type().is_file() {
            let rel = entry.path().strip_prefix(src_root).unwrap_or(entry.path());
            let dest = dst_root.join(rel);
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

fn refresh_skill_content_hash(
    store: &SkillStore,
    skill: &SkillRecord,
    live_hash: &str,
) -> Result<()> {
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
    let walk = WalkDir::new(library)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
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
type BeforePublishHook = Box<dyn FnOnce(&Path) + Send>;

#[cfg(test)]
static REVERT_BEFORE_PUBLISH_HOOK: std::sync::Mutex<Option<BeforePublishHook>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_before_publish_hook(hook: Option<BeforePublishHook>) {
    *REVERT_BEFORE_PUBLISH_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = hook;
}

#[cfg(test)]
fn invoke_before_publish_hook(library: &Path) {
    let hook = REVERT_BEFORE_PUBLISH_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(hook) = hook {
        hook(library);
    }
}

#[cfg(test)]
mod tests;
