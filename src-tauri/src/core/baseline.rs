//! Baselines (sm-69q.2): what upstream shipped for a git-sourced skill at the
//! revision its library copy came from.
//!
//! A baseline is a revision plus a per-file manifest of the installer's
//! staged output (never the raw checkout: the installer drops `.git` and
//! every symlink). Later children of the epic compare the library copy with
//! it to find local changes (.3), hold updates that would overwrite them
//! (.4), pin (.5) and merge (.6). This module only records and exposes it;
//! it changes no update behaviour.
//!
//! Where it lives (epic design §11, approved with the §11.3 amendments):
//! - `.skills-manager/fork-baseline.<skill_id>.json`, through
//!   [`fork_files`]: flat in the metadata root, so it syncs with the library
//!   and survives reindex, rewrite, backup and object merge.
//! - The staged tree's blobs, in an unsynced bare object store at
//!   `cache_dir()/baselines.git`, one ref per skill. That is the pristine
//!   base content for a later merge and for diffs.
//!
//! What is the truth and what is a hint (§11.3, "device-dependent fields"):
//! the per-file `sha256` values are taken with CRLF folded to LF and are the
//! truth. `tree_id` and `content_hash` are taken over raw staged bytes, which
//! vary with line-ending settings and the Unix executable bit. A
//! `content_hash` match proves "no local changes"; a mismatch proves nothing.
//! A `tree_id` missing from the local base store means "fetch the base".
//!
//! The same file records the staged tree's `.gitignore` files, which the
//! content scope leaves out (sm-21g, `ignore_files`).
//!
//! Recording never fails the operation that put content into the library:
//! the content is already there. A baseline that cannot be recorded is
//! forgotten instead, which leaves the skill "baseline unknown". That is
//! always the safe state: later children treat every file of such a skill as
//! possibly changed locally.

use anyhow::{bail, Context, Result};
use git2::{ObjectType, Oid, Repository, Sort, TreeWalkMode, TreeWalkResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use super::fork_files::{self, ForkConcern};
use super::merge::protocol::{parse_trailer_ids, TRAILER_CONFLICTS};
use super::merge::resolve::ResolveAction;
use super::merge::snapshot::METADATA_DIR;
use super::repo_lock::RepoLock;
use super::skill_store::{SkillRecord, SkillStore};
use super::{central_repo, content_hash, git_fetcher, installer};

/// How a baseline came to be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// An install, a reinstall, or a re-point with `set-source`.
    Install,
    /// An update to a new upstream revision.
    Update,
    /// A merge of local changes with upstream (child .6).
    Merge,
    /// Rebuilt after the fact from the skill's recorded source revision.
    Backfill,
    /// A local snapshot for a non-git (`local` or `import`) skill (sm-w5y.2).
    Checkpoint,
    /// An origin written by a newer build. Kept readable, never written.
    #[serde(other)]
    Other,
}

/// One file of the staged tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineFile {
    /// Relative to the skill directory, with `/` separators.
    pub path: String,
    /// SHA-256 of the content with CRLF folded to LF (text files only, see
    /// `content_hash::fold_crlf`). This is the truth about the file.
    pub sha256: String,
}

/// The record stored in `fork-baseline.<skill_id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub skill_id: String,
    /// The commit the files came from. Its own field: it does not mirror the
    /// skill's `source_revision`, which `check` moves forward (#561).
    pub revision: String,
    pub origin: Origin,
    /// Unix seconds.
    pub recorded_at: i64,
    /// Tree id of the raw staged bytes in this device's base store. A hint.
    #[serde(default)]
    pub tree_id: Option<String>,
    /// `content_hash::hash_entries` of the raw staged bytes. A hint.
    #[serde(default)]
    pub content_hash: Option<String>,
    pub files: Vec<BaselineFile>,
}

/// What `skills status --json` and `skills show` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BaselineSummary {
    pub revision: String,
    pub origin: Origin,
    pub recorded_at: i64,
    pub file_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_note: Option<String>,
}

impl Baseline {
    pub fn summary(&self) -> BaselineSummary {
        BaselineSummary {
            revision: self.revision.clone(),
            origin: self.origin,
            recorded_at: self.recorded_at,
            file_count: self.files.len(),
            checkpoint_note: None,
        }
    }
}

// ── manifest ──

/// SHA-256 of a file's content with CRLF folded to LF.
pub fn folded_sha256(content: &[u8]) -> String {
    hex::encode(Sha256::digest(content_hash::fold_crlf(content).as_ref()))
}

/// The per-file manifest of a directory, over the same content scope as the
/// library's content hash (`content_hash::list_content_files`). Enumerated
/// strictly: a directory or file that cannot be read is an error, never a
/// file missing from the manifest.
pub fn manifest_of(dir: &Path) -> Result<Vec<BaselineFile>> {
    content_hash::list_content_files_strict(dir)?
        .iter()
        .map(|entry| {
            let content = std::fs::read(&entry.path)
                .with_context(|| format!("failed to read {}", entry.path.display()))?;
            Ok(BaselineFile {
                path: entry.relative_path.clone(),
                sha256: folded_sha256(&content),
            })
        })
        .collect()
}

