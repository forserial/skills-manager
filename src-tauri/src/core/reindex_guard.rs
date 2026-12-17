//! Keep the database in step with the library on disk (sm-69q.18, sm-69q.22).
//!
//! The metadata rewrite (`sync_metadata::write_all_from_db_unlocked`) deletes
//! every record file the database does not know, and the auto-backup commits
//! that and sync spreads it. So whenever the disk changes, the database must
//! be reindexed before anything writes the metadata again. This module holds
//! the pieces that make that hold:
//!
//! - The CLI's `git pull`, `git restore` and `git clone` change the disk and
//!   reindex under one repo lock ([`pull_and_reindex`], [`restore_and_reindex`],
//!   [`clone_and_reindex`]), as the app's own commands already do. Before, the
//!   CLI pull reindexed under a second lock, and restore and clone did not
//!   reindex at all, so the running app's next write deleted the records of
//!   the skills they brought in.
//! - The reindex writes the database in one transaction ([`ReindexTransaction`]),
//!   so a reindex that fails leaves the database as it was, not half-updated.
//! - A failed reindex still leaves the database behind the disk. It is recorded
//!   in a marker beside the database ([`record_reindex_outcome`]), and while the
//!   marker is there the metadata rewrite writes records but deletes none
//!   ([`deletions_allowed`]). The next reindex that succeeds removes it. A
//!   start that puts its reindex off while the old library is being taken in
//!   leaves a marker of its own ([`record_reindex_deferred`]) (sm-2eo.7), and
//!   while the reindex is put off the rewrite replaces no record either: one
//!   may hold an edit not read yet ([`is_reindex_deferred`]) (sm-2eo.7 R8). A
//!   deliberate delete is therefore only deferred, never lost: its record file
//!   goes on the first rewrite after a good reindex, and on other devices the
//!   reindex drops a record whose folder is gone.
//! - The reindex no longer drops a record just because `is_dir()` is false:
//!   a dangling link (a drive not mounted yet) keeps its record, and a folder
//!   whose name differs from the record only by case is found on a
//!   case-sensitive device ([`locate_skill_dir`]).
//!
//! Not covered: a `git pull` or checkout run by hand in the library, or a
//! folder-sync tool, changes the disk without telling the app; the next write
//! can still drop records then. The CLI's next start (it reindexes first) or
//! the app's next start heals the database only if no write ran in between.
//! `skills orphans` (sm-69q.16) recovers folders that lost their record.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::central_repo;
use super::git_backup;
use super::merge;
use super::repo_lock::RepoLock;
use super::skill_store::{SkillRecord, SkillStore};
use super::sync_metadata::{self, SkillMetaFile};

// ── CLI git operations: change the disk and reindex under one lock ──

fn reconcile(store: &SkillStore) -> Result<()> {
    crate::commands::git_backup::reconcile_skills_index_unlocked(store)
}

/// CLI `git pull`: the merge and the reindex under the one lock, as the app's
/// `git_backup_pull` does, ending the audit holds of what it changed. Each
/// of these refuses before it changes the library while the old library is
/// still being taken in, as the reindex after it would (sm-2eo.7 R10).
pub fn pull_and_reindex(
    store: &SkillStore,
    skills_dir: &Path,
    device_name: &str,
) -> Result<merge::MergeSummary> {
    let _lock = RepoLock::acquire_foreground("git pull")?;
    ensure_old_library_in()?;
    let _ = git_backup::configure_device_identity(skills_dir, device_name);
    crate::commands::git_backup::pull_and_reconcile_unlocked(store, skills_dir)
}

/// CLI `git restore`: as the app's `git_backup_restore_version`. Returns the
/// safety-point tag.
pub fn restore_and_reindex(store: &SkillStore, skills_dir: &Path, tag: &str) -> Result<String> {
    let _lock = RepoLock::acquire_foreground("git restore snapshot")?;
    ensure_old_library_in()?;
    // The safety-point and restore commits are made by this device (24f74cd).
    crate::commands::git_backup::apply_device_identity(store, skills_dir);
    let safety_tag = git_backup::restore_snapshot_version_unlocked(skills_dir, tag)?;
    reconcile(store)?;
    Ok(safety_tag)
}

/// CLI `git clone`: as the app's `git_backup_clone`. `strict` refuses a
/// populated target that is not a repository (`git_backup::clone_into_strict`).
/// Its credential handling is the caller's (`commands::git_backup::clone_backup`).
pub fn clone_and_reindex(store: &SkillStore, skills_dir: &Path, url: &str, strict: bool) -> Result<()> {
    let _lock = RepoLock::acquire_foreground("git clone")?;
    ensure_old_library_in()?;
    if strict {
        git_backup::ensure_clean_clone_target(skills_dir)?;
    }
    git_backup::clone_into_unlocked(skills_dir, url, &[])?;
    // Later commits in the clone are made by this device (24f74cd).
    crate::commands::git_backup::apply_device_identity(store, skills_dir);
    reconcile(store)
}

