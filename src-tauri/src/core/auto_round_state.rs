//! What automatic update rounds remember from one round to the next
//! (sm-2eo.3), so that a round skips what cannot have changed.
//!
//! - **Held revisions.** When a round's update of a skill is held for the
//!   owner (removals or overwrites), the remote revision it was held at is
//!   kept, with why, in `.skills-manager/fork-auto-hold.<skill_id>.json`,
//!   together with what the skill was installed from and the library copy
//!   and baseline the hold was decided on. While the remote is still at that
//!   revision, later rounds do not clone and stage the skill again: they
//!   count it as skipped. A new remote revision makes the next round try
//!   again, and so does a new source or installed revision, a library copy
//!   or baseline that changed (a pull that put the local edit back, say: the
//!   reindex after it forgets the hold at once). Manual updates never read
//!   the record. An owner's act forgets it: an update or
//!   merge that is applied, a pin or an unpin, an install or reinstall,
//!   `skills set-source`, keeping the skill as local, resolving a sync
//!   conflict on it, and removing the skill. The update itself remembers the
//!   hold as it decides on it, under the repo lock, at the remote revision it
//!   staged, and only for a round's attempt during which none of those came
//!   (this device counts them). A round forgets the hold of a skill that is
//!   up to date. It is a fork file, so it syncs with
//!   the library: the library content that was held on one device is held on
//!   another, whatever its system.
//! - **Repository backoff.** A remote read that cannot reach a repository,
//!   or that finds its host failing with a server error, counts against the
//!   repository; `git_fetcher` notes every read's outcome here, whoever
//!   asked. Rounds then ask that repository nothing more in the round, and
//!   later rounds wait 1h, 2h, 4h and so on, up to 24h, after each failure in
//!   a row. During the wait no automatic read asks it: its skills and
//!   watched upstreams count as skipped. Any read that reaches the repository
//!   ends the wait, a manual check or update included. Once the refs
//!   answered and the objects did not come (a clone, or the fetch that
//!   compares a subdirectory), only a transfer that goes through ends it: a
//!   read of the refs alone does not, nor does a failure of the refs before
//!   objects come again. Whether a repository
//!   can be reached depends on this device's network and credentials, so this
//!   state lives in `fork-auto-round.json` beside the database, not in the
//!   synced library. It names repositories without credentials, query or
//!   fragment, and tells them apart by a hash of what routes a fetch.
//! - **The last round**: when it finished and what it counted, for the
//!   Health view (sm-2eo.7).
//!
//! None of it needs a migration.
//!
//! Source states come first. Every round passes over a skill whose source is
//! gone or unreachable until the owner acts
//! ([`source_state::skipped_by_rounds`]). So when a wait is over and no skill
//! a round checks is from that repository, the round asks the repository
//! itself, once ([`due_probes`]), and asks for the objects of a ref it still
//! has as well when objects failed to come. The answer moves the backoff on
//! or ends it, and an answer that settles nothing begins the wait again; it
//! changes no skill: ending `source_unreachable` stays the owner's act. Once
//! the repository answered, rounds ask it nothing more until it fails again
//! or one of its skills is found unreachable again.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::fork_files::{self, ForkConcern};
use super::git_fetcher::RemoteRef;
use super::repo_lock::RepoLock;
use super::skill_auto_updater::{self, RoundCounts};
use super::skill_store::{SkillRecord, SkillStore};
use super::source_state;
use super::update_outcome::UpdateOutcome;
use super::{backup_health, baseline, central_repo, git_fetcher, pinning, sync_metadata};
use crate::commands::skills::{git_source_from_skill, PendingRemoval};

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

// ── held revisions ──

/// Why, and at which remote revision, a round's update of a skill was held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoHold {
    pub remote_revision: String,
    /// The held outcome: `held_removals`, `held_overwrites` or
    /// `held_merge_conflict`.
    pub outcome: UpdateOutcome,
    /// Unix milliseconds of the attempt.
    pub held_at: i64,
    /// The source the skill was installed from: a hash of its repository,
    /// branch and subpath ([`source_key`]).
    #[serde(default)]
    pub source_key: String,
    /// The revision the skill was installed at.
    #[serde(default)]
    pub installed_revision: Option<String>,
    /// The library copy the update was held for, as
    /// [`library_copy_hash`] hashes it. `None` in a hold from before holds
    /// kept it, or when it could not be read.
    #[serde(default)]
    pub local_content_hash: Option<String>,
    /// The baseline the library copy was compared with, as
    /// [`baseline_digest`] digests it. `None` when the skill had none, and in
    /// a hold from before holds kept it.
    #[serde(default)]
    pub baseline_digest: Option<String>,
    /// Whether a manual update decided it, not a round. Rounds pass over the
    /// skill at that revision all the same (sm-2eo.7).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual: bool,
}

impl AutoHold {
    /// The hold of `skill`'s update at `remote_revision`, decided now, on the
    /// library copy and baseline as they are.
    fn decided(
        skill: &SkillRecord,
        source_key: String,
        remote_revision: &str,
        outcome: UpdateOutcome,
    ) -> Self {
        Self {
            remote_revision: remote_revision.to_string(),
            outcome,
            held_at: now_ms(),
            source_key,
            installed_revision: skill.source_revision.clone(),
            local_content_hash: library_copy_hash(skill),
            baseline_digest: baseline_digest(&skill.id),
            manual: false,
        }
    }

