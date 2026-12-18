//! Source states (sm-2eo.4): a skill whose copy is gone from its source
//! repository, and a skill whose repository could not be contacted.
//!
//! `source_gone` comes from upstream 2962ed0 (#655, #608). An update fetched
//! the repository, and a complete inspection of the fetched tree proved that
//! no lookup could find the skill; see [`absence`]. Nothing else proves
//! removal.
//!
//! `source_unreachable` is this fork's. The repository itself did not answer:
//! a network failure, a credential failure, or a "not found" from the host.
//! A host answers "not found" to an account that lacks access, so that answer
//! never proves a skill is gone.
//!
//! Both live in the existing `update_status` column, so no migration. Both
//! persist (the owner's decision of 2026-12-09): checks and automatic rounds
//! leave the skill alone, and only an owner's act ends the state: a manual
//! update that succeeds, pointing the skill at another source
//! (`skills set-source`), or keeping the library copy as a local skill
//! (`skills set-source --local`). Until then the local copy, its source
//! binding and its baseline are kept.

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::Serialize;

use super::audit_log::AuditDraft;
use super::error::AppError;
use super::fork_files::{self, ForkConcern};
use super::repo_lock::RepoLock;
use super::skill_store::{SkillRecord, SkillStore};
use super::skill_update_merge::pending;
use super::{baseline, git_fetcher, sync_metadata, watched_upstreams};

pub(crate) mod absence;
pub(crate) mod generation;

pub const SOURCE_GONE: &str = "source_gone";
pub const SOURCE_UNREACHABLE: &str = "source_unreachable";

/// Whether `update_status` is a source state that only an owner's act ends.
pub fn is_source_state(update_status: &str) -> bool {
    matches!(update_status, SOURCE_GONE | SOURCE_UNREACHABLE)
}

/// Whether automatic update rounds pass over `skill` without contacting its
/// source. A repository that cannot be reached is still asked again on its
/// backoff schedule, by a round itself when all its skills are passed over,
/// without changing them; see `auto_round_state` (sm-2eo.3).
pub fn skipped_by_rounds(skill: &SkillRecord) -> bool {
    is_source_state(&skill.update_status)
}

/// Whether `skill` is a local skill with no source folder to read again, as
/// keeping a skill as local leaves it: there is nothing to check or refresh,
/// so checks and updates pass it over rather than fail it.
pub fn has_no_source(skill: &SkillRecord) -> bool {
    skill.source_type == "local" && skill.source_ref.as_deref().map(str::trim).unwrap_or("").is_empty()
}

/// The status to record when an `ls-remote` or a clone failed with `message`.
pub fn status_for_contact_failure(message: &str) -> &'static str {
    if is_unreachable(message) {
        SOURCE_UNREACHABLE
    } else {
        "error"
    }
}

/// Phrases git, curl and libgit2 (including its WinHTTP transport) use when
/// a repository did not answer, refused the credential, or hid itself.
const UNREACHABLE_MARKERS: &[&str] = &[
    // Network and transport.
    "could not resolve host",
    "failed to resolve address",
    "name or service not known",
    "temporary failure in name resolution",
    "no such host",
    "connection refused",
    "actively refused",
    "failed to connect",
    "couldn't connect",
    "could not connect",
    "connection timed out",
    "operation timed out",
    // `git_fetcher`'s own limits on a network clone and on the other network
    // git commands it watches. Its local cache copy ("Local clone from cache
    // timed out") is a disk matter, not this.
    "git clone timed out",
    "git timed out after",
    "network is unreachable",
    "connection reset",
    "connection was reset",
    "failed to send request",
    "the remote end hung up unexpectedly",
    "unable to access",
    "ssl certificate",
    "certificate verify failed",
    // Credentials.
    "authentication failed",
    "authentication required",
    "too many redirects or authentication replays",
    "could not read username",
    "could not read password",
    "invalid username or password",
    "terminal prompts disabled",
    "permission denied (publickey",
    "could not read from remote repository",
    // Answers that do not say whether the repository exists.
    "does not appear to be a git repository",
    "status code: 401",
    "status code: 403",
    "status code: 404",
    "returned error: 401",
    "returned error: 403",
    "returned error: 404",
];