// ── a failed reindex: defer deletions until one succeeds ──

/// Beside the database, never inside the library: it describes this device's
/// database, so it must not be backed up or synced.
const MARKER: &str = ".skills-manager.reindex-failed";

/// Beside the database too: a start put its reindex off, and no reindex has
/// read the metadata since.
const DEFERRED_MARKER: &str = ".skills-manager.reindex-deferred";

fn marker_path() -> PathBuf {
    central_repo::base_dir().join(MARKER)
}

fn deferred_marker_path() -> PathBuf {
    central_repo::base_dir().join(DEFERRED_MARKER)
}

/// Called with every reindex result. One that succeeds has read the
/// metadata, and settled the owner's edits kept while it was put off that it
/// read (sm-2eo.7 R10): its markers go. Edits it did not read stay, and are
/// kept with until a reindex reads them (R11).
pub(crate) fn record_reindex_outcome(result: &Result<()>) {
    let path = marker_path();
    match result {
        Ok(()) => {
            for path in [path, deferred_marker_path()] {
                if path.exists() {
                    if let Err(err) = std::fs::remove_file(&path) {
                        log::warn!("reindex succeeded but {} stays: {err}", path.display());
                    }
                }
            }
        }
        Err(err) => {
            let note = format!(
                "The last reindex failed, so the database may not match the library on disk.\n\
                 Metadata rewrites keep record files until a reindex succeeds.\n\
                 at: {}\nerror: {err:#}\n",
                chrono::Utc::now().to_rfc3339()
            );
            if let Err(write_err) = std::fs::write(&path, note) {
                log::error!(
                    "reindex failed and {} cannot be written ({write_err}); \
                     the next metadata rewrite may delete records: {err:#}",
                    path.display()
                );
            }
        }
    }
}

/// Called when a start puts off its reindex: until a reindex succeeds, what
/// the database does not know may be what it has not read yet.
pub(crate) fn record_reindex_deferred(reason: &str) {
    let path = deferred_marker_path();
    let note = format!(
        "The reindex was put off, so the database may not match the library on disk.\n\
         Metadata rewrites keep record files until a reindex succeeds.\n\
         at: {}\nreason: {reason}\n",
        chrono::Utc::now().to_rfc3339()
    );
    if let Err(err) = std::fs::write(&path, note) {
        log::error!(
            "reindex put off and {} cannot be written ({err}); the next metadata rewrite \
             keeps record files only while the old library is still being taken in",
            path.display()
        );
    }
}

/// An error, with the reindex put off, while the old library is still being
/// taken in: until it is all in, a folder of the skills folder may be
/// another's than a record of the same id says, and a skill taken in may
/// still wait for its record (sm-2eo.7). Every reconciliation of the
/// database with the disk enters through it: the start's reindex, and a
/// backup's pull, restore and clone (sm-2eo.7 R9), which ask it first,
/// before they change the library, so a refusal leaves it as it was (R10).
pub(crate) fn ensure_old_library_in() -> Result<()> {
    if !central_repo::legacy_adoption_unfinished() {
        return Ok(());
    }
    let reason = "not reindexed while the old library is still being taken in";
    record_reindex_deferred(reason);
    anyhow::bail!("sync metadata: {reason}")
}

/// Whether the reindex is put off: while the old library is still being
/// taken in, when a start puts it off (sm-2eo.7), and until a reindex has
/// read the metadata since one did. What a record holds then may be what the
/// database has not read yet.
pub(crate) fn is_reindex_deferred() -> bool {
    central_repo::legacy_adoption_unfinished() || deferred_marker_path().exists()
}

/// Whether the metadata rewrite may delete record files the database does not
/// know: not while the last reindex failed or was put off.
pub(crate) fn deletions_allowed() -> bool {
    if is_reindex_deferred() {
        log::warn!(
            "metadata rewrite: keeping record files the database does not know, because the \
             reindex is put off while the old library is taken in"
        );
        return false;
    }
    let path = marker_path();
    if !path.exists() {
        return true;
    }
    log::warn!(
        "metadata rewrite: keeping record files the database does not know, \
         because the last reindex failed (see {})",
        path.display()
    );
    false
}

// ── one transaction for the reindex's writes ──

const SAVEPOINT: &str = "sm_reindex";

/// The reindex's writes as one SQLite transaction: rolled back on drop unless
/// committed, so an early `?` leaves the database as it was. A savepoint, so
/// the store methods that open their own (`replace_scenarios_from_metadata`
/// and `replace_scenario_memberships_from_metadata`) nest inside it.
///
/// The transaction is on the store's one connection, which other threads share;
/// keep it short (the reindex reads and hashes every skill before it begins).
/// Audit rows logged meanwhile wait in their journal, outside it, and are
/// written once it ends, however it ends (sm-2eo.2).
pub(crate) struct ReindexTransaction<'a> {
    store: &'a SkillStore,
    open: bool,
}