    /// Whether the hold is about `skill` as installed now: the same source,
    /// at the same installed revision, and the library copy and baseline it
    /// was decided on. A pull can change those two: another device put the
    /// local edit back as upstream had it, say, or took the update.
    fn binds(&self, skill: &SkillRecord) -> bool {
        source_key(skill).as_deref() == Some(self.source_key.as_str())
            && skill.source_revision == self.installed_revision
            && self.holds_library_copy(skill)
    }

    /// Whether `skill`'s library copy and baseline are those the hold was
    /// decided on. A hold from before holds kept them can tell one case
    /// only: a library copy that matches its baseline has no local edit left
    /// to hold.
    fn holds_library_copy(&self, skill: &SkillRecord) -> bool {
        match &self.local_content_hash {
            Some(held) => {
                library_copy_hash(skill).as_ref() == Some(held)
                    && baseline_digest(&skill.id) == self.baseline_digest
            }
            None => !matches_baseline(skill),
        }
    }
}

/// A hash of `skill`'s library copy that is the same on every device the
/// library syncs to, whatever its system. It covers the files a baseline
/// does, those in dependency directories included, as
/// [`baseline::manifest_of`] lists them: each path with `/` between its
/// parts, and each content with CRLF folded to LF. No mode bits, which only
/// Unix has. `None` when the copy cannot be read or has no file.
///
/// Not `content_hash::hash_directory_eol_insensitive`: that leaves out
/// dependency directories, and reads the executable bit on Unix only.
fn library_copy_hash(skill: &SkillRecord) -> Option<String> {
    let mut files = baseline::manifest_of(Path::new(&skill.central_path)).ok()?;
    if files.is_empty() {
        return None;
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut hasher = Sha256::new();
    for file in &files {
        hasher.update((file.path.len() as u64).to_le_bytes());
        hasher.update(file.path.as_bytes());
        hasher.update(file.sha256.as_bytes());
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// A digest of `skill_id`'s baseline: its revision and its files. `None`
/// when it has none or it cannot be read.
fn baseline_digest(skill_id: &str) -> Option<String> {
    let baseline = baseline::load(skill_id).ok().flatten()?;
    let mut files: Vec<String> = baseline
        .files
        .iter()
        .map(|file| format!("{}\0{}", file.path, file.sha256))
        .collect();
    files.sort();
    let digested = format!("{}\n{}", baseline.revision, files.join("\n"));
    Some(format!("{:x}", Sha256::digest(digested.as_bytes())))
}

/// Whether `skill`'s library copy has no file that differs from its
/// baseline. `false` with no baseline, or a copy that cannot be read.
fn matches_baseline(skill: &SkillRecord) -> bool {
    let Some(baseline) = baseline::load(&skill.id).ok().flatten() else {
        return false;
    };
    baseline::manifest_of(Path::new(&skill.central_path))
        .is_ok_and(|current| baseline::differing_paths(&baseline.files, &current).is_empty())
}

/// What `skill` is updated from, as a hash of its repository (without
/// credentials), branch and subpath. `None` for a skill that is not updated
/// from a Git repository.
fn source_key(skill: &SkillRecord) -> Option<String> {
    let repository = repository_of(skill)?;
    let source = git_source_from_skill(skill).ok()?;
    let subpath = source.subpath.unwrap_or_default().replace('\\', "/");
    let bound = format!(
        "{}\n{}\n{}",
        repository.key,
        source.branch.unwrap_or_default(),
        subpath.trim_matches('/')
    );
    Some(format!("{:x}", Sha256::digest(bound.as_bytes())))
}

/// The hold a round recorded for `skill_id`, if any. An unreadable record
/// reads as none: the next round tries the update again, which holds again
/// rather than replace local edits.
pub fn auto_hold(skill_id: &str) -> Option<AutoHold> {
    fork_files::read(ForkConcern::AutoHold, skill_id).unwrap_or_else(|err| {
        log::warn!("unreadable automatic hold of {skill_id}: {err:#}");
        None
    })
}

/// Whether a round may pass over updating `skill_id`: a round's last update
/// of it was held at the remote revision its last check found. A hold whose
/// skill has since been installed from another source or at another
/// revision is stale: it is forgotten, and the round tries the update.
pub(crate) fn held_at_checked_remote(store: &SkillStore, skill_id: &str) -> bool {
    let Some(hold) = auto_hold(skill_id) else {
        return false;
    };
    let Some(skill) = store.get_skill_by_id(skill_id).ok().flatten() else {
        return false;
    };
    if !hold.binds(&skill) {
        forget_stale_hold(store, skill_id);
        return false;
    }
    skill.remote_revision.as_deref() == Some(hold.remote_revision.as_str())
}

/// The hold a round recorded for `skill`, if it is still about the skill as
/// installed now ([`AutoHold::binds`]). Reads only: a stale hold is left for
/// the next round to forget (sm-2eo.7).
pub(crate) fn current_hold(skill: &SkillRecord) -> Option<AutoHold> {
    auto_hold(&skill.id).filter(|hold| hold.binds(skill))
}

/// Forget the hold of `skill_id` if, under the repo lock, it is still stale.
fn forget_stale_hold(store: &SkillStore, skill_id: &str) {
    let _lock = match RepoLock::acquire_foreground("forget stale automatic hold") {
        Ok(lock) => lock,
        Err(err) => {
            log::warn!("could not forget the stale automatic hold of {skill_id}: {err:#}");
            return;
        }
    };
    let skill = store.get_skill_by_id(skill_id).ok().flatten();
    let stale = auto_hold(skill_id)
        .zip(skill)
        .is_some_and(|(hold, skill)| !hold.binds(&skill));
    if stale {
        forget_hold_unlocked(skill_id);
    }
}

thread_local! {
    /// The automatic round's update attempt this thread runs, if any: the
    /// skill, and its last owner's act when the attempt began.
    static AUTOMATIC_ATTEMPT: RefCell<Option<(String, u64)>> = const { RefCell::new(None) };
}

/// An automatic round's update attempt of one skill, for as long as this
/// lives. A hold the update decides on is remembered
/// ([`remember_hold_unlocked`]); a manual update's never is. A round runs on
/// one thread, its updates included.
pub(crate) struct AutomaticAttempt(());

impl AutomaticAttempt {
    pub(crate) fn begin(skill_id: &str) -> Self {
        let began = (skill_id.to_string(), last_owner_act(skill_id));
        AUTOMATIC_ATTEMPT.with(|attempt| *attempt.borrow_mut() = Some(began));
        Self(())
    }
}

impl Drop for AutomaticAttempt {
    fn drop(&mut self) {
        AUTOMATIC_ATTEMPT.with(|attempt| attempt.borrow_mut().take());
    }
}

/// Remember that the update of `skill` was held at `remote_revision`, the
/// revision it staged: for approval of `pending_removals`, or of overwrites
/// when there are none. Only for an automatic round's attempt
/// ([`AutomaticAttempt`]) during which no owner's act came (a pin undone by
/// an unpin included), and not while the skill is pinned.
///
/// The update calls this as it decides, with the repo lock held and `skill`,
/// as the attempt read it, still what the skill is bound to: no answer saved
/// since, the same source and installed revision.
pub(crate) fn remember_hold_unlocked(
    skill: &SkillRecord,
    remote_revision: &str,
    pending_removals: &[PendingRemoval],
) {
    let began = AUTOMATIC_ATTEMPT.with(|attempt| attempt.borrow().clone());
    let Some((_, owner_act_before)) = began.filter(|(skill_id, _)| *skill_id == skill.id) else {
        return;
    };
    let skill_id = skill.id.as_str();
    if last_owner_act(skill_id) != owner_act_before
        || pinning::holds_for(skill_id, &skill.source_type)
    {
        log::info!("skill auto-updater: the owner acted on {skill_id} while its update ran; its hold is not remembered");
        return;
    }
    let Some(source_key) = source_key(skill) else {
        return;
    };
    // One approval can cover both; the removals are the risk reported first.
    let outcome = if pending_removals.is_empty() {
        UpdateOutcome::HeldOverwrites
    } else {
        UpdateOutcome::HeldRemovals
    };
    let hold = AutoHold::decided(skill, source_key, remote_revision, outcome);
    if let Err(err) = fork_files::write_unlocked(ForkConcern::AutoHold, skill_id, &hold) {
        log::warn!("could not remember the automatic hold of {skill_id}; the next round tries it again: {err:#}");
    }
}

/// Remember that a manual update of `skill` was held at `remote_revision`,
/// so that rounds pass over it at that revision as over their own holds,
/// from the first round on (sm-2eo.7). Not for an automatic round's attempt,
/// which [`remember_hold_unlocked`] answers for, nor while the skill is
/// pinned, nor over a hold already on record that binds the skill at that
/// revision: the round's own stays.
///
/// The update calls this as it decides, with the repo lock held and `skill`
/// as the attempt read it, still what the skill is bound to. A pin, an
/// unpin, or an update taken since all take that lock too, so none comes
/// between the decision and this record; one that comes after forgets it,
/// or leaves it bound to an install that is no longer there.
pub(crate) fn remember_manual_hold_unlocked(
    skill: &SkillRecord,
    remote_revision: &str,
    pending_removals: &[PendingRemoval],
) {
    let outcome = if pending_removals.is_empty() {
        UpdateOutcome::HeldOverwrites
    } else {
        UpdateOutcome::HeldRemovals
    };
    remember_manual_outcome_unlocked(skill, remote_revision, outcome);
}

/// [`remember_manual_hold_unlocked`] for a manual update that merged local
/// changes onto `target_revision` and held over conflicts: rounds never
/// stage their own update over the merge that waits for the owner. Ending
/// the merge forgets it as any owner's act does: resolving it and taking
/// the update, dropping it with a source found gone, or aborting it.
pub(crate) fn remember_manual_merge_hold_unlocked(skill: &SkillRecord, target_revision: &str) {
    remember_manual_outcome_unlocked(skill, target_revision, UpdateOutcome::HeldMergeConflict);
}

fn remember_manual_outcome_unlocked(
    skill: &SkillRecord,
    remote_revision: &str,
    outcome: UpdateOutcome,
) {
    if AUTOMATIC_ATTEMPT.with(|attempt| attempt.borrow().is_some())
        || pinning::holds_for(&skill.id, &skill.source_type)
    {
        return;
    }
    let held_there = auto_hold(&skill.id)
        .is_some_and(|hold| hold.binds(skill) && hold.remote_revision == remote_revision);
    if held_there {
        return;
    }
    let Some(source_key) = source_key(skill) else {
        return;
    };
    let hold = AutoHold {
        manual: true,
        ..AutoHold::decided(skill, source_key, remote_revision, outcome)
    };
    if let Err(err) = fork_files::write_unlocked(ForkConcern::AutoHold, &skill.id, &hold) {
        log::warn!(
            "could not remember the manual hold of {}; the next round tries it: {err:#}",
            skill.id
        );
    }
}

/// Forget the automatic hold of `skill_id`, because the owner acted on the
/// skill, and count the act, so that no automatic attempt that began before
/// it remembers a hold. Call with the repo lock held, as part of that act.
/// Best effort: a record left behind only keeps rounds from trying the
/// skill until its remote moves, and a manual update still tries.
pub(crate) fn forget_hold_unlocked(skill_id: &str) {
    if let Err(err) = fork_files::remove_unlocked(ForkConcern::AutoHold, skill_id) {
        log::warn!("could not forget the automatic hold of {skill_id}: {err:#}");
    }
    if may_save_state() {
        change_state(|state| {
            state.owner_acts = state.owner_acts.saturating_add(1);
            state
                .last_owner_act
                .insert(skill_id.to_string(), state.owner_acts);
            true
        });
    }
}

/// Which owner's act on this device was the last on `skill_id`, numbered
/// across all skills; 0 for none on record. Only acts that forget the
/// automatic hold count; see [`forget_hold_unlocked`].
fn last_owner_act(skill_id: &str) -> u64 {
    load_state()
        .last_owner_act
        .get(skill_id)
        .copied()
        .unwrap_or(0)
}

/// Forget the holds a pull made stale, as a reindex finds the library after
/// it: the hold of a skill no longer in the library, and one whose library
/// copy or baseline is no longer what it was decided on
/// ([`AutoHold::holds_library_copy`]): another device put the local edit back
/// as upstream had it, say, or took the update. The next round then tries
/// the update. Other holds stay as they are, and so does their sync to other
/// devices. What source and revision a skill was installed from is each
/// device's own record, which a pull does not bring, so a round checks those
/// as it reads the hold ([`held_at_checked_remote`]). Call with the repo lock
/// held.
pub(crate) fn revalidate_holds_unlocked(store: &SkillStore) {
    for skill_id in held_skill_ids() {
        let Some(hold) = auto_hold(&skill_id) else {
            continue;
        };
        match store.get_skill_by_id(&skill_id) {
            // Gone from the library: nothing is left to hold, and no round
            // attempts the skill again.
            Ok(None) => {
                if let Err(err) = fork_files::remove_unlocked(ForkConcern::AutoHold, &skill_id) {
                    log::warn!("could not forget the automatic hold of {skill_id}: {err:#}");
                }
            }
            Ok(Some(skill)) if !hold.holds_library_copy(&skill) => forget_hold_unlocked(&skill_id),
            _ => {}
        }
    }
}

/// The skills an automatic hold is on record for.
fn held_skill_ids() -> Vec<String> {
    let prefix = format!("{}.", ForkConcern::AutoHold.stem());
    let Ok(entries) = fs::read_dir(sync_metadata::metadata_dir()) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter_map(|name| {
            let skill_id = name.strip_prefix(&prefix)?.strip_suffix(".json")?;
            Some(skill_id.to_string())
        })
        .filter(|skill_id| fork_files::path_for(ForkConcern::AutoHold, skill_id).is_ok())
        .collect()
}

/// Forget the holds of `skills` that are up to date: nothing is left to
/// hold. Every route that accepts an update forgets its skill's hold; this
/// catches one left from elsewhere (another device, an older build), which a
/// check of an up-to-date skill never reads.
pub(crate) fn forget_settled_holds(store: &SkillStore, skills: &[SkillRecord]) {
    let has_hold = |skill_id: &str| {
        fork_files::path_for(ForkConcern::AutoHold, skill_id).is_ok_and(|path| path.exists())
    };
    let settled: Vec<&str> = skills
        .iter()
        .filter(|skill| skill.update_status == "up_to_date" && has_hold(&skill.id))
        .map(|skill| skill.id.as_str())
        .collect();
    if settled.is_empty() {
        return;
    }
    let _lock = match RepoLock::acquire_foreground("forget settled automatic holds") {
        Ok(lock) => lock,
        Err(err) => {
            log::warn!("could not forget the automatic holds of up-to-date skills: {err:#}");
            return;
        }
    };
    for skill_id in settled {
        let still_up_to_date = store
            .get_skill_by_id(skill_id)
            .ok()
            .flatten()
            .is_some_and(|skill| skill.update_status == "up_to_date");
        if still_up_to_date {
            forget_hold_unlocked(skill_id);
        }
    }
}

// ── repositories ──

/// A repository, as backoff tells it apart and shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repository {
    /// A hash of what routes a fetch, so that destinations that look alike
    /// once shown (two SSH users on one host, two routes on one gateway) stay
    /// apart; see [`backup_health::endpoint_key`]. Never an http(s)
    /// credential.
    pub(crate) key: String,
    /// The URL with no credentials, user, query or fragment.
    pub(crate) display_url: String,
}

/// The repository `url` names. `…/repo`, `…/repo/` and `…/repo.git` are one
/// repository.
pub(crate) fn repository_for_url(url: &str) -> Repository {
    let url = url.trim();
    let (path, suffix) = url.split_at(url.find(['?', '#']).unwrap_or(url.len()));
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    Repository {
        key: backup_health::endpoint_key(&format!("{path}{suffix}")),
        // Shown without the query and fragment, which can carry a token in
        // an scp-like address as well as in a URL, and cut down as the
        // errors that name it are.
        display_url: git_fetcher::addresses_shown(path),
    }
}

/// The repository `skill` is updated from. `None` for a skill that is not
/// updated from a Git repository.
pub(crate) fn repository_of(skill: &SkillRecord) -> Option<Repository> {
    if !matches!(skill.source_type.as_str(), "git" | "skillssh") {
        return None;
    }
    let source = git_source_from_skill(skill).ok()?;
    Some(repository_for_url(&source.clone_url))
}

// ── repository backoff ──

/// The wait after the first failure: the shortest interval rounds run at.
const FIRST_WAIT: Duration = Duration::from_secs(60 * 60);
/// The longest wait, however many failures in a row.
const MAX_WAIT: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a repository no skill is updated from keeps its failures on
/// record after the last one: long enough to outlast the longest wait, so
/// that a watched upstream on it is still left alone.
const UNUSED_KEPT: Duration = MAX_WAIT.saturating_mul(2);

/// How long rounds leave a repository alone after `failures` failures in a
/// row: [`FIRST_WAIT`], doubled for each failure after the first, up to
/// [`MAX_WAIT`].
fn wait_after(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1);
    FIRST_WAIT
        .saturating_mul(2u32.saturating_pow(doublings))
        .min(MAX_WAIT)
}

/// What rounds know about a repository that a remote read failed to reach.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepositoryReachability {
    /// See [`Repository::key`].
    pub key: String,
    /// See [`Repository::display_url`].
    pub display_url: String,
    /// Failures in a row; 0 once the repository answered again.
    pub consecutive_failures: u32,
    /// Unix milliseconds of the last failure.
    pub last_failure_at: Option<i64>,
    /// Unix milliseconds before which automatic reads leave the repository
    /// alone. `None` once it answered again.
    pub retry_after: Option<i64>,
    /// Unix milliseconds of the last read that reached the repository since
    /// it first failed, and ended its failures; or of a probe's answer, if
    /// the repository had no entry before ([`Probe::run`]).
    pub last_success_at: Option<i64>,
    /// Whether a transfer failed since objects last came: the refs answered,
    /// the objects did not come. A read of the refs does not end such
    /// failures, and a failure of the refs leaves this set; a transfer that
    /// goes through ends them.
    pub failed_in_transfer: bool,
}