/// Paths that differ between a baseline manifest and a directory's manifest:
/// changed, added or removed. Sorted.
pub fn differing_paths(baseline: &[BaselineFile], current: &[BaselineFile]) -> Vec<String> {
    let base: BTreeMap<&str, &str> = baseline
        .iter()
        .map(|f| (f.path.as_str(), f.sha256.as_str()))
        .collect();
    let now: BTreeMap<&str, &str> = current
        .iter()
        .map(|f| (f.path.as_str(), f.sha256.as_str()))
        .collect();
    let mut paths: Vec<String> = base
        .keys()
        .chain(now.keys())
        .filter(|path| base.get(*path) != now.get(*path))
        .map(|path| path.to_string())
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Build a baseline from a staged directory: one read per file feeds the
/// folded manifest and the base store. The base store is best-effort; a
/// failure there leaves `tree_id` empty and is logged.
pub fn build(
    skill_id: &str,
    revision: &str,
    origin: Origin,
    staged_dir: &Path,
) -> Result<Baseline> {
    // Validates the id before anything is named after it.
    fork_files::path_for(ForkConcern::Baseline, skill_id)?;
    let entries = content_hash::list_content_files_strict(staged_dir)?;
    if entries.is_empty() {
        bail!("no content files under {}", staged_dir.display());
    }
    let mut store = match BaseStore::open() {
        Ok(store) => Some(store),
        Err(err) => {
            log::warn!("baseline store unavailable, recording {skill_id} without a tree: {err:#}");
            None
        }
    };
    let mut files = Vec::with_capacity(entries.len());
    let mut tree = TreeNode::default();
    for entry in &entries {
        let content = std::fs::read(&entry.path)
            .with_context(|| format!("failed to read {}", entry.path.display()))?;
        files.push(BaselineFile {
            path: entry.relative_path.clone(),
            sha256: folded_sha256(&content),
        });
        if let Some(base) = &store {
            match base.repo.blob(&content) {
                Ok(oid) => tree.insert(&entry.relative_path, oid, entry.is_executable()),
                Err(err) => {
                    log::warn!("baseline store write failed for {skill_id}: {err}");
                    store = None;
                }
            }
        }
    }
    let tree_id = store.and_then(|base| match base.commit_tree(skill_id, revision, &tree) {
        Ok(oid) => Some(oid.to_string()),
        Err(err) => {
            log::warn!("baseline store write failed for {skill_id}: {err:#}");
            None
        }
    });
    Ok(Baseline {
        skill_id: skill_id.to_string(),
        revision: revision.to_string(),
        origin,
        recorded_at: chrono::Utc::now().timestamp(),
        tree_id,
        content_hash: Some(content_hash::hash_entries(&entries)),
        files,
    })
}

// ── record / load / forget ──

/// [`build`] with the staged tree's `.gitignore` files (sm-21g): what a
/// baseline file holds.
fn build_record(
    skill_id: &str,
    revision: &str,
    origin: Origin,
    staged_dir: &Path,
) -> Result<BaselineRecord> {
    Ok(BaselineRecord {
        baseline: build(skill_id, revision, origin, staged_dir)?,
        gitignores: Some(ignore_files_of(staged_dir)?),
        checkpoint_note: None,
    })
}

/// Record a baseline from a staged directory. Takes the repo lock only for
/// the file write; the hashing and the base store run outside it.
pub fn record(
    skill_id: &str,
    revision: &str,
    origin: Origin,
    staged_dir: &Path,
) -> Result<Baseline> {
    let record = build_record(skill_id, revision, origin, staged_dir)?;
    fork_files::write(ForkConcern::Baseline, skill_id, &record)?;
    Ok(record.baseline)
}

/// [`record`] for callers that already hold the repo lock.
pub fn record_unlocked(
    skill_id: &str,
    revision: &str,
    origin: Origin,
    staged_dir: &Path,
) -> Result<Baseline> {
    let record = build_record(skill_id, revision, origin, staged_dir)?;
    fork_files::write_unlocked(ForkConcern::Baseline, skill_id, &record)?;
    Ok(record.baseline)
}

/// The skill's upstream baseline (`ForkConcern::Baseline`), or `None` when it
/// has none ("baseline unknown").
pub fn load(skill_id: &str) -> Result<Option<Baseline>> {
    Ok(load_upstream_record(skill_id)?.map(|record| record.baseline))
}

/// The skill's local checkpoint baseline (`ForkConcern::Checkpoint`), or `None`
/// when it has none.
pub fn load_checkpoint(skill_id: &str) -> Result<Option<Baseline>> {
    Ok(load_checkpoint_record(skill_id)?.map(|record| record.baseline))
}

/// Whether a `fork-checkpoint.<skill_id>.json` file exists on disk (even if
/// unreadable). Used to protect shared `baselines.git` refs from upstream cleanup.
pub(crate) fn has_checkpoint_file(skill_id: &str) -> bool {
    fork_files::path_for(ForkConcern::Checkpoint, skill_id)
        .is_ok_and(|path| std::fs::symlink_metadata(&path).is_ok())
}

/// For reports: the baseline's summary, `None` when absent or unreadable.
pub fn summary_for(skill_id: &str) -> Option<BaselineSummary> {
    match load_record(skill_id) {
        Ok(record) => record.map(|r| r.summary()),
        Err(err) => {
            log::warn!("unreadable baseline for {skill_id}: {err:#}");
            None
        }
    }
}

/// For reports scoped to a skill record: returns upstream baselines for
/// `git`/`skillssh` skills and `Origin::Checkpoint` baselines for
/// `local`/`import` skills. A stale upstream baseline left beside a local
/// skill (e.g. an interrupted keep-local) is ignored.
pub fn summary_for_skill(skill: &SkillRecord) -> Option<BaselineSummary> {
    match load_record_for_skill(skill) {
        Ok(record) => record.map(|r| r.summary()),
        Err(err) => {
            log::warn!("unreadable baseline for {}: {err:#}", skill.id);
            None
        }
    }
}

/// Drop a skill's baseline: its file(s) and its ref in the base store.
pub fn forget(skill_id: &str) -> Result<()> {
    let _lock = RepoLock::acquire_foreground("forget baseline")?;
    forget_unlocked(skill_id)
}

/// [`forget`] for callers that already hold the repo lock.
pub fn forget_unlocked(skill_id: &str) -> Result<()> {
    fork_files::remove_unlocked(ForkConcern::Baseline, skill_id)?;
    fork_files::remove_unlocked(ForkConcern::Checkpoint, skill_id)?;
    forget_base_content(skill_id);
    Ok(())
}

/// Drop a skill's ref in the local base store. Best-effort: the store is a
/// cache, and a missing ref only means "fetch the base".
pub fn forget_base_content(skill_id: &str) {
    if fork_files::path_for(ForkConcern::Baseline, skill_id).is_err() {
        return;
    }
    let path = base_store_path();
    if !path.join("HEAD").exists() {
        return;
    }
    if let Ok(repo) = Repository::open_bare(&path) {
        if let Ok(mut reference) = repo.find_reference(&base_ref(skill_id)) {
            let _ = reference.delete();
        }
    }
}

/// Record, or forget when recording fails. Never fails its caller.
fn record_or_forget_unlocked(skill_id: &str, revision: &str, origin: Origin, staged_dir: &Path) {
    if let Err(err) = record_unlocked(skill_id, revision, origin, staged_dir) {
        log::warn!("could not record the baseline of {skill_id}; it is now unknown: {err:#}");
        if let Err(err) = forget_unlocked(skill_id) {
            log::warn!("could not forget the stale baseline of {skill_id}: {err:#}");
        }
    }
}

// ── hooks into the commands that put upstream content into the library ──

pub(crate) fn is_git_source(source_type: &str) -> bool {
    matches!(source_type, "git" | "skillssh")
}

pub fn is_checkpoint_source(source_type: &str) -> bool {
    matches!(source_type, "local" | "import")
}

/// Hook for `store_installed_skill_unlocked`: the installer has just written
/// `installed_dir`, so it is the staged output.
/// - A `git` or `skillssh` install with a known revision records an upstream
///   `Origin::Install` baseline.
/// - A `local` or `import` install records an `Origin::Checkpoint` baseline so
///   in-place edits (e.g. through symlinks) are immediately diffable.
/// - Anything else (a git adopt without a revision, or a website snapshot)
///   forgets any earlier baseline.
///
/// Caller holds the repo lock.
pub fn on_installed_unlocked(
    skill_id: &str,
    source_type: &str,
    revision: Option<&str>,
    installed_dir: &Path,
) {
    super::auto_round_state::forget_hold_unlocked(skill_id); // sm-2eo.3
    if is_git_source(source_type) {
        if let Err(err) = fork_files::remove_unlocked(ForkConcern::Checkpoint, skill_id) {
            log::warn!("could not remove stale checkpoint of {skill_id}: {err:#}");
        }
        match revision {
            Some(revision) => {
                record_or_forget_unlocked(skill_id, revision, Origin::Install, installed_dir)
            }
            None => {
                if let Err(err) = forget_unlocked(skill_id) {
                    log::warn!("could not forget the baseline of {skill_id}: {err:#}");
                }
            }
        }
        return;
    }

    if is_checkpoint_source(source_type) {
        if let Err(err) = fork_files::remove_unlocked(ForkConcern::Baseline, skill_id) {
            log::warn!("could not remove stale upstream baseline of {skill_id}: {err:#}");
        }
        if let Err(err) = record_checkpoint_unlocked(skill_id, installed_dir, None) {
            log::warn!("could not record the checkpoint baseline of {skill_id}: {err:#}");
            if let Err(forget_err) = forget_unlocked(skill_id) {
                log::warn!("could not forget the stale baseline of {skill_id}: {forget_err:#}");
            }
        }
        return;
    }

    if let Err(err) = forget_unlocked(skill_id) {
        log::warn!("could not forget the baseline of {skill_id}: {err:#}");
    }
}

/// Hook for update and `set-source`, after the new content was accepted:
/// stage the checkout's skill directory through the installer into a
/// throwaway directory outside the library and record that. Covers the case
/// where nothing was swapped because the content was unchanged, which has no
/// staged tree of its own. Caller holds the repo lock.
pub fn on_upstream_accepted_unlocked(
    skill_id: &str,
    skill_name: &str,
    revision: &str,
    origin: Origin,
    checkout_skill_dir: &Path,
) {
    super::auto_round_state::forget_hold_unlocked(skill_id); // sm-2eo.3
    if let Err(err) = fork_files::remove_unlocked(ForkConcern::Checkpoint, skill_id) {
        log::warn!("could not remove stale checkpoint of {skill_id}: {err:#}");
    }
    let result = with_staged(checkout_skill_dir, skill_name, |staged| {
        record_unlocked(skill_id, revision, origin, staged)
    });
    if let Err(err) = result {
        log::warn!("could not record the baseline of {skill_id}; it is now unknown: {err:#}");
        if let Err(err) = forget_unlocked(skill_id) {
            log::warn!("could not forget the stale baseline of {skill_id}: {err:#}");
        }
    }
}

/// Run the installer from `source` into a fresh temp directory, hand the
/// staged tree to `f`, and remove it afterwards.
fn with_staged<T>(source: &Path, name: &str, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let root =
        std::env::temp_dir().join(format!("skills-manager-baseline-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        std::fs::create_dir_all(&root)?;
        let staged = root.join("skill");
        installer::install_skill_dir_to_destination(source, name, &staged)?;
        f(&staged)
    })();
    let _ = std::fs::remove_dir_all(&root);
    result
}

// ── conflict resolution in the library sync (Rule B, design §11.3) ──

/// After a library-sync conflict on `skill_id` is resolved, make the
/// baseline describe the content that was kept:
/// - use remote: the baseline file of the remote side's commit;
/// - keep local: the baseline the local side had before the merge that
///   declared the conflict (its first parent);
/// - keep both: the local copy as for keep local, and the new copy gets the
///   remote side's baseline under its own id.
///
/// Whenever the right file cannot be found, the baseline is forgotten. Runs
/// before the resolution commit, so the change is part of it. Never fails
/// the resolution. Caller holds the repo lock.
pub fn after_conflict_resolved_unlocked(
    skills_dir: &Path,
    skill_id: &str,
    action: ResolveAction,
    theirs_commit: Option<Oid>,
) {
    super::auto_round_state::forget_hold_unlocked(skill_id); // sm-2eo.3
    if let Err(err) = apply_rule_b(skills_dir, skill_id, action, theirs_commit) {
        log::warn!("baseline of {skill_id} after conflict resolution is unknown: {err:#}");
        if let Err(err) = forget_unlocked(skill_id) {
            log::warn!("could not forget the baseline of {skill_id}: {err:#}");
        }
    }
}

fn apply_rule_b(
    skills_dir: &Path,
    skill_id: &str,
    action: ResolveAction,
    theirs_commit: Option<Oid>,
) -> Result<()> {
    let repo = Repository::open(skills_dir).context("failed to open skills repository")?;
    match action {
        ResolveAction::UseRemote => {
            let theirs = theirs_commit.context("remote side of the conflict is unknown")?;
            restore_from_commit(&repo, skill_id, skill_id, theirs)
        }
        ResolveAction::KeepLocal => restore_local_side(&repo, skill_id),
        ResolveAction::KeepBoth => {
            restore_local_side(&repo, skill_id)?;
            let Some(theirs) = theirs_commit else {
                return Ok(());
            };
            for copy_id in new_skill_ids_since_head(&repo, skills_dir)? {
                if copy_id != skill_id {
                    restore_from_commit(&repo, skill_id, &copy_id, theirs)?;
                }
            }
            Ok(())
        }
    }
}

/// Restore the baseline the local side had before the merge that declared
/// the conflict, or forget it when that merge or that file cannot be found.
fn restore_local_side(repo: &Repository, skill_id: &str) -> Result<()> {
    match declaring_merge_first_parent(repo, skill_id)? {
        Some(parent) => restore_from_commit(repo, skill_id, skill_id, parent),
        None => forget_unlocked(skill_id),
    }
}

/// Write `from_id`'s baseline and checkpoint files as committed in `commit` as
/// `to_id`'s files on disk; forget any file the commit does not hold.
fn restore_from_commit(repo: &Repository, from_id: &str, to_id: &str, commit: Oid) -> Result<()> {
    let tree = repo.find_commit(commit)?.tree()?;
    let restored_upstream =
        restore_concern_from_commit(repo, &tree, ForkConcern::Baseline, from_id, to_id)?;
    let restored_checkpoint =
        restore_concern_from_commit(repo, &tree, ForkConcern::Checkpoint, from_id, to_id)?;
    if !restored_upstream && !restored_checkpoint {
        forget_base_content(to_id);
    }
    Ok(())
}

fn restore_concern_from_commit(
    repo: &Repository,
    tree: &git2::Tree<'_>,
    concern: ForkConcern,
    from_id: &str,
    to_id: &str,
) -> Result<bool> {
    let Ok(entry) = tree.get_path(Path::new(&concern_rel_path(concern, from_id)?)) else {
        fork_files::remove_unlocked(concern, to_id)?;
        return Ok(false);
    };
    let blob = repo.find_blob(entry.id())?;
    // Parse as a baseline to refuse garbage, but write the raw JSON value so
    // fields a newer build added survive.
    let parsed: Baseline = serde_json::from_slice(blob.content())
        .context("committed baseline file is not a baseline")?;
    if parsed.skill_id != from_id {
        bail!(
            "committed baseline file names {}, not {from_id}",
            parsed.skill_id
        );
    }
    let mut value: serde_json::Value = serde_json::from_slice(blob.content())?;
    value["skill_id"] = serde_json::Value::String(to_id.to_string());
    fork_files::write_unlocked(concern, to_id, &value)?;
    Ok(true)
}

/// The first parent of the newest merge commit reachable from HEAD whose
/// `Skills-Manager-Conflicts:` trailer names `skill_id`.
fn declaring_merge_first_parent(repo: &Repository, skill_id: &str) -> Result<Option<Oid>> {
    let head = repo.head()?.peel_to_commit()?.id();
    let mut walk = repo.revwalk()?;
    walk.push(head)?;
    walk.set_sorting(Sort::TOPOLOGICAL)?;
    for oid in walk {
        let commit = repo.find_commit(oid?)?;
        if commit.parent_count() == 2
            && parse_trailer_ids(commit.message().unwrap_or_default(), TRAILER_CONFLICTS)
                .iter()
                .any(|id| id == skill_id)
        {
            return Ok(Some(commit.parent_id(0)?));
        }
    }
    Ok(None)
}

/// Skill ids whose metadata file exists on disk but not in HEAD. The
/// resolution commits everything dirty before it acts, so right after
/// keep-both these are exactly the copies it just created.
fn new_skill_ids_since_head(repo: &Repository, skills_dir: &Path) -> Result<Vec<String>> {
    let head_tree = repo.head()?.peel_to_tree()?;
    let dir = skills_dir.join(METADATA_DIR).join("skills");
    let mut ids = Vec::new();
    if !dir.is_dir() {
        return Ok(ids);
    }
    for entry in std::fs::read_dir(&dir)? {
        let name = entry?.file_name().to_string_lossy().to_string();
        let Some(id) = name.strip_suffix(".json") else {
            continue;
        };
        let rel = format!("{METADATA_DIR}/skills/{name}");
        if head_tree.get_path(Path::new(&rel)).is_err()
            && fork_files::path_for(ForkConcern::Baseline, id).is_ok()
        {
            ids.push(id.to_string());
        }
    }
    ids.sort();
    Ok(ids)
}

/// `.skills-manager/<stem>.<id>.json`, relative to the library root.
fn concern_rel_path(concern: ForkConcern, skill_id: &str) -> Result<String> {
    let path = fork_files::path_for(concern, skill_id)?;
    let name = path
        .file_name()
        .context("fork file path has no file name")?
        .to_string_lossy()
        .to_string();
    Ok(format!("{METADATA_DIR}/{name}"))
}

// ── backfill ──

/// What happened to one skill in `skills baseline rebuild`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RebuildStatus {
    Rebuilt,
    /// Not attempted: not a git skill, no recorded revision, a pending sync
    /// conflict, or (with `--all`) it already has a baseline.
    Skipped,
    /// The server no longer has the revision ("not our ref"). Nothing written.
    Unreachable,
    /// Any other failure: the fetch could not be done now, or staging failed.
    /// Nothing written; retry later.
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct RebuildEntry {
    pub skill_id: String,
    pub name: String,
    pub status: RebuildStatus,
    pub revision: Option<String>,
    pub file_count: Option<usize>,
    /// Library files that differ from the rebuilt baseline. Backfill trusts
    /// the recorded source revision, which can be older than the content
    /// (design §11.3), so a large count is worth a look.
    pub differing_files: Option<usize>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RebuildReport {
    pub ok: bool,
    pub rebuilt: usize,
    pub skipped: usize,
    pub unreachable: usize,
    pub failed: usize,
    pub skills: Vec<RebuildEntry>,
}

/// Rebuild the baselines of `skill_ids`, or with `all` of every git and
/// skills.sh skill that has none yet (`force` rebuilds those too). Network
/// work runs off the repo lock. Per-skill failures are reported, not raised.
pub fn rebuild(
    store: &SkillStore,
    skill_ids: &[String],
    all: bool,
    force: bool,
    proxy_url: Option<&str>,
) -> Result<RebuildReport> {
    let targets: Vec<SkillRecord> = if all {
        store
            .get_all_skills()?
            .into_iter()
            .filter(|s| is_git_source(&s.source_type))
            .collect()
    } else {
        skill_ids
            .iter()
            .map(|id| {
                store
                    .get_skill_by_id(id)?
                    .with_context(|| format!("skill not found: {id}"))
            })
            .collect::<Result<_>>()?
    };
    let pending: HashSet<String> = store
        .list_pending_conflicts()?
        .into_iter()
        .map(|row| row.skill_id)
        .collect();

    let mut skills = Vec::with_capacity(targets.len());
    for skill in &targets {
        let entry = if all && !force && matches!(load_upstream_record(&skill.id), Ok(Some(_))) {
            skipped(skill, "already has a baseline (pass --force to rebuild it)")
        } else if pending.contains(&skill.id) {
            skipped(
                skill,
                "a library sync conflict on this skill is pending; resolve it first",
            )
        } else {
            rebuild_skill(store, skill, proxy_url, true)
        };
        skills.push(entry);
    }
    if all {
        sweep_base_store(store);
        crate::core::skill_update_merge::cleanup::sweep(store);
    }
    let count = |status| skills.iter().filter(|e| e.status == status).count();
    Ok(RebuildReport {
        ok: true,
        rebuilt: count(RebuildStatus::Rebuilt),
        skipped: count(RebuildStatus::Skipped),
        unreachable: count(RebuildStatus::Unreachable),
        failed: count(RebuildStatus::Failed),
        skills,
    })
}

fn entry(skill: &SkillRecord, status: RebuildStatus, message: Option<String>) -> RebuildEntry {
    RebuildEntry {
        skill_id: skill.id.clone(),
        name: skill.name.clone(),
        status,
        revision: skill.source_revision.clone(),
        file_count: None,
        differing_files: None,
        message,
    }
}

fn skipped(skill: &SkillRecord, why: &str) -> RebuildEntry {
    entry(skill, RebuildStatus::Skipped, Some(why.to_string()))
}

fn is_object_id(rev: &str) -> bool {
    matches!(rev.len(), 40 | 64) && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Rebuild one skill's baseline from its recorded source revision.
/// `validate_url` is false only in tests, which serve upstreams over `file://`.
fn rebuild_skill(
    store: &SkillStore,
    skill: &SkillRecord,
    proxy_url: Option<&str>,
    validate_url: bool,
) -> RebuildEntry {
    if !is_git_source(&skill.source_type) {
        return skipped(skill, "not a git or skills.sh skill");
    }
    let Some(revision) = skill.source_revision.clone() else {
        return skipped(
            skill,
            "no recorded source revision: baseline unknown (after a backup clone, run this on the original device)",
        );
    };
    if !is_object_id(&revision) {
        return skipped(skill, "recorded source revision is not a full commit id");
    }
    let source = match crate::commands::skills::git_source_from_skill(skill) {
        Ok(source) => source,
        Err(err) => return skipped(skill, &err.message),
    };
    if validate_url {
        if let Err(err) = git_fetcher::validate_git_url(&source.clone_url) {
            return skipped(skill, &err.to_string());
        }
    }

    // Off the lock: fetch, check out, stage, hash.
    let checkout = match fetch_revision(&source.clone_url, &revision, proxy_url) {
        Ok(dir) => dir,
        Err(FetchError::Gone(msg)) => {
            return entry(
                skill,
                RebuildStatus::Unreachable,
                Some(format!("revision is gone upstream: {msg}")),
            );
        }
        Err(FetchError::Failed(msg)) => {
            return entry(
                skill,
                RebuildStatus::Failed,
                Some(format!("could not fetch now: {msg}")),
            );
        }
    };
    let built = (|| -> Result<BaselineRecord> {
        let skill_dir = crate::commands::skills::resolve_skill_dir(
            &checkout,
            source.subpath.as_deref(),
            source.locator_skill_id.as_deref(),
        )
        .map_err(|e| anyhow::anyhow!(e.message))?;
        with_staged(&skill_dir, &skill.name, |staged| {
            build_record(&skill.id, &revision, Origin::Backfill, staged)
        })
    })();
    let _ = std::fs::remove_dir_all(&checkout);
    let record = match built {
        Ok(record) => record,
        Err(err) => return entry(skill, RebuildStatus::Failed, Some(format!("{err:#}"))),
    };

    // Under the lock, briefly: write only if the skill still is what was fetched.
    let written = (|| -> Result<()> {
        let _lock = RepoLock::acquire_foreground("rebuild baseline")?;
        let current = store
            .get_skill_by_id(&skill.id)?
            .context("skill was removed while rebuilding its baseline")?;
        if current.source_revision.as_deref() != Some(revision.as_str()) {
            bail!("skill changed while rebuilding its baseline; run it again");
        }
        fork_files::write_unlocked(ForkConcern::Baseline, &skill.id, &record)
    })();
    if let Err(err) = written {
        return entry(skill, RebuildStatus::Failed, Some(format!("{err:#}")));
    }

    let baseline = &record.baseline;
    let differing = manifest_of(Path::new(&skill.central_path))
        .map(|library| differing_paths(&baseline.files, &library).len())
        .ok();
    RebuildEntry {
        file_count: Some(baseline.files.len()),
        differing_files: differing,
        ..entry(skill, RebuildStatus::Rebuilt, None)
    }
}

#[derive(Debug)]
enum FetchError {
    /// "not our ref": the server does not have the revision any more.
    Gone(String),
    /// Anything else. The revision may still exist.
    Failed(String),
}

/// Fetch exactly `revision` at depth 1 into a fresh repository and check it
/// out. A shallow clone cannot reach an older revision (design §11.1, Q4);
/// a by-SHA fetch can, the way `git_fetcher::unchanged_subtrees` does.
fn fetch_revision(
    url: &str,
    revision: &str,
    proxy_url: Option<&str>,
) -> Result<PathBuf, FetchError> {
    let dir =
        std::env::temp_dir().join(format!("skills-manager-backfill-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        Repository::init(&dir).map_err(|e| FetchError::Failed(e.to_string()))?;
        git_fetcher::run_git_watched_at(
            &dir,
            &["fetch", "--no-tags", "--depth=1", url, revision],
            proxy_url,
            None,
            &None,
        )
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("not our ref") {
                FetchError::Gone(msg)
            } else {
                FetchError::Failed(msg)
            }
        })?;
        git_fetcher::checkout_revision(&dir, revision)
            .map_err(|e| FetchError::Failed(e.to_string()))
    })();
    match result {
        Ok(()) => Ok(dir),
        Err(err) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(err)
        }
    }
}