/// Phrases git, curl and libgit2 (including its WinHTTP transport) use when
/// the host answered with a server error: it is down or overloaded for every
/// repository it serves.
const OUTAGE_MARKERS: &[&str] = &[
    "status code: 500",
    "status code: 502",
    "status code: 503",
    "status code: 504",
    "returned error: 500",
    "returned error: 502",
    "returned error: 503",
    "returned error: 504",
];

/// Whether a failed remote read means the repository's host is failing
/// (sm-2eo.3). Unlike [`is_unreachable`], it leaves the skill's own status
/// alone: an outage ends by itself, so it is no state for an owner to end.
/// It still counts against the repository in the automatic rounds' backoff.
pub fn is_service_outage(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    OUTAGE_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Whether a failed `ls-remote` or clone means the repository could not be
/// contacted, rather than that it answered and the request itself failed (a
/// missing branch, an unsupported URL, a local disk error).
///
/// Apply it only to errors from contacting a repository: a local error can
/// share a phrase with a transport one.
pub fn is_unreachable(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    UNREACHABLE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
        || (lower.contains("repository") && lower.contains("not found"))
}

/// Drop the held merge of a skill whose source is gone as part of `record`,
/// the write that records it: the merge can never finish against that source
/// (owner's decision, detail 3), and so does an automatic round's hold. The
/// library copy, local edits included, and the baseline stay. Call with the
/// repo lock held. A record that names another skill, or cannot be read, is
/// refused and kept.
///
/// The merge moves to a fixed name beside it first, so nothing takes it for
/// held while `record` runs, and is deleted once `record` is saved. A failed
/// `record` puts it back, so the update stays retryable with the person's
/// choices intact. After a hard stop in between, the next start finishes or
/// undoes the drop by what the database says; see [`recover_at_startup`].
pub(crate) fn drop_held_merge_unlocked(
    store: &SkillStore,
    skill: &SkillRecord,
    record: impl FnOnce() -> Result<(), AppError>,
) -> Result<(), AppError> {
    let held = pending::load(&skill.id).map_err(AppError::io)?.is_some();
    let dir = pending::dir_for(&skill.id).map_err(AppError::io)?;
    let dropping = pending::dropping_dir_for(&skill.id).map_err(AppError::io)?;
    if dropping.exists() {
        return Err(AppError::io(format!(
            "{} is left from a drop that did not finish; the next start finishes it",
            dropping.display()
        )));
    }
    let moved = match fs::rename(&dir, &dropping) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(AppError::io(format!("could not set aside {}: {err}", dir.display()))),
    };

    if let Err(err) = record() {
        if moved {
            if let Err(undo_err) = fs::rename(&dropping, &dir) {
                log::error!("could not put back {} (it is kept at {}): {undo_err}", dir.display(), dropping.display());
            }
        }
        return Err(err);
    }
    // No update of the skill can be held against a source that is gone.
    super::auto_round_state::forget_hold_unlocked(&skill.id); // sm-2eo.3
    if !moved {
        return Ok(());
    }
    if let Err(err) = fs::remove_dir_all(&dropping) {
        log::warn!("could not remove {}: {err}", dropping.display());
    }
    if held {
        store.log_audit(
            AuditDraft::new("merge")
                .skill(skill.id.clone(), skill.name.clone())
                .detail("dropped; source gone, local edits kept")
                .ok(),
        );
    }
    Ok(())
}

/// What only means something against a skill's source, as kept on disk:
/// its held merge (also one set aside for dropping), upstream baseline, pin,
/// and the revision an automatic round was held at (sm-2eo.3). Local
/// checkpoints live in `ForkConcern::Checkpoint` (`fork-checkpoint.<id>.json`)
/// and are never treated as git-source leftovers (CODEX-8).
///
/// An unreadable or unparseable `fork-baseline.<id>.json` is an error so
/// neither keep-local nor startup recovery deletes it on a guess (CODEX-7).
pub(crate) fn source_files(skill_id: &str) -> Result<Vec<PathBuf>, AppError> {
    let baseline_path =
        fork_files::path_for(ForkConcern::Baseline, skill_id).map_err(AppError::io)?;
    let paths = [
        pending::dir_for(skill_id),
        pending::dropping_dir_for(skill_id),
        Ok(baseline_path.clone()),
        fork_files::path_for(ForkConcern::Pin, skill_id),
        fork_files::path_for(ForkConcern::AutoHold, skill_id),
    ];
    let mut present = Vec::new();
    for path in paths {
        let path = path.map_err(AppError::io)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                if path == baseline_path {
                    // Only positively identified upstream baselines are git-source
                    // leftovers; unreadable files fail closed (CODEX-7).
                    match baseline::load_upstream_record(skill_id) {
                        Ok(Some(found)) if found.baseline.origin != baseline::Origin::Checkpoint => {}
                        Ok(Some(_)) => continue,
                        Ok(None) => continue,
                        Err(err) => {
                            return Err(AppError::io(format!(
                                "cannot classify baseline {}: {err:#}",
                                path.display()
                            )));
                        }
                    }
                }
                present.push(path);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(AppError::io(format!("cannot read {}: {err}", path.display()))),
        }
    }
    Ok(present)
}