/// The repositories remote reads failed to reach lately, those that
/// answered again since, and those that answered a probe.
pub fn repositories() -> Vec<RepositoryReachability> {
    load_state().repositories
}

/// Whether automatic reads leave `skill`'s repository alone for now.
pub(crate) fn backing_off(skill: &SkillRecord) -> bool {
    repository_of(skill)
        .is_some_and(|repository| load_state().is_waiting(&repository.key, now_ms()))
}

/// Whether automatic reads leave the repository at `url` alone for now.
pub(crate) fn backing_off_url(url: &str) -> bool {
    load_state().is_waiting(&repository_for_url(url).key, now_ms())
}

/// What a remote read asked a repository for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Contact {
    /// Its refs: `ls-remote`, or the advertisement a fetch starts with.
    Refs,
    /// Objects, after its refs: a clone, or the subtree comparison's fetch.
    Transfer,
}

/// Note that a read of `url`'s refs reached the repository, whatever it
/// answered. It ends the repository's wait, whoever asked (a round, a manual
/// check or update, an install or a watched upstream), unless a transfer
/// from the repository failed since objects last came: see
/// [`note_transfer_succeeded`].
pub(crate) fn note_remote_reachable(url: &str) {
    note_success(url, Contact::Refs);
}

/// Note that a transfer of objects from `url` went through. It ends the
/// repository's wait and failures, a transfer's included.
pub(crate) fn note_transfer_succeeded(url: &str) {
    note_success(url, Contact::Transfer);
}