// ── local base store: cache_dir()/baselines.git ──

fn base_store_path() -> PathBuf {
    central_repo::cache_dir().join("baselines.git")
}

fn base_ref(skill_id: &str) -> String {
    format!("refs/baselines/{skill_id}")
}

fn validate_deployment_id(deployment_id: &str) -> Result<()> {
    let valid_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if deployment_id.is_empty()
        || !deployment_id.chars().all(valid_char)
        || deployment_id.starts_with('.')
        || deployment_id.ends_with('.')
        || deployment_id.contains("..")
        || deployment_id.ends_with(".lock")
    {
        bail!("invalid deployment id for base store ref: {deployment_id:?}");
    }
    Ok(())
}

fn deployment_ref(deployment_id: &str) -> Result<String> {
    validate_deployment_id(deployment_id)?;
    Ok(format!("refs/deployments/{deployment_id}"))
}

/// One file stored in a per-deployment base tree snapshot (`refs/deployments/<id>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentTreeBlob {
    pub bytes: Vec<u8>,
    pub executable: bool,
}

/// Manifests and raw blobs reconstructed from a `deployed_tree_oid` in `baselines.git`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentTreeData {
    /// Content files (excluding `.gitignore`), sorted by POSIX relative path.
    pub content_manifest: Vec<BaselineFile>,
    /// `.gitignore` files, sorted by POSIX relative path.
    pub ignore_manifest: Vec<BaselineFile>,
    /// All blobs in the snapshot (content files and `.gitignore` files), keyed by POSIX relative path.
    pub blobs: BTreeMap<String, DeploymentTreeBlob>,
}

