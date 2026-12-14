//! What automatic update rounds remember from one round to the next
//! (sm-2eo.3), so that a round skips what cannot have changed.
//!
//! - **Held revisions.** When a round's update of a skill is held for the
//!   owner (removals or overwrites), the remote revision it was held at is
//!   kept, with why, in `.skills-manager/fork-auto-hold.<skill_id>.json`.
//!   While the remote is still at that revision, later rounds do not clone
//!   and stage the skill again: they count it as skipped. A new remote
//!   revision makes the next round try again. Manual updates never read the
//!   record. An owner's act forgets it: an update or merge that is applied,
//!   a pin, an install or reinstall, `skills set-source`, keeping the skill
//!   as local, resolving a sync conflict on it, and removing the skill. It is
//!   a fork file, so it syncs with the library: the library content that was
//!   held on one device is held on another.
//! - **Repository backoff.** When a round finds a repository unreachable
//!   (it records `source_unreachable`, sm-2eo.4), it asks that repository
//!   nothing more in the round, and later rounds wait 1h, 2h, 4h and so on,
//!   up to 24h, after each failure in a row. A check that reaches the
//!   repository resets the wait. Whether a repository can be reached depends
//!   on this device's network and credentials, so this state lives in
//!   `fork-auto-round.json` beside the database, not in the synced library.
//!   It names repositories without credentials.
//! - **The last round**: when it finished and what it counted, for the
//!   Health view (sm-2eo.7).
//!
//! None of it needs a migration.
//!
//! Source states come first. Every round passes over a skill whose source is
//! gone or unreachable until the owner acts
//! ([`source_state::skipped_by_rounds`]), so backoff decides only for the
//! skills of a failing repository that are not in one yet. When the wait is
//! over, one of them asks the repository again.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::fork_files::{self, ForkConcern};
use super::skill_auto_updater::RoundCounts;
use super::skill_store::{SkillRecord, SkillStore};
use super::update_outcome::UpdateOutcome;
use super::{central_repo, source_state};
use crate::commands::skills::{git_source_from_skill, UpdateSkillResult};

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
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
/// of it was held at the remote revision its last check found.
pub(crate) fn held_at_checked_remote(store: &SkillStore, skill_id: &str) -> bool {
    let Some(hold) = auto_hold(skill_id) else {
        return false;
    };
    let checked_remote = store
        .get_skill_by_id(skill_id)
        .ok()
        .flatten()
        .and_then(|skill| skill.remote_revision);
    checked_remote.as_deref() == Some(hold.remote_revision.as_str())
}

/// Remember that a round's update of `skill_id` was held, as `result`
/// reports it.
pub(crate) fn remember_hold(skill_id: &str, result: &UpdateSkillResult) {
    let Some(remote_revision) = result.skill.remote_revision.clone() else {
        return;
    };
    let hold = AutoHold {
        remote_revision,
        outcome: UpdateOutcome::from_git_update(result),
        held_at: now_ms(),
    };
    if let Err(err) = fork_files::write(ForkConcern::AutoHold, skill_id, &hold) {
        log::warn!("could not remember the automatic hold of {skill_id}; the next round tries it again: {err:#}");
    }
}

/// Forget the automatic hold of `skill_id`, because the owner acted on the
/// skill. Best effort: a record left behind only keeps rounds from trying
/// the skill until its remote moves, and a manual update still tries.
pub(crate) fn forget_hold(skill_id: &str) {
    if let Err(err) = fork_files::remove(ForkConcern::AutoHold, skill_id) {
        log::warn!("could not forget the automatic hold of {skill_id}: {err:#}");
    }
}

/// [`forget_hold`] for callers that already hold the repo lock.
pub(crate) fn forget_hold_unlocked(skill_id: &str) {
    if let Err(err) = fork_files::remove_unlocked(ForkConcern::AutoHold, skill_id) {
        log::warn!("could not forget the automatic hold of {skill_id}: {err:#}");
    }
}

// ── repository backoff and the last round ──

/// The wait after the first failure: the shortest interval rounds run at.
const FIRST_WAIT: Duration = Duration::from_secs(60 * 60);
/// The longest wait, however many failures in a row.
const MAX_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long rounds leave a repository alone after `failures` failures in a
/// row: [`FIRST_WAIT`], doubled for each failure after the first, up to
/// [`MAX_WAIT`].
fn wait_after(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1);
    FIRST_WAIT
        .saturating_mul(2u32.saturating_pow(doublings))
        .min(MAX_WAIT)
}