fn note_success(url: &str, contact: Contact) {
    super::remote_contacts::note_source_reached(url); // sm-2eo.7
    if !may_save_state() {
        return;
    }
    let key = repository_for_url(url).key;
    let now = now_ms();
    change_state(|state| state.record_success(&key, now, contact));
}

/// Note that a read of `url`'s refs failed with `message`. Only a failure
/// to reach the repository ([`source_state::is_unreachable`]) or a server
/// error at its host ([`source_state::is_service_outage`]) counts against
/// the repository. Anything else, a missing branch say, is about one skill.
pub(crate) fn note_remote_failure(url: &str, message: &str) {
    note_failure(url, message, Contact::Refs);
}

/// Note that a transfer of objects from `url` failed with `message`, after
/// its refs answered. It counts as [`note_remote_failure`] says, and only a
/// transfer that goes through ends it: the refs answered all along, and a
/// later failure of theirs does not mean objects came.
pub(crate) fn note_transfer_failure(url: &str, message: &str) {
    note_failure(url, message, Contact::Transfer);
}

fn note_failure(url: &str, message: &str, contact: Contact) {
    if !may_save_state()
        || !(source_state::is_unreachable(message) || source_state::is_service_outage(message))
    {
        return;
    }
    let repository = repository_for_url(url);
    let now = now_ms();
    change_state(|state| {
        state.record_failure(&repository, now, contact);
        true
    });
}