struct BaseStore {
    repo: Repository,
}

impl BaseStore {
    fn open() -> Result<Self> {
        let path = base_store_path();
        let repo = if path.join("HEAD").exists() {
            Repository::open_bare(&path)?
        } else {
            std::fs::create_dir_all(&path)?;
            Repository::init_bare(&path)?
        };
        Ok(Self { repo })
    }

    /// Write the tree, wrap it in a commit and point the skill's ref at it.
    /// The commit is what keeps the objects reachable; its signature and time
    /// are fixed, so the same tree and revision give the same commit.
    fn commit_tree(&self, skill_id: &str, revision: &str, tree: &TreeNode) -> Result<Oid> {
        let tree_oid = tree.write(&self.repo)?;
        self.pin_tree(skill_id, revision, tree_oid)?;
        Ok(tree_oid)
    }

    /// Pin an existing tree OID in `baselines.git` under `refs/baselines/<skill_id>`
    /// and verify that both the tree object and ref resolve back to `tree_oid`.
    fn pin_tree(&self, skill_id: &str, revision: &str, tree_oid: Oid) -> Result<()> {
        let tree = self.repo.find_tree(tree_oid)?;
        let sig = git2::Signature::new(
            "skills-manager",
            "skills-manager@local",
            &git2::Time::new(0, 0),
        )?;
        let commit = self.repo.commit(
            None,
            &sig,
            &sig,
            &format!("baseline {skill_id}\n\nrevision {revision}\n"),
            &tree,
            &[],
        )?;
        let ref_name = base_ref(skill_id);
        self.repo
            .reference(&ref_name, commit, true, "record baseline")?;
        let verified_commit = self
            .repo
            .find_reference(&ref_name)
            .with_context(|| format!("baseline ref {ref_name} missing after write"))?
            .peel_to_commit()
            .with_context(|| format!("baseline ref {ref_name} did not resolve to a commit"))?;
        if verified_commit.tree_id() != tree_oid {
            bail!(
                "baseline ref {ref_name} points to tree {}, expected {tree_oid}",
                verified_commit.tree_id()
            );
        }
        Ok(())
    }