impl<'a> ReindexTransaction<'a> {
    pub(crate) fn begin(store: &'a SkillStore) -> Result<Self> {
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(&format!("SAVEPOINT {SAVEPOINT}"))?;
        Ok(Self { store, open: true })
    }

    pub(crate) fn commit(mut self) -> Result<()> {
        self.store
            .conn
            .lock()
            .unwrap()
            .execute_batch(&format!("RELEASE {SAVEPOINT}"))?;
        self.open = false;
        write_waiting_audit_rows(self.store);
        Ok(())
    }
}

fn write_waiting_audit_rows(store: &SkillStore) {
    if let Err(err) = super::audit_log::flush(store) {
        log::warn!("reindex: cannot write the audit rows logged meanwhile yet: {err:#}");
    }
}

impl Drop for ReindexTransaction<'_> {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let conn = self.store.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) =
            conn.execute_batch(&format!("ROLLBACK TO {SAVEPOINT}; RELEASE {SAVEPOINT}"))
        {
            log::error!("reindex: rolling back its writes failed: {err}");
        }
        drop(conn);
        write_waiting_audit_rows(self.store);
    }
}

// ── where a record's folder is ──

pub(crate) enum SkillDir {
    /// The folder, at the record's path or at one that differs only by case.
    Found(PathBuf),
    /// A link whose target cannot be reached (a drive not mounted yet). The
    /// record is kept as it was; the link is the skill's place.
    Unreachable(PathBuf),
    /// Nothing there: the skill is gone.
    Gone,
}

/// Find the folder of the skill recorded at `rel` (a `/`-separated path
/// under `skills_root`).
pub(crate) fn locate_skill_dir(skills_root: &Path, rel: &str) -> SkillDir {
    let exact = skills_root.join(rel);
    let path = if exact.is_dir() || exists_no_follow(&exact) {
        exact
    } else {
        match case_folded(skills_root, rel) {
            Some(found) => found,
            None => return SkillDir::Gone,
        }
    };
    if path.is_dir() {
        SkillDir::Found(path)
    } else if is_dangling_link(&path) {
        SkillDir::Unreachable(path)
    } else {
        SkillDir::Gone
    }
}

fn exists_no_follow(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn is_dangling_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
        && std::fs::metadata(path).is_err()
}

/// `rel` resolved one component at a time, taking the exact name when it is
/// there and otherwise the one entry whose name folds to the same key the
/// record's `path_key` is built with. `None` when a component has no match or
/// more than one (two names that differ only by case on a case-sensitive
/// device: which one is the skill's cannot be told).
///
/// The match cannot belong to another record: `path_key`s are unique across
/// the metadata (`ensure_unique_path_keys`), and this one is the record's own.
fn case_folded(skills_root: &Path, rel: &str) -> Option<PathBuf> {
    let mut path = skills_root.to_path_buf();
    for part in rel.split('/') {
        let exact = path.join(part);
        if exists_no_follow(&exact) {
            path = exact;
            continue;
        }
        let key = sync_metadata::path_key(part);
        let mut matches = std::fs::read_dir(&path)
            .ok()?
            .flatten()
            .filter(|entry| sync_metadata::path_key(&entry.file_name().to_string_lossy()) == key);
        let found = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        path = found.path();
    }
    Some(path)
}

/// The row for a skill whose folder is a dangling link: the previous row with
/// what the record file says, or, with no previous row, what can be known
/// without reading the folder. The name the record keeps is the skill's
/// either way (9d54a1c). A record without one keeps the previous row's name
/// only while that row names this same folder (sm-1pg.3 A3); a moved skill
/// is named by its link.
pub(crate) fn unreachable_record(
    meta: &SkillMetaFile,
    link: &Path,
    previous: Option<&SkillRecord>,
    now: i64,
) -> SkillRecord {
    let link_name = || {
        link.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "unknown-skill".to_string())
    };
    let name = meta
        .installed_name()
        .map(str::to_string)
        .or_else(|| {
            previous
                .filter(|prev| {
                    sync_metadata::is_same_skill_folder(Path::new(&prev.central_path), link)
                })
                .map(|prev| prev.name.clone())
                .filter(|name| !name.trim().is_empty())
        })
        .unwrap_or_else(link_name);
    let from_meta = |base: SkillRecord| {
        let record = SkillRecord {
            name,
            source_type: meta.source.source_type.clone(),
            source_subpath: meta.source.subpath.clone(),
            source_branch: meta.source.branch.clone(),
            central_path: link.to_string_lossy().to_string(),
            enabled: meta.enabled,
            ..base
        };
        sync_metadata::with_device_source(record, meta, previous)
    };
    match previous {
        Some(prev) => from_meta(prev.clone()),
        None => from_meta(SkillRecord {
            id: meta.skill_id.clone(),
            name: String::new(),
            description: None,
            source_type: String::new(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: String::new(),
            content_hash: None,
            enabled: true,
            created_at: now,
            updated_at: now,
            status: "ok".to_string(),
            update_status: "unknown".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }),
    }
}

#[cfg(test)]
mod tests;