/// Tests save state only into a library they set up, never the developer's
/// own.
fn may_save_state() -> bool {
    #[cfg(test)]
    if !central_repo::base_dir_override_active() {
        return false;
    }
    true
}

/// A repository a round asks itself, once, because no skill it checks will.
pub(crate) struct Probe {
    url: String,
    branch: Option<String>,
}

impl Probe {
    /// Ask the repository for its refs. If a transfer from it failed since
    /// objects last came, ask for the objects of a ref it still has too
    /// ([`ref_to_ask_for`]): the refs answering ends no such failure, so
    /// without them the failures and the wait that is over would stay as they
    /// are, and every round would ask again. `git_fetcher` notes the outcome;
    /// no skill changes. An answer that settles nothing begins the wait again
    /// ([`RoundState::wait_again`]), and the refs answering a repository with
    /// no entry are remembered ([`RoundState::remember_first_answer`]).
    pub(crate) fn run(&self, proxy_url: Option<&str>) {
        let wants_objects = self.failed_in_transfer();
        let listed = git_fetcher::list_remote_refs(&self.url, proxy_url);
        let answered = listed.is_ok();
        let asked = listed.and_then(|refs| match ref_to_ask_for(&refs, self.branch.as_deref()) {
            Some(wanted) if wants_objects => {
                git_fetcher::fetch_ref_objects(&self.url, wanted, proxy_url)
            }
            _ => Ok(()),
        });
        let repository = repository_for_url(&self.url);
        if let Err(err) = asked {
            log::info!(
                "skill auto-updater: asked {} again: {err:#}",
                repository.display_url
            );
        }
        if may_save_state() {
            let now = now_ms();
            change_state(|state| {
                let remembered = answered && state.remember_first_answer(&repository, now);
                let waits_again = state.wait_again(&repository.key, now);
                remembered || waits_again
            });
        }
    }