    /// Write every content file and `.gitignore` file under `dir` into `baselines.git`
    /// (preserving Unix executable bits `100755`/`100644`) and return the resulting tree OID.
    fn write_dir_tree(&self, dir: &Path) -> Result<Oid> {
        let content_entries = content_hash::list_content_files_strict(dir)?;
        let ignore_paths = ignore_file_paths(dir)?;
        if content_entries.is_empty() && ignore_paths.is_empty() {
            bail!("no content files under {}", dir.display());
        }

        let mut tree = TreeNode::default();
        for entry in &content_entries {
            validate_manifest_rel_path(&entry.relative_path)?;
            let bytes = std::fs::read(&entry.path)
                .with_context(|| format!("failed to read {}", entry.path.display()))?;
            let oid = self
                .repo
                .blob(&bytes)
                .with_context(|| format!("failed to store blob for {}", entry.relative_path))?;
            tree.insert(&entry.relative_path, oid, entry.is_executable());
        }
        for rel in &ignore_paths {
            validate_ignore_rel_path(rel)?;
            let full = dir.join(rel);
            let bytes = std::fs::read(&full)
                .with_context(|| format!("failed to read {}", full.display()))?;
            let oid = self
                .repo
                .blob(&bytes)
                .with_context(|| format!("failed to store blob for {rel}"))?;
            tree.insert(rel, oid, false);
        }

        tree.write(&self.repo)
    }

    /// Write an explicit set of managed files (regular content + `.gitignore`)
    /// directly into `baselines.git` without reading mutable disk paths.
    fn write_entries_tree(&self, entries: &[ManagedTreeEntry]) -> Result<Oid> {
        if entries.is_empty() {
            bail!("cannot write empty deployment tree");
        }
        let mut tree = TreeNode::default();
        for entry in entries {
            if entry.path == GITIGNORE || entry.path.ends_with(&format!("/{GITIGNORE}")) {
                validate_ignore_rel_path(&entry.path)?;
            } else {
                validate_manifest_rel_path(&entry.path)?;
            }
            let oid = self
                .repo
                .blob(&entry.bytes)
                .with_context(|| format!("failed to store blob for {}", entry.path))?;
            tree.insert(&entry.path, oid, entry.executable);
        }
        tree.write(&self.repo)
    }