/// Remove `files`, as [`source_files`] found them, and the baseline's cached
/// content when `ForkConcern::Baseline` is among `files` and no local
/// checkpoint owns that ref (CODEX-7/CODEX-8).
pub(crate) fn forget_source_files_unlocked(skill_id: &str, files: &[PathBuf]) {
    let baseline_path = fork_files::path_for(ForkConcern::Baseline, skill_id).ok();
    let forgets_baseline = baseline_path
        .as_ref()
        .is_some_and(|bp| files.iter().any(|path| path == bp));
    for path in files {
        let removed = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
        match removed {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => log::warn!("could not remove {}: {err}", path.display()),
        }
    }
    if forgets_baseline && !baseline::has_checkpoint_file(skill_id) {
        baseline::forget_base_content(skill_id);
    }
}

/// Note that `skill_id` is being kept as local, before the database saves it
/// so; see [`recover_at_startup`]. Synced to disk, as the database's save is.
pub(crate) fn note_keeping_local(skill_id: &str) -> Result<(), AppError> {
    let marker = pending::keeping_local_marker_for(skill_id).map_err(AppError::io)?;
    let written = marker
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::File::create(&marker)?.sync_all());
    written.map_err(|err| AppError::io(format!("could not write {}: {err}", marker.display())))
}

/// Remove the note [`note_keeping_local`] wrote. Best effort: the next start
/// removes a note left behind, after finishing the change if it was saved.
pub(crate) fn clear_keeping_local(skill_id: &str) {
    let Ok(marker) = pending::keeping_local_marker_for(skill_id) else {
        return;
    };
    match fs::remove_file(&marker) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => log::warn!("could not remove {}: {err}", marker.display()),
    }
}

/// Finish what a hard stop left of keeping a skill as local or of dropping
/// a held merge (sm-2eo.4). It runs before the reindex reads the synced
/// metadata, which can give a skill its source back.
///
/// - A noted keep-local the database saved gets the skill's synced record
///   written to match, and only then loses its source files. One the
///   database did not save loses only its note.
/// - A merge set aside for dropping goes if the skill's source is recorded
///   gone or the skill has no source left, and comes back otherwise.
/// - A skill with no source left loses the held merge, baseline and pin it
///   no longer has a source for.
///
/// A local row whose synced record still names a source keeps all of them:
/// the reindex gives the skill that source back. Looks first, so a library
/// with nothing left over is not locked for it.
pub fn recover_at_startup(store: &SkillStore) {
    if pending::keeping_local_ids().is_empty()
        && pending::dropped_ids().is_empty()
        && sourceless_leftovers(store).is_empty()
    {
        return;
    }
    let _lock = match RepoLock::acquire_foreground("finish interrupted source changes") {
        Ok(lock) => lock,
        Err(err) => {
            log::warn!("startup: left interrupted source changes for the next start: {err:#}");
            return;
        }
    };
    for skill_id in pending::keeping_local_ids() {
        finish_keeping_local_unlocked(store, &skill_id);
    }
    for skill_id in pending::dropped_ids() {
        recover_dropped_merge_unlocked(store, &skill_id);
    }
    // A keep-local left for the next start keeps its source files for it
    // (sm-2eo.7 R12).
    let still_keeping_local = pending::keeping_local_ids();
    for (skill_id, files) in sourceless_leftovers(store) {
        if !still_keeping_local.contains(&skill_id) {
            forget_source_files_unlocked(&skill_id, &files);
        }
    }
}