    fn failed_in_transfer(&self) -> bool {
        let key = repository_for_url(&self.url).key;
        load_state()
            .entry(&key)
            .is_some_and(|entry| entry.failed_in_transfer)
    }
}

/// The ref whose objects a probe asks for: the skill's branch or tag while
/// the repository still has it, else its default branch (`HEAD`), else its
/// first branch or tag. `None` when it has none of those.
fn ref_to_ask_for<'a>(refs: &'a [RemoteRef], branch: Option<&str>) -> Option<&'a RemoteRef> {
    let named = |name: &str| refs.iter().find(|remote_ref| remote_ref.name == name);
    let first_branch_or_tag = || {
        refs.iter().find(|remote_ref| {
            let name = remote_ref.name.as_str();
            (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
                && !name.ends_with("^{}")
        })
    };
    branch
        .into_iter()
        .flat_map(|branch| {
            [
                format!("refs/heads/{branch}"),
                format!("refs/tags/{branch}"),
            ]
        })
        .chain(["HEAD".to_string()])
        .find_map(|name| named(&name))
        .or_else(first_branch_or_tag)
}

/// The repositories a round asks after its skills, once each: those whose
/// skills `skills` all leave out of the round, being in a source state, and
/// whose wait is over, while the repository failed lately or one of the
/// skills was found unreachable since it last answered
/// ([`RoundState::is_due_for_probe`]). Plan it before the round checks any
/// skill, so that a skill the round finds unreachable does not get its
/// repository asked twice.
pub(crate) fn due_probes(skills: &[SkillRecord]) -> Vec<Probe> {
    let checked: HashSet<String> = skills
        .iter()
        .filter(|skill| !source_state::skipped_by_rounds(skill))
        .filter_map(repository_of)
        .map(|repository| repository.key)
        .collect();
    // Per repository: one of its skills to ask about, and when the last of
    // them found unreachable was checked, if any is.
    let mut passed_over: BTreeMap<String, (Probe, Option<i64>)> = BTreeMap::new();
    for skill in skills
        .iter()
        .filter(|skill| source_state::skipped_by_rounds(skill))
    {
        let (Some(repository), Ok(source)) = (repository_of(skill), git_source_from_skill(skill))
        else {
            continue;
        };
        if checked.contains(&repository.key) {
            continue;
        }
        let (_, last_found_unreachable) = passed_over.entry(repository.key).or_insert_with(|| {
            let probe = Probe {
                url: source.clone_url,
                branch: source.branch,
            };
            (probe, None)
        });
        if skill.update_status == source_state::SOURCE_UNREACHABLE {
            let checked_at = skill.last_checked_at.unwrap_or(0);
            *last_found_unreachable = (*last_found_unreachable).max(Some(checked_at));
        }
    }
    let state = load_state();
    let now = now_ms();
    passed_over
        .into_iter()
        .filter(|(key, (_, last_found_unreachable))| {
            state.is_due_for_probe(key, *last_found_unreachable, now)
        })
        .map(|(_, (probe, _))| probe)
        .collect()
}