    fn read_deployment_ref_commit(&self, deployment_id: &str) -> Result<Option<Oid>> {
        let ref_name = deployment_ref(deployment_id)?;
        match self.repo.find_reference(&ref_name) {
            Ok(reference) => {
                let target = reference.target().with_context(|| {
                    format!("deployment ref {ref_name} has no direct OID target")
                })?;
                Ok(Some(target))
            }
            Err(err) if err.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("failed to read deployment ref {ref_name}")),
        }
    }

    fn pinned_deployment_tree_oid(&self, deployment_id: &str) -> Result<Option<Oid>> {
        let ref_name = deployment_ref(deployment_id)?;
        let Ok(reference) = self.repo.find_reference(&ref_name) else {
            return Ok(None);
        };
        let Ok(commit) = reference.peel_to_commit() else {
            return Ok(None);
        };
        Ok(Some(commit.tree_id()))
    }

    fn restore_deployment_ref_commit(&self, deployment_id: &str, previous: Option<Oid>) -> Result<()> {
        let ref_name = deployment_ref(deployment_id)?;
        match previous {
            Some(oid) => {
                self.repo
                    .reference(&ref_name, oid, true, "restore previous deployment ref")
                    .with_context(|| {
                        format!("failed to restore deployment ref {ref_name} to {oid}")
                    })?;
                let verified = self
                    .repo
                    .find_reference(&ref_name)
                    .with_context(|| format!("deployment ref {ref_name} missing after restore"))?
                    .target();
                if verified != Some(oid) {
                    bail!(
                        "deployment ref {ref_name} resolved to {:?} after restore, expected {oid}",
                        verified
                    );
                }
            }
            None => match self.repo.find_reference(&ref_name) {
                Ok(mut reference) => {
                    reference.delete().with_context(|| {
                        format!("failed to delete deployment ref {ref_name} during rollback")
                    })?;
                    match self.repo.find_reference(&ref_name) {
                        Err(err) if err.code() == git2::ErrorCode::NotFound => {}
                        Ok(_) => bail!("deployment ref {ref_name} still exists after delete"),
                        Err(err) => {
                            return Err(err).with_context(|| {
                                format!("failed to verify deletion of deployment ref {ref_name}")
                            });
                        }
                    }
                }
                Err(err) if err.code() == git2::ErrorCode::NotFound => {}
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed to inspect deployment ref {ref_name} during rollback")
                    });
                }
            },
        }
        Ok(())
    }

    /// Pin an existing tree OID under `refs/deployments/<deployment_id>` and verify
    /// that the ref resolves back to `tree_oid`.
    fn pin_deployment_tree(&self, deployment_id: &str, tree_oid: Oid) -> Result<()> {
        let ref_name = deployment_ref(deployment_id)?;
        let tree = self
            .repo
            .find_tree(tree_oid)
            .with_context(|| format!("deployment tree {tree_oid} not found in local base store"))?;
        let sig = git2::Signature::new(
            "skills-manager",
            "skills-manager@local",
            &git2::Time::new(0, 0),
        )?;
        let commit = self.repo.commit(
            None,
            &sig,
            &sig,
            &format!("deployment {deployment_id}\n"),
            &tree,
            &[],
        )?;
        self.repo
            .reference(&ref_name, commit, true, "record deployment snapshot")?;
        let verified_commit = self
            .repo
            .find_reference(&ref_name)
            .with_context(|| format!("deployment ref {ref_name} missing after write"))?
            .peel_to_commit()
            .with_context(|| format!("deployment ref {ref_name} did not resolve to a commit"))?;
        if verified_commit.tree_id() != tree_oid {
            bail!(
                "deployment ref {ref_name} points to tree {}, expected {tree_oid}",
                verified_commit.tree_id()
            );
        }
        Ok(())
    }

    /// Load manifests, blobs, and executable modes from a deployment tree OID.
    fn read_deployment_tree(&self, tree_id: &str) -> Result<Option<DeploymentTreeData>> {
        let Ok(oid) = Oid::from_str(tree_id) else {
            return Ok(None);
        };
        let Ok(tree) = self.repo.find_tree(oid) else {
            return Ok(None);
        };

        let mut content_manifest = Vec::new();
        let mut ignore_manifest = Vec::new();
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
            match self.repo.find_blob(entry.id()) {
                Ok(blob) => {
                    let bytes = blob.content().to_vec();
                    let executable = entry.filemode() == 0o100755;
                    let file = BaselineFile {
                        path: rel.clone(),
                        sha256: folded_sha256(&bytes),
                    };
                    if rel == GITIGNORE || rel.ends_with(&format!("/{GITIGNORE}")) {
                        ignore_manifest.push(file);
                    } else {
                        content_manifest.push(file);
                    }
                    blobs.insert(rel, DeploymentTreeBlob { bytes, executable });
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

        content_manifest.sort_by(|a, b| a.path.cmp(&b.path));
        ignore_manifest.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Some(DeploymentTreeData {
            content_manifest,
            ignore_manifest,
            blobs,
        }))
    }

    fn read_ref_target(&self, skill_id: &str) -> Option<Oid> {
        self.repo
            .find_reference(&base_ref(skill_id))
            .ok()
            .and_then(|r| r.target())
    }

    fn restore_ref_target(&self, skill_id: &str, previous: Option<Oid>) {
        let ref_name = base_ref(skill_id);
        match previous {
            Some(oid) => {
                let _ = self
                    .repo
                    .reference(&ref_name, oid, true, "restore previous baseline ref");
            }
            None => {
                if let Ok(mut reference) = self.repo.find_reference(&ref_name) {
                    let _ = reference.delete();
                }
            }
        }
    }

    /// Ensure `tree_id` exists in `baselines.git` and is durably pinned by
    /// `refs/baselines/<skill_id>`.
    fn ensure_tree_pinned(&self, skill_id: &str, revision: &str, tree_id: &str) -> Result<()> {
        let tree_oid = Oid::from_str(tree_id)
            .with_context(|| format!("invalid baseline tree id {tree_id:?}"))?;
        self.repo
            .find_tree(tree_oid)
            .with_context(|| format!("baseline tree {tree_id} not found in local base store"))?;
        let already_pinned = self
            .repo
            .find_reference(&base_ref(skill_id))
            .ok()
            .and_then(|r| r.peel_to_commit().ok())
            .is_some_and(|commit| commit.tree_id() == tree_oid);
        if !already_pinned {
            self.pin_tree(skill_id, revision, tree_oid)?;
        }
        Ok(())
    }
}

/// One managed file (tracked content or `.gitignore`) written directly into a
/// deployment tree in `baselines.git`.
#[derive(Debug, Clone)]
pub(crate) struct ManagedTreeEntry {
    pub path: String,
    pub bytes: Vec<u8>,
    pub executable: bool,
}

/// Write an explicit list of managed entries into `baselines.git` without
/// touching live disk or pinning a ref yet.
pub(crate) fn write_deployment_tree_from_entries(entries: &[ManagedTreeEntry]) -> Result<String> {
    let store = BaseStore::open().context("failed to open local baseline object store")?;
    let oid = store.write_entries_tree(entries)?;
    Ok(oid.to_string())
}

/// Write a directory's managed tree (excluding local-only ignored files while
/// keeping `.gitignore` rules and Unix executable bits) into `baselines.git`.
pub(crate) fn write_managed_deployment_tree(dir: &Path) -> Result<String> {
    let local_only: HashSet<String> =
        crate::core::skill_update_merge::exposure::local_only_files(dir, None)?
            .into_iter()
            .collect();
    let content_entries = content_hash::list_content_files_strict(dir)?;
    let ignore_paths = ignore_file_paths(dir)?;
    let mut entries = Vec::with_capacity(content_entries.len() + ignore_paths.len());
    for entry in content_entries {
        if local_only.contains(&entry.relative_path) {
            continue;
        }
        let executable = entry.is_executable();
        let bytes = std::fs::read(&entry.path)
            .with_context(|| format!("failed to read {}", entry.path.display()))?;
        entries.push(ManagedTreeEntry {
            path: entry.relative_path,
            bytes,
            executable,
        });
    }
    for rel in ignore_paths {
        let full = dir.join(&rel);
        let bytes = std::fs::read(&full)
            .with_context(|| format!("failed to read {}", full.display()))?;
        entries.push(ManagedTreeEntry {
            path: rel,
            bytes,
            executable: false,
        });
    }
    write_deployment_tree_from_entries(&entries)
}

/// Write a directory snapshot (content files, Unix executable bits, and `.gitignore`
/// files) into `baselines.git` without pinning a ref yet. Call [`pin_deployment_tree`]
/// once the deployment id is known.
pub fn write_deployment_tree(dir: &Path) -> Result<String> {
    let store = BaseStore::open().context("failed to open local baseline object store")?;
    let oid = store.write_dir_tree(dir)?;
    Ok(oid.to_string())
}