/// The repository `skill` is updated from, as backoff names it: its URL with
/// no credentials, query or fragment, and no trailing `/` or `.git`. `None`
/// for a skill that is not updated from a Git repository.
pub(crate) fn repository_of(skill: &SkillRecord) -> Option<String> {
    if !matches!(skill.source_type.as_str(), "git" | "skillssh") {
        return None;
    }
    let source = git_source_from_skill(skill).ok()?;
    let url = source_state::redacted_source(source.clone_url.trim());
    let url = url.trim_end_matches('/');
    Some(url.strip_suffix(".git").unwrap_or(url).to_string())
}

/// A repository that rounds could not reach lately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryBackoff {
    /// See [`repository_of`].
    pub repository: String,
    pub consecutive_failures: u32,
    /// Unix milliseconds of the last failure.
    pub last_failure_at: i64,
    /// Unix milliseconds before which rounds leave the repository alone.
    pub retry_after: i64,
}

/// The last automatic round that finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundSummary {
    /// Unix milliseconds.
    pub finished_at: i64,
    pub counts: RoundCounts,
    /// How often rounds are set to run, in seconds. `None` when they are
    /// off.
    pub interval_secs: Option<u64>,
    /// Unix milliseconds when the next round is due: `finished_at` plus the
    /// interval.
    pub next_due_at: Option<i64>,
}

/// The repositories rounds are backing off from or failed to reach, as the
/// last round left them.
pub fn repository_backoffs() -> Vec<RepositoryBackoff> {
    load_state().repositories
}

/// The last automatic round that finished, if any did.
pub fn last_round() -> Option<RoundSummary> {
    load_state().last_round
}

const STATE_FILE: &str = "fork-auto-round.json";

/// Beside the database, outside the synced library.
fn state_path() -> PathBuf {
    central_repo::base_dir().join(STATE_FILE)
}

/// `fork-auto-round.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct RoundState {
    #[serde(default)]
    repositories: Vec<RepositoryBackoff>,
    #[serde(default)]
    last_round: Option<RoundSummary>,
}

impl RoundState {
    fn backoff(&self, repository: &str) -> Option<&RepositoryBackoff> {
        self.repositories
            .iter()
            .find(|backoff| backoff.repository == repository)
    }

    fn is_waiting(&self, repository: &str, now: i64) -> bool {
        self.backoff(repository)
            .is_some_and(|backoff| now < backoff.retry_after)
    }

    fn record_failure(&mut self, repository: String, now: i64) {
        let failures = self
            .backoff(&repository)
            .map_or(0, |backoff| backoff.consecutive_failures)
            .saturating_add(1);
        let wait = i64::try_from(wait_after(failures).as_millis()).unwrap_or(i64::MAX);
        let backoff = RepositoryBackoff {
            repository,
            consecutive_failures: failures,
            last_failure_at: now,
            retry_after: now.saturating_add(wait),
        };
        match self
            .repositories
            .iter_mut()
            .find(|entry| entry.repository == backoff.repository)
        {
            Some(entry) => *entry = backoff,
            None => self.repositories.push(backoff),
        }
    }

    fn record_success(&mut self, repository: &str) {
        self.repositories
            .retain(|backoff| backoff.repository != repository);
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

/// What one round reads and leaves of the repository backoff. Saved, with
/// the round's summary, when the round finishes.
pub(crate) struct RoundMemory {
    state: RoundState,
}

impl RoundMemory {
    pub(crate) fn load() -> Self {
        Self {
            state: load_state(),
        }
    }

    /// Whether rounds leave `skill`'s repository alone for now.
    pub(crate) fn backing_off(&self, skill: &SkillRecord) -> bool {
        repository_of(skill).is_some_and(|repository| self.state.is_waiting(&repository, now_ms()))
    }

    /// Note what a check or update that contacted `skill`'s repository
    /// recorded for the skill: `source_unreachable` is a failure, and any
    /// other status means the repository answered.
    pub(crate) fn note_contact(&mut self, skill: &SkillRecord, update_status: &str) {
        let Some(repository) = repository_of(skill) else {
            return;
        };
        if update_status == source_state::SOURCE_UNREACHABLE {
            self.state.record_failure(repository, now_ms());
        } else {
            self.state.record_success(&repository);
        }
    }

    /// Save the backoff and the summary of the round that counted `counts`.
    /// `interval` is how often rounds are set to run.
    pub(crate) fn finish(mut self, counts: RoundCounts, interval: Option<Duration>) {
        let finished_at = now_ms();
        let interval_ms = interval.and_then(|interval| i64::try_from(interval.as_millis()).ok());
        self.state.last_round = Some(RoundSummary {
            finished_at,
            counts,
            interval_secs: interval.map(|interval| interval.as_secs()),
            next_due_at: interval_ms.map(|interval_ms| finished_at.saturating_add(interval_ms)),
        });
        if let Err(err) = save_state(&self.state) {
            log::warn!("could not save what this round found about repositories: {err:#}");
        }
    }
}

#[cfg(test)]
mod tests;