// ── the last round ──

/// The last automatic round that finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundSummary {
    /// Unix milliseconds.
    pub finished_at: i64,
    pub counts: RoundCounts,
    /// How often rounds were set to run when it finished, in seconds. `None`
    /// when they were off.
    pub interval_secs: Option<u64>,
    /// Unix milliseconds when the next round is due, as rounds are set now;
    /// see [`skill_auto_updater::next_due_at`]. Worked out when read, never
    /// saved.
    #[serde(skip)]
    pub next_due_at: Option<i64>,
}

/// The last automatic round that finished, if any did.
pub fn last_round(store: &SkillStore) -> Option<RoundSummary> {
    let mut summary = load_state().last_round?;
    summary.next_due_at = skill_auto_updater::next_due_at(store, summary.finished_at);
    Some(summary)
}

/// Save the summary of the round that counted `counts` over `skills`, and
/// forget what it no longer needs to know: repositories no skill is updated
/// from that answered again, or failed long ago, and the owner's acts on
/// skills no longer in the library. `interval` is how often rounds are set
/// to run.
pub(crate) fn finish_round(
    skills: &[SkillRecord],
    counts: RoundCounts,
    interval: Option<Duration>,
) {
    let used: HashSet<String> = skills
        .iter()
        .filter_map(repository_of)
        .map(|repository| repository.key)
        .collect();
    let in_library: HashSet<&str> = skills.iter().map(|skill| skill.id.as_str()).collect();
    let summary = RoundSummary {
        finished_at: now_ms(),
        counts,
        interval_secs: interval.map(|interval| interval.as_secs()),
        next_due_at: None,
    };
    change_state(|state| {
        state.forget_unused(&used, summary.finished_at);
        state
            .last_owner_act
            .retain(|skill_id, _| in_library.contains(skill_id.as_str()));
        state.last_round = Some(summary);
        true
    });
}

// ── fork-auto-round.json ──

const STATE_FILE: &str = "fork-auto-round.json";
/// Locked while the desktop app or the CLI changes [`STATE_FILE`].
const STATE_LOCK_FILE: &str = "fork-auto-round.lock";