/// Read the current commit target OID of `refs/deployments/<deployment_id>`, if any.
/// Distinguishes an absent ref (`Ok(None)`) from a repo/ref read failure (`Err`, `R2-05`).
pub(crate) fn read_deployment_ref_commit(deployment_id: &str) -> Result<Option<String>> {
    validate_deployment_id(deployment_id)?;
    let path = base_store_path();
    if !path.join("HEAD").exists() {
        return Ok(None);
    }
    let repo = Repository::open_bare(&path)
        .context("failed to open local baseline object store")?;
    Ok(BaseStore { repo }
        .read_deployment_ref_commit(deployment_id)?
        .map(|oid| oid.to_string()))
}

/// Restore `refs/deployments/<deployment_id>` to `previous_commit` (or delete it
/// when `None`) and verify the resulting ref state (`R2-05`).
pub(crate) fn restore_deployment_ref_commit(
    deployment_id: &str,
    previous_commit: Option<&str>,
) -> Result<()> {
    validate_deployment_id(deployment_id)?;
    let path = base_store_path();
    if !path.join("HEAD").exists() {
        if let Some(prev) = previous_commit {
            bail!(
                "cannot restore deployment ref for {deployment_id} to {prev}: local baseline store is absent"
            );
        }
        return Ok(());
    }
    let repo = Repository::open_bare(&path)
        .context("failed to open local baseline object store")?;
    let parsed = match previous_commit {
        Some(raw) => Some(
            Oid::from_str(raw)
                .with_context(|| format!("invalid previous deployment commit OID {raw:?}"))?,
        ),
        None => None,
    };
    BaseStore { repo }.restore_deployment_ref_commit(deployment_id, parsed)
}

/// RAII guard covering a `refs/deployments/<id>` advance through SQLite commit (`R2-05`).
///
/// Captures the prior ref target BEFORE pinning and rolls the ref back with
/// verified restoration if dropped unfinalized or explicitly rolled back.
pub(crate) struct CommittedRefPin {
    deployment_id: String,
    previous_commit: Option<String>,
    finalized: bool,
}

impl CommittedRefPin {
    pub(crate) fn pin(deployment_id: &str, tree_oid: &str) -> Result<Self> {
        let previous_commit = read_deployment_ref_commit(deployment_id)?;
        if let Err(err) = pin_deployment_tree(deployment_id, tree_oid) {
            return match restore_deployment_ref_commit(deployment_id, previous_commit.as_deref()) {
                Ok(()) => Err(err),
                Err(rb_err) => Err(err.context(format!(
                    "deployment ref rollback failed for {deployment_id}: {rb_err:#}"
                ))),
            };
        }
        Ok(Self {
            deployment_id: deployment_id.to_string(),
            previous_commit,
            finalized: false,
        })
    }

    pub(crate) fn finalize(mut self) {
        self.finalized = true;
    }

    pub(crate) fn rollback(mut self) -> Result<()> {
        self.finalized = true;
        restore_deployment_ref_commit(&self.deployment_id, self.previous_commit.as_deref())
    }
}

impl Drop for CommittedRefPin {
    fn drop(&mut self) {
        if !self.finalized {
            self.finalized = true;
            if let Err(err) =
                restore_deployment_ref_commit(&self.deployment_id, self.previous_commit.as_deref())
            {
                log::error!(
                    "CommittedRefPin auto-rollback failed for {}: {err:#}",
                    self.deployment_id
                );
            }
        }
    }
}

/// Return the tree OID pinned by `refs/deployments/<deployment_id>`, if present.
#[allow(dead_code)]
pub(crate) fn pinned_deployment_tree_oid(deployment_id: &str) -> Result<Option<String>> {
    let path = base_store_path();
    if !path.join("HEAD").exists() {
        return Ok(None);
    }
    let repo = Repository::open_bare(&path)
        .context("failed to open local baseline object store")?;
    Ok(BaseStore { repo }
        .pinned_deployment_tree_oid(deployment_id)?
        .map(|oid| oid.to_string()))
}

/// Pin an existing tree OID in `baselines.git` under `refs/deployments/<deployment_id>`.
pub fn pin_deployment_tree(deployment_id: &str, tree_id: &str) -> Result<()> {
    let oid = Oid::from_str(tree_id)
        .with_context(|| format!("invalid deployment tree id {tree_id:?}"))?;
    let store = BaseStore::open().context("failed to open local baseline object store")?;
    store.pin_deployment_tree(deployment_id, oid)
}

/// Snapshot `dir` (content files, executable bits, and `.gitignore` files) into
/// `baselines.git` and pin it under `refs/deployments/<deployment_id>`.
pub fn snapshot_deployment_tree(deployment_id: &str, dir: &Path) -> Result<String> {
    validate_deployment_id(deployment_id)?;
    let store = BaseStore::open().context("failed to open local baseline object store")?;
    let oid = store.write_dir_tree(dir)?;
    store.pin_deployment_tree(deployment_id, oid)?;
    Ok(oid.to_string())
}

/// Read manifests, blobs, and Unix executable modes for a `deployed_tree_oid`
/// ONLY when `refs/deployments/<deployment_id>` is pinned to `expected_tree_oid`.
/// Returns `Ok(None)` when the ref is missing, points to a different tree, or
/// the base store is absent (`CODEX-W2-20`).
pub fn read_verified_deployment_tree(
    deployment_id: &str,
    expected_tree_oid: &str,
) -> Result<Option<DeploymentTreeData>> {
    let path = base_store_path();
    if !path.join("HEAD").exists() {
        return Ok(None);
    }
    let Ok(expected) = Oid::from_str(expected_tree_oid) else {
        return Ok(None);
    };
    let repo = Repository::open_bare(&path)
        .context("failed to open local baseline object store")?;
    let store = BaseStore { repo };
    let Some(pinned) = store.pinned_deployment_tree_oid(deployment_id)? else {
        return Ok(None);
    };
    if pinned != expected {
        return Ok(None);
    }
    store.read_deployment_tree(expected_tree_oid)
}

/// Read manifests, blobs, and Unix executable modes for a `deployed_tree_oid`.
/// Returns `Ok(None)` when the base store or tree object is absent.
pub fn read_deployment_tree(tree_id: &str) -> Result<Option<DeploymentTreeData>> {
    let path = base_store_path();
    if !path.join("HEAD").exists() {
        return Ok(None);
    }
    let repo = Repository::open_bare(&path)
        .context("failed to open local baseline object store")?;
    BaseStore { repo }.read_deployment_tree(tree_id)
}

/// Remove the `refs/deployments/<deployment_id>` ref from `baselines.git`. Best-effort.
pub fn forget_deployment_tree(deployment_id: &str) {
    let Ok(ref_name) = deployment_ref(deployment_id) else {
        return;
    };
    let path = base_store_path();
    if !path.join("HEAD").exists() {
        return;
    }
    if let Ok(repo) = Repository::open_bare(&path) {
        if let Ok(mut reference) = repo.find_reference(&ref_name) {
            let _ = reference.delete();
        }
    }
}

/// Outcome of reconciling `refs/deployments/*` against SQLite `deployments` (`R2-04`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeploymentRefSweepReport {
    /// Orphan or irrecoverable refs removed from `baselines.git`.
    pub pruned: usize,
    /// Missing or drifted refs recreated/re-pinned from verified recorded trees.
    pub repaired: usize,
    /// Deployment IDs whose recorded `deployed_tree_oid` was missing or unreadable
    /// in `baselines.git` and had to be cleared.
    pub irrecoverable: Vec<String>,
}