/// Finish keeping `skill_id` as local, noted by [`note_keeping_local`] when
/// the process stopped. Call with the repo lock held.
fn finish_keeping_local_unlocked(store: &SkillStore, skill_id: &str) {
    let skill = match store.get_skill_by_id(skill_id) {
        Ok(skill) => skill,
        Err(err) => {
            log::warn!("startup: left keeping {skill_id} as local for the next start: {err:#}");
            return;
        }
    };
    if let Some(skill) = skill.filter(has_no_source) {
        // This skill's source only: before the reindex the database can lag
        // behind records synced from another device, and a whole record
        // would overwrite them (sm-2eo.7 R13). While the reindex is put off,
        // or the record is away, the change is kept too (R10, R11), for the
        // reindex to lay over the record it reads. Only then do the source
        // files go.
        if let Err(err) = sync_metadata::write_source_edit_unlocked(store, skill_id) {
            log::warn!("startup: left keeping {} as local for the next start: {err:#}", skill.name);
            return;
        }
        // Preserve the upstream baseline by converting it to a durable
        // `fork-checkpoint.<id>.json` before deleting the superseded upstream
        // baseline file (CODEX-7/CODEX-8). Always invoke conversion when an
        // upstream baseline file is still present so a blocking/unreadable
        // checkpoint path fails closed instead of deleting `fork-baseline`.
        let has_upstream_file = fork_files::path_for(ForkConcern::Baseline, skill_id)
            .is_ok_and(|path| fs::symlink_metadata(&path).is_ok());
        if has_upstream_file {
            if let Err(err) = baseline::convert_to_checkpoint_unlocked(
                skill_id,
                std::path::Path::new(&skill.central_path),
            ) {
                log::warn!(
                    "startup: left keeping {} as local for the next start (checkpoint conversion failed): {err:#}",
                    skill.name
                );
                return;
            }
        }
        match source_files(skill_id) {
            Ok(files) => forget_source_files_unlocked(skill_id, &files),
            Err(err) => {
                log::warn!("startup: left keeping {} as local for the next start: {err:#}", skill.name);
                return;
            }
        }
    }
    clear_keeping_local(skill_id);
}

/// Whether `skill_id` has an unfinished source transition (an interrupted
/// `keep-local`, a dropped merge awaiting recovery, or a leftover upstream
/// `fork-baseline.<id>.json` waiting for conversion/cleanup). Automatic
/// checkpoint seeding skips these skills until recovery completes (M3).
pub fn has_pending_source_transition(skill_id: &str) -> bool {
    let keeping_local = pending::keeping_local_marker_for(skill_id)
        .is_ok_and(|path| fs::symlink_metadata(&path).is_ok());
    let dropping = pending::dropping_dir_for(skill_id)
        .is_ok_and(|path| fs::symlink_metadata(&path).is_ok());
    let pending_merge = pending::dir_for(skill_id)
        .is_ok_and(|path| fs::symlink_metadata(&path).is_ok());
    let has_upstream_baseline = fork_files::path_for(ForkConcern::Baseline, skill_id)
        .is_ok_and(|path| fs::symlink_metadata(&path).is_ok());
    keeping_local || dropping || pending_merge || has_upstream_baseline
}

/// Whether `skill` has no source in either record: the database, and the
/// synced metadata the next reindex reads. A local row whose synced record
/// names a source was made local by a keep-local stopped before writing
/// that record, or got a source on another device; either way the reindex
/// gives it that source back.
fn settled_without_source(skill: &SkillRecord) -> bool {
    has_no_source(skill) && !synced_record_names_source(&skill.id)
}

/// Whether the synced record of `skill_id` names a source. One that cannot
/// be read counts as naming one, so nothing is removed on a guess.
fn synced_record_names_source(skill_id: &str) -> bool {
    match sync_metadata::recorded_source_type(skill_id) {
        Ok(source_type) => source_type.is_some_and(|source_type| !matches!(source_type.as_str(), "local" | "import")),
        Err(err) => {
            log::warn!("kept the source files of {skill_id}: {err:#}");
            true
        }
    }
}