/// Beside the database, outside the synced library.
fn state_path() -> PathBuf {
    central_repo::base_dir().join(STATE_FILE)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RoundState {
    #[serde(default)]
    repositories: Vec<RepositoryReachability>,
    #[serde(default)]
    last_round: Option<RoundSummary>,
    /// How many owner's acts were counted on this device; see
    /// [`forget_hold_unlocked`].
    #[serde(default)]
    owner_acts: u64,
    /// Per skill, the number of the last of them that was on it. Never
    /// reused, so a skill's number cannot come back to an earlier value.
    #[serde(default)]
    last_owner_act: BTreeMap<String, u64>,
}

impl RoundState {
    fn entry(&self, key: &str) -> Option<&RepositoryReachability> {
        self.repositories.iter().find(|entry| entry.key == key)
    }

    fn is_waiting(&self, key: &str, now: i64) -> bool {
        self.entry(key)
            .and_then(|entry| entry.retry_after)
            .is_some_and(|retry_after| now < retry_after)
    }

    fn is_failing(&self, key: &str) -> bool {
        self.entry(key)
            .is_some_and(|entry| entry.consecutive_failures > 0)
    }

    /// Whether a round asks a repository no skill it checks is from: not
    /// during its wait; when it failed lately; and else only if one of its
    /// skills was found unreachable, by the check at `last_found_unreachable`,
    /// since the repository last answered. Once it answered after that, there
    /// is nothing left to learn by asking until a skill is found unreachable
    /// again, or the repository fails.
    fn is_due_for_probe(&self, key: &str, last_found_unreachable: Option<i64>, now: i64) -> bool {
        if self.is_waiting(key, now) {
            return false;
        }
        if self.is_failing(key) {
            return true;
        }
        let answered_since = |found: i64| {
            self.entry(key)
                .and_then(|entry| entry.last_success_at)
                .is_some_and(|answered| answered >= found)
        };
        last_found_unreachable.is_some_and(|found| !answered_since(found))
    }

    /// A failure during the wait does not lengthen it: rounds ask nothing
    /// then, so it came from a read someone asked for, and the wait is
    /// counted in automatic attempts.
    fn record_failure(&mut self, repository: &Repository, now: i64, contact: Contact) {
        let waiting = self.is_waiting(&repository.key, now);
        let index = match self
            .repositories
            .iter()
            .position(|entry| entry.key == repository.key)
        {
            Some(index) => index,
            None => {
                self.repositories.push(RepositoryReachability {
                    key: repository.key.clone(),
                    ..RepositoryReachability::default()
                });
                self.repositories.len() - 1
            }
        };
        let entry = &mut self.repositories[index];
        entry.display_url = repository.display_url.clone();
        entry.last_failure_at = Some(now);
        // A failure of the refs after one of a transfer keeps it outstanding:
        // no objects came between them.
        entry.failed_in_transfer |= contact == Contact::Transfer;
        if !waiting {
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            entry.retry_after =
                Some(now.saturating_add(millis(wait_after(entry.consecutive_failures))));
        }
    }

    /// Whether anything changed: a repository with no failure on record has
    /// nothing to note, and nor does one whose objects failed to come since
    /// they last did, when only its refs answered.
    fn record_success(&mut self, key: &str, now: i64, contact: Contact) -> bool {
        let Some(entry) = self.repositories.iter_mut().find(|entry| entry.key == key) else {
            return false;
        };
        if entry.failed_in_transfer && contact == Contact::Refs {
            return false;
        }
        entry.consecutive_failures = 0;
        entry.retry_after = None;
        entry.last_success_at = Some(now);
        entry.failed_in_transfer = false;
        true
    }

    /// Begin again the wait of a repository that is still failing and whose
    /// wait is over, as long a wait as after its last failure. A probe whose
    /// answer settles nothing does this: there was no ref to ask objects for,
    /// or the error was about neither the repository nor its host. Without a
    /// wait, every round would ask again. Whether anything changed.
    fn wait_again(&mut self, key: &str, now: i64) -> bool {
        if !self.is_failing(key) || self.is_waiting(key, now) {
            return false;
        }
        let Some(entry) = self.repositories.iter_mut().find(|entry| entry.key == key) else {
            return false;
        };
        entry.retry_after =
            Some(now.saturating_add(millis(wait_after(entry.consecutive_failures))));
        true
    }

    /// Note that `repository`, which has no entry, answered a probe at `now`.
    /// A probe is planned for one with no entry when a skill of it was found
    /// unreachable before rounds kept any (in an older build's library, say);
    /// without the answer on record, every round would ask again. Other reads
    /// that a repository answers keep no entry for it. Whether anything
    /// changed.
    fn remember_first_answer(&mut self, repository: &Repository, now: i64) -> bool {
        if self.entry(&repository.key).is_some() {
            return false;
        }
        self.repositories.push(RepositoryReachability {
            key: repository.key.clone(),
            display_url: repository.display_url.clone(),
            last_success_at: Some(now),
            ..RepositoryReachability::default()
        });
        true
    }

    /// Keep the repositories in `used`, and those still failing that failed
    /// within [`UNUSED_KEPT`] of `now`.
    fn forget_unused(&mut self, used: &HashSet<String>, now: i64) {
        let kept_since = now.saturating_sub(millis(UNUSED_KEPT));
        self.repositories.retain(|entry| {
            let recently_failing = entry.consecutive_failures > 0
                && entry.last_failure_at.is_some_and(|at| at >= kept_since);
            used.contains(&entry.key) || recently_failing
        });
    }
}

/// Serializes this process's changes to the file; [`StateFileLock`]
/// serializes them with the other process's, the desktop app's or the CLI's.
static STATE_LOCK: Mutex<()> = Mutex::new(());

/// Load the state, let `change` change it, and save it when `change` says
/// it changed anything. Every change is made to the file as it is now, so
/// none overwrites another's, in this process or another. Nothing slow may
/// run in `change`: both locks are held.
fn change_state(change: impl FnOnce(&mut RoundState) -> bool) {
    let _guard = STATE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _file_lock = match StateFileLock::acquire() {
        Ok(lock) => lock,
        Err(err) => {
            log::warn!("could not lock what automatic rounds know about repositories: {err:#}");
            return;
        }
    };
    let mut state = load_state();
    if !change(&mut state) {
        return;
    }
    if let Err(err) = save_state(&state) {
        log::warn!("could not save what automatic rounds know about repositories: {err:#}");
    }
}

/// An exclusive lock on [`STATE_LOCK_FILE`], held from reading the state to
/// replacing it. It waits for another process's change to finish, which
/// takes no longer than writing a small file.
struct StateFileLock(fs::File);

impl StateFileLock {
    fn acquire() -> io::Result<Self> {
        let base = central_repo::base_dir();
        fs::create_dir_all(&base)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(base.join(STATE_LOCK_FILE))?;
        file.lock_exclusive()?;
        Ok(Self(file))
    }
}

impl Drop for StateFileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// An unreadable file reads as empty: rounds then ask every repository,
/// which is what they did before there was backoff.
fn load_state() -> RoundState {
    let path = state_path();
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return RoundState::default(),
        Err(err) => {
            log::warn!("could not read {}: {err}", path.display());
            return RoundState::default();
        }
    };
    serde_json::from_slice(&raw).unwrap_or_else(|err| {
        log::warn!("unreadable {}: {err}", path.display());
        RoundState::default()
    })
}

/// Written to a temporary file and renamed into place, so a reader never
/// sees half of it.
fn save_state(state: &RoundState) -> anyhow::Result<()> {
    let path = state_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::now_v7()));
    fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