/// Reconcile `refs/deployments/*` against SQLite `deployments` while the caller
/// ALREADY holds `RepoLock` (iterating `DB deployments ∪ Git refs`, `R2-04`).
pub(crate) fn sweep_deployment_refs_unlocked(
    store: &SkillStore,
) -> Result<DeploymentRefSweepReport> {
    let path = base_store_path();
    if !path.join("HEAD").exists() {
        return Ok(DeploymentRefSweepReport::default());
    }
    let live = store.list_all_deployment_tree_oids()?;
    let repo = Repository::open_bare(&path)
        .context("failed to open local baseline object store")?;
    let refs = repo
        .references_glob("refs/deployments/*")
        .context("failed to enumerate refs/deployments/*")?;
    let git_dep_ids: Vec<String> = refs
        .flatten()
        .filter_map(|r| {
            r.name()
                .and_then(|n| n.strip_prefix("refs/deployments/"))
                .map(str::to_string)
        })
        .collect();

    let mut all_dep_ids: BTreeSet<String> = live.keys().cloned().collect();
    all_dep_ids.extend(git_dep_ids);

    let base_store = BaseStore { repo };
    let mut report = DeploymentRefSweepReport::default();
    let mut repair_errors: Vec<String> = Vec::new();

    for dep_id in all_dep_ids {
        // Re-read the live row under RepoLock before mutating/deleting its ref (`R2-04`).
        let expected_oid = store
            .get_deployment(&dep_id)?
            .and_then(|dep| dep.deployed_tree_oid);
        let Ok(ref_name) = deployment_ref(&dep_id) else {
            continue;
        };

        match expected_oid {
            None => {
                if let Ok(mut reference) = base_store.repo.find_reference(&ref_name) {
                    if reference.delete().is_ok() {
                        report.pruned += 1;
                    }
                }
            }
            Some(expected_oid) => {
                let pinned = base_store
                    .pinned_deployment_tree_oid(&dep_id)
                    .ok()
                    .flatten()
                    .map(|oid| oid.to_string());
                if pinned.as_deref() == Some(expected_oid.as_str()) {
                    continue;
                }

                let valid_tree_oid = Oid::from_str(&expected_oid).ok().filter(|_| {
                    base_store
                        .read_deployment_tree(&expected_oid)
                        .ok()
                        .flatten()
                        .is_some()
                });

                if let Some(oid) = valid_tree_oid {
                    match base_store.pin_deployment_tree(&dep_id, oid) {
                        Ok(()) => {
                            report.repaired += 1;
                        }
                        Err(err) => {
                            // Valid readable tree object in `baselines.git`, but writing
                            // the ref failed (e.g. transient ref-lock contention): keep
                            // the valid recorded OID in SQLite and report the failure so
                            // a subsequent sweep can retry pin repair cleanly (`R2-04`).
                            repair_errors.push(format!(
                                "deployment {dep_id} (tree {expected_oid}): {err:#}"
                            ));
                        }
                    }
                    continue;
                }

                // Recorded tree OID is missing or corrupt in `baselines.git`:
                // remove any bad ref, clear SQLite's unbacked OID, and report it.
                if let Ok(mut reference) = base_store.repo.find_reference(&ref_name) {
                    if reference.delete().is_ok() {
                        report.pruned += 1;
                    }
                }
                let _ = store.clear_deployment_tree_oid(&dep_id);
                report.irrecoverable.push(dep_id);
            }
        }
    }

    if !repair_errors.is_empty() {
        bail!(
            "failed to repair {} deployment ref pin(s) while retaining valid recorded OIDs: {}",
            repair_errors.len(),
            repair_errors.join("; ")
        );
    }

    Ok(report)
}

/// Lock-serialized reconciliation of `refs/deployments/*` against SQLite
/// `deployments` over the full union `(DB deployments ∪ Git refs)` (`R2-04`).
pub fn sweep_deployment_refs_detailed(store: &SkillStore) -> Result<DeploymentRefSweepReport> {
    let _repo_lock = super::repo_lock::RepoLock::acquire_foreground("sweep deployment refs")?;
    sweep_deployment_refs_unlocked(store)
}

/// Prune orphan/irrecoverable `refs/deployments/<id>` refs and recreate any
/// missing or drifted pins whose recorded `deployed_tree_oid` is still readable
/// in `baselines.git`, serialized under `RepoLock` (`R2-04`).
/// Returns the number of pruned refs.
pub fn sweep_deployment_refs(store: &SkillStore) -> usize {
    match sweep_deployment_refs_detailed(store) {
        Ok(report) => report.pruned,
        Err(err) => {
            log::warn!("deployment ref sweep skipped: {err:#}");
            0
        }
    }
}

/// Drop base-store refs whose skill or deployment is gone and repair missing
/// deployment pins under `RepoLock` (`R2-04`). Best-effort.
pub fn sweep_base_store(store: &SkillStore) {
    let path = base_store_path();
    if !path.join("HEAD").exists() {
        return;
    }
    let Ok(_repo_lock) = super::repo_lock::RepoLock::acquire_foreground("sweep base store") else {
        log::warn!("base store sweep skipped: could not acquire repo lock");
        return;
    };
    if let (Ok(live), Ok(repo)) = (store.get_all_skills(), Repository::open_bare(&path)) {
        let live: HashSet<String> = live.into_iter().map(|s| s.id).collect();
        if let Ok(refs) = repo.references_glob("refs/baselines/*") {
            let gone: Vec<String> = refs
                .flatten()
                .filter_map(|r| r.name().map(str::to_string))
                .filter(|name| {
                    name.strip_prefix("refs/baselines/")
                        .is_some_and(|id| !live.contains(id))
                })
                .collect();
            for name in gone {
                if let Ok(mut reference) = repo.find_reference(&name) {
                    let _ = reference.delete();
                }
            }
        }
    }
    if let Err(err) = sweep_deployment_refs_unlocked(store) {
        log::warn!("deployment ref sweep failed inside sweep_base_store: {err:#}");
    }
}

/// Whether the local base store holds this tree.
pub fn base_store_has_tree(tree_id: &str) -> bool {
    let path = base_store_path();
    let Ok(oid) = Oid::from_str(tree_id) else {
        return false;
    };
    Repository::open_bare(&path)
        .ok()
        .is_some_and(|repo| repo.find_tree(oid).is_ok())
}

/// A directory being assembled for the base store.
#[derive(Default)]
struct TreeNode {
    files: BTreeMap<String, (Oid, bool)>,
    dirs: BTreeMap<String, TreeNode>,
}

impl TreeNode {
    fn insert(&mut self, rel_path: &str, oid: Oid, executable: bool) {
        let mut node = self;
        let mut parts: Vec<&str> = rel_path.split('/').filter(|p| !p.is_empty()).collect();
        let Some(file) = parts.pop() else {
            return;
        };
        for part in parts {
            node = node.dirs.entry(part.to_string()).or_default();
        }
        node.files.insert(file.to_string(), (oid, executable));
    }

    fn write(&self, repo: &Repository) -> Result<Oid> {
        let mut builder = repo.treebuilder(None)?;
        for (name, (oid, executable)) in &self.files {
            let mode = if *executable { 0o100755 } else { 0o100644 };
            builder.insert(name, *oid, mode)?;
        }
        for (name, dir) in &self.dirs {
            builder.insert(name, dir.write(repo)?, 0o040000)?;
        }
        Ok(builder.write()?)
    }
}

// `.gitignore` files beside the content manifest (sm-21g).
mod ignore_files;
pub use ignore_files::*;

// Deployed copies an update's new `.gitignore` files have not reached (sm-21g).
mod copy_refresh;
pub use copy_refresh::*;

// Local-change detection (sm-69q.3).
mod local_changes;
pub use local_changes::*;

// Overwrite holds on update (sm-69q.4).
mod overwrites;
pub use overwrites::*;

// Universal checkpoint baselines, seeding, accept, and revert (sm-w5y.2).
mod checkpoints;
pub use checkpoints::*;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sync_tests;