/// Finish or undo the drop of `skill_id`'s held merge, set aside by
/// [`drop_held_merge_unlocked`] when the process stopped. A newer merge held
/// since is kept, and the set-aside one with it. Call with the repo lock held.
fn recover_dropped_merge_unlocked(store: &SkillStore, skill_id: &str) {
    let (Ok(dir), Ok(dropping)) = (pending::dir_for(skill_id), pending::dropping_dir_for(skill_id)) else {
        return;
    };
    let skill = match store.get_skill_by_id(skill_id) {
        Ok(skill) => skill,
        Err(err) => {
            log::warn!("kept {}: the skill could not be read: {err:#}", dropping.display());
            return;
        }
    };
    let dropped = skill
        .as_ref()
        .is_some_and(|skill| skill.update_status == SOURCE_GONE || settled_without_source(skill));
    let finished = if dropped {
        fs::remove_dir_all(&dropping)
    } else if dir.exists() {
        log::warn!("kept {}: a newer merge is held at {}", dropping.display(), dir.display());
        return;
    } else {
        fs::rename(&dropping, &dir)
    };
    if let Err(err) = finished {
        log::warn!("could not finish the interrupted drop at {}: {err}", dropping.display());
    }
}

/// Skills with no source left that still have source files, with those
/// files.
fn sourceless_leftovers(store: &SkillStore) -> Vec<(String, Vec<PathBuf>)> {
    let Ok(skills) = store.get_all_skills() else {
        return Vec::new();
    };
    skills
        .iter()
        .filter(|skill| has_no_source(skill))
        .filter_map(|skill| {
            let files = source_files(&skill.id).ok()?;
            (!files.is_empty() && settled_without_source(skill)).then(|| (skill.id.clone(), files))
        })
        .collect()
}

/// `source`, a Git URL or source reference, as safe to show and to log: no
/// credentials before the host, no query and no fragment.
pub fn redacted_source(source: &str) -> String {
    let source = source.split(['?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = source.split_once("://") else {
        return source.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{path}")
}

/// A watched upstream that a skill whose source is gone could switch to
/// with `skills set-source` (owner's decision, detail 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceSuggestion {
    pub git_url: String,
    pub subpath: Option<String>,
    pub branch: Option<String>,
}

/// The watched upstreams `skill` could switch its source to, when its source
/// is gone. A watch on the very location that is gone is not a suggestion,
/// however its URL and path are spelled, and neither is a watch that
/// `set-source` would refuse (a local path or `file://` URL).
pub fn switch_suggestions(skill: &SkillRecord) -> Vec<SourceSuggestion> {
    switch_watches(skill)
        .into_iter()
        .map(|watch| SourceSuggestion {
            git_url: watch.git_url,
            subpath: watch.subpath,
            branch: watch.branch,
        })
        .collect()
}

/// The watched upstreams behind [`switch_suggestions`], as kept: their
/// addresses may carry a credential, so they are not for showing.
pub fn switch_watches(skill: &SkillRecord) -> Vec<watched_upstreams::WatchedUpstream> {
    if skill.update_status != SOURCE_GONE {
        return Vec::new();
    }
    let watches = watched_upstreams::list(&skill.id).unwrap_or_else(|err| {
        log::warn!("could not read the watched upstreams of {}: {err}", skill.id);
        Vec::new()
    });
    let gone_urls: Vec<String> = [skill.source_ref_resolved.as_deref(), skill.source_ref.as_deref()]
        .into_iter()
        .flatten()
        .map(normalized_url)
        .collect();
    let gone_subpath = normalized_subpath(skill.source_subpath.as_deref());
    let gone_branch = normalized_branch(skill.source_branch.as_deref());
    watches
        .into_iter()
        .filter(|watch| git_fetcher::validate_git_url(&watch.git_url).is_ok())
        .filter(|watch| {
            let is_gone_location = gone_urls.contains(&normalized_url(&watch.git_url))
                && normalized_subpath(watch.subpath.as_deref()) == gone_subpath
                && normalized_branch(watch.branch.as_deref()) == gone_branch;
            !is_gone_location
        })
        .collect()
}

/// A Git URL as compared for sameness: `…/repo`, `…/repo/` and `…/repo.git`
/// name one repository.
fn normalized_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    url.strip_suffix(".git").unwrap_or(url).trim_end_matches('/').to_string()
}

/// A subpath as compared for sameness: Windows installs store `\`, and the
/// repository root may be spelled as no path or an empty one.
fn normalized_subpath(subpath: Option<&str>) -> Option<String> {
    let subpath = subpath?.replace('\\', "/");
    let subpath = subpath.trim_matches('/');
    (!subpath.is_empty()).then(|| subpath.to_string())
}

fn normalized_branch(branch: Option<&str>) -> Option<&str> {
    branch.map(str::trim).filter(|branch| !branch.is_empty())
}

#[cfg(test)]
mod tests;
