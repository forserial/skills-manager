//! One report of whether anything needs the owner (sm-2eo.7). Fork-only.
//!
//! `skills-manager-cli health` and the desktop app's Health panel both render
//! [`build`]'s report, so they cannot disagree. It reads what is on record and
//! asks no remote anything; [`check_and_build`] checks the skill sources and
//! the backup remote first.
//!
//! The report has four parts:
//!
//! - **Updates.** Every skill in one state, counted per state. The states that
//!   need the owner carry the names of [`UpdateOutcome`]: a held update, a
//!   source that is gone or unreachable, a failed check or update. Those skills
//!   are grouped by source repository and cause, so twelve skills from one
//!   unreachable repository failing the same way are one group with its
//!   error stated once. A pinned skill is the owner's act already (owner's
//!   decision 2): it counts as pinned, as `skills update` reports it, and a
//!   source state beside its pin is listed apart.
//! - **Backup.** The backup status as the Backup page and banner read it
//!   (sm-2eo.5, sm-2eo.6). It needs the owner when a backup is set up and its
//!   last push failed, its pushes have nowhere to land, its state cannot be
//!   read, or a check could not reach it; never when none is set up.
//! - **Remotes.** The backup remote's fetch and push addresses and each
//!   repository skills come from, with the last successful contact
//!   (`remote_contacts`) and any backoff.
//! - **Automatic rounds.** How rounds are set, the last one's counts, and when
//!   the next is due (`auto_round_state`).
//!
//! Every URL and error in it is cut free of credentials, user parts, queries
//! and fragments, in URLs and in git's scp-like addresses alike
//! (`git_fetcher::addresses_shown`). A watched upstream is offered by its id,
//! so its address as kept is never shown.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Serialize;

use sha2::{Digest, Sha256};

use super::auto_round_state::{self, AutoHold, RepositoryReachability};
use super::backup_identity::{self, CredentialSource};
use super::error::{AppError, ErrorKind};
use super::git_fetcher::addresses_shown;
use super::local_only::LocalOnly;
use super::remote_contacts;
pub use super::remote_contacts::ContactScope;
use super::repo_lock::RepoLock;
use super::skill_auto_updater::{self, RoundCounts};
use super::skill_store::{SkillRecord, SkillStore};
use super::skill_update_merge::pending::PendingMerge;
use super::source_state;
use super::update_outcome::UpdateOutcome;
use super::watched_upstreams::WatchedUpstream;
use super::{
    audit_policy, baseline, central_repo, change_notes, git_backup, pinning, skill_update_merge,
};

#[derive(Debug, Clone, Serialize)]
pub struct HealthReport {
    /// When the report was put together (RFC 3339).
    pub generated_at: String,
    /// Whether the sources and the backup remote were checked first.
    pub checked: bool,
    /// Whether anything needs the owner: a group of skills, a check that
    /// could not be recorded, the backup, or the old library.
    pub needs_owner: bool,
    pub updates: UpdatesHealth,
    pub backup: BackupHealth,
    pub remotes: Vec<RemoteHealth>,
    pub automatic_rounds: AutomaticRounds,
    /// The old `~/.agent-skills` library, while taking it in is unfinished.
    pub legacy_adoption: Option<LegacyAdoptionHealth>,
    /// Non-alarming review summary of uncheckpointed local edits and
    /// unannotated git edits (sm-w5y.2). Informational only; never flips
    /// `needs_owner`.
    pub local_edits: LocalEditsHealthSummary,
}

/// Non-alarming review summary of local edits in the central library (sm-w5y.2).
///
/// `auto_backup` keeps committing/pushing edits for durability while this
/// bucket lets the owner review uncheckpointed local/import edits and
/// unannotated git edits without tripping broken-system health errors.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LocalEditsHealthSummary {
    /// `local` / `import` skills with a checkpoint baseline whose library files
    /// currently differ from that checkpoint.
    pub uncheckpointed_local_skills: Vec<LocalEditHealthItem>,
    /// `git` / `skillssh` skills with local changes where at least one changed
    /// file has no entry in `fork-notes.<id>.json`.
    pub unannotated_git_skills: Vec<LocalEditHealthItem>,
    /// Legacy `local` / `import` skills that do not yet have a checkpoint
    /// baseline (`LocalState::Untracked`).
    pub unseeded_local_count: usize,
    /// Pure SQLite count of `target_entries` awaiting Inbox review
    /// (`user_disposition == 'inbox'` and `ownership_class` in
    /// `agent_authored`, `vendor_bundled_edited`, `library_diverged`).
    /// Strictly informational; never triggers disk/network I/O or `needs_owner`.
    pub inbox_pending_count: usize,
}

/// One skill appearing in [`LocalEditsHealthSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalEditHealthItem {
    pub id: String,
    pub name: String,
    pub source_type: String,
    pub changed_file_count: usize,
    pub unannotated_file_count: usize,
    pub changed_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_note: Option<String>,
}

/// The old `~/.agent-skills` library is still being taken in (sm-2eo.7):
/// some of it is still there, or what names it is still to be rewritten.
/// Until it is all in, the startup reindex is not run.
#[derive(Debug, Clone, Serialize)]
pub struct LegacyAdoptionHealth {
    /// Where the old library is.
    pub legacy_root: String,
    /// The skills whose folder is still in it, by name.
    pub skills_left: Vec<String>,
}

/// The state a skill is in, as recorded. The states that need the owner
/// carry the names of the [`UpdateOutcome`] that leaves a skill in them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillState {
    UpToDate,
    UpdateAvailable,
    /// Not checked yet, or a check is running.
    Unknown,
    /// Nothing to check: a website snapshot, or a local skill with no source
    /// folder.
    Skipped,
    Pinned,
    HeldRemovals,
    HeldOverwrites,
    HeldMergeConflict,
    /// Held for the owner, but the row that said how is no longer kept.
    HeldBack,
    SourceGone,
    SourceUnreachable,
    Failed,
}

impl SkillState {
    pub const ALL: [SkillState; 12] = [
        Self::UpToDate,
        Self::UpdateAvailable,
        Self::Unknown,
        Self::Skipped,
        Self::Pinned,
        Self::HeldRemovals,
        Self::HeldOverwrites,
        Self::HeldMergeConflict,
        Self::HeldBack,
        Self::SourceGone,
        Self::SourceUnreachable,
        Self::Failed,
    ];

    /// The outcome that leaves a skill in this state, for the states that
    /// have one.
    pub fn outcome(self) -> Option<UpdateOutcome> {
        match self {
            Self::Pinned => Some(UpdateOutcome::Pinned),
            Self::Skipped => Some(UpdateOutcome::Skipped),
            Self::HeldRemovals => Some(UpdateOutcome::HeldRemovals),
            Self::HeldOverwrites => Some(UpdateOutcome::HeldOverwrites),
            Self::HeldMergeConflict => Some(UpdateOutcome::HeldMergeConflict),
            Self::SourceGone => Some(UpdateOutcome::SourceGone),
            Self::SourceUnreachable => Some(UpdateOutcome::SourceUnreachable),
            Self::Failed => Some(UpdateOutcome::Failed),
            Self::UpToDate | Self::UpdateAvailable | Self::Unknown | Self::HeldBack => None,
        }
    }

    pub fn needs_owner(self) -> bool {
        match self.outcome() {
            Some(outcome) => outcome.needs_owner(),
            None => self == Self::HeldBack,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::UpToDate => "up_to_date",
            Self::UpdateAvailable => "update_available",
            Self::Unknown => "unknown",
            Self::Skipped => "skipped",
            Self::Pinned => "pinned",
            Self::HeldRemovals => "held_removals",
            Self::HeldOverwrites => "held_overwrites",
            Self::HeldMergeConflict => "held_merge_conflict",
            Self::HeldBack => "held_back",
            Self::SourceGone => "source_gone",
            Self::SourceUnreachable => "source_unreachable",
            Self::Failed => "failed",
        }
    }

    fn is_hold(self) -> bool {
        matches!(
            self,
            Self::HeldRemovals | Self::HeldOverwrites | Self::HeldMergeConflict | Self::HeldBack
        )
    }
}

/// What the owner can do about a group, or about the backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerAction {
    /// Update the skills by hand.
    Retry,
    /// Point the skills at another Git source (`skills set-source`).
    PointAtAnotherSource,
    /// Keep the library copies as local skills (`skills set-source --local`).
    KeepLocal,
    /// Pin the skills where they are (`skills pin`).
    Pin,
    OpenBackup,
}

impl OwnerAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retry => "retry",
            Self::PointAtAnotherSource => "point_at_another_source",
            Self::KeepLocal => "keep_local",
            Self::Pin => "pin",
            Self::OpenBackup => "open_backup",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdatesHealth {
    pub total: usize,
    /// How many skills need the owner.
    pub needs_owner: usize,
    /// How many skills are in each state; every state is listed.
    pub counts: BTreeMap<SkillState, usize>,
    /// The skills that need the owner, by source repository and cause.
    pub groups: Vec<OwnerGroup>,
    /// Pinned skills whose source is gone or unreachable: the pin is the
    /// owner's answer, and both states are shown.
    pub pinned_in_source_state: Vec<PinnedSkill>,
    /// Skills `--check` read whose outcome the library could not keep: the
    /// record still says what an older check found. Empty unless checked.
    pub unrecorded_checks: Vec<UnrecordedCheck>,
}

/// A skill whose check could not be kept, with why.
#[derive(Debug, Clone, Serialize)]
pub struct UnrecordedCheck {
    pub id: String,
    pub name: String,
    pub error: String,
}

/// Skills from one repository (or local skills) that need the owner for one
/// cause, with one error, stated once.
#[derive(Debug, Clone, Serialize)]
pub struct OwnerGroup {
    /// `<cause>:<repository key>`, or `<cause>:local` for skills that have no
    /// repository, followed by `:<digest of the error>` for a group with one.
    pub id: String,
    pub cause: SkillState,
    /// `None` for skills that are not installed from a Git repository.
    pub repository: Option<GroupRepository>,
    /// The error every skill of the group last failed with.
    pub error: Option<String>,
    /// For a hold: when the first of the group's holds began, where it is on
    /// record (RFC 3339). When another state began is not on record.
    pub since: Option<String>,
    /// When a skill of the group was last checked (RFC 3339).
    pub last_checked_at: Option<String>,
    /// While automatic reads leave the repository alone: when they ask it
    /// again (RFC 3339).
    pub next_retry_at: Option<String>,
    pub actions: Vec<OwnerAction>,
    pub skills: Vec<OwnerSkill>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GroupRepository {
    pub key: String,
    /// The URL as it may be shown.
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OwnerSkill {
    pub id: String,
    pub name: String,
    pub source_type: String,
    /// What the hold is, for a held skill.
    pub hold: Option<HoldDetail>,
    /// Watched upstreams a skill whose source is gone could switch to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggested_sources: Vec<SuggestedSource>,
}

/// A watched upstream a skill whose source is gone could switch to. Its
/// address is shown cut down; `watch_id` names the address as kept, which
/// pointing the skill at it uses.
#[derive(Debug, Clone, Serialize)]
pub struct SuggestedSource {
    pub watch_id: String,
    /// The address as it may be shown.
    pub git_url: String,
    pub subpath: Option<String>,
    pub branch: Option<String>,
    /// Whether an older version kept more with the folder or branch, which
    /// is not shown: pointing the skill at the watch needs them confirmed.
    pub location_unverified: bool,
    /// Which of the two: each one shown cut needs confirming, or replacing.
    pub subpath_unverified: bool,
    pub branch_unverified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HoldDetail {
    /// Whether an automatic round decided it. Rounds pass over a skill held
    /// at its remote's revision either way, until the remote moves.
    pub automatic: bool,
    /// The remote revision the update was held at, where it is on record.
    pub remote_revision: Option<String>,
    /// When the update was held (RFC 3339), where it is on record.
    pub held_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PinnedSkill {
    pub id: String,
    pub name: String,
    pub source_state: SkillState,
    /// Watched upstreams it could switch to, when its source is gone.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggested_sources: Vec<SuggestedSource>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupHealth {
    /// Whether the library is a Git repository with a remote to push to.
    pub configured: bool,
    /// Whether the backup needs the owner: one is set up, and its last push
    /// failed, it has nowhere to push to (`no_upstream`, `detached`,
    /// `unrelated_histories`), its status cannot be read, or a check could
    /// not fetch from it.
    pub needs_owner: bool,
    /// The Backup page's status: `healthy`, `push_failed`, `no_remote`,
    /// `no_upstream`, `unrelated_histories`, `detached`, or `unknown` when
    /// it could not be read.
    pub status: String,
    /// The fetch address as it may be shown.
    pub remote_url: Option<String>,
    pub branch: Option<String>,
    pub last_successful_push: Option<String>,
    pub last_failed_push: Option<String>,
    pub consecutive_push_failures: u32,
    /// Local commits the remote does not have; `None` when unknown.
    pub commits_waiting: Option<u32>,
    pub last_error: Option<String>,
    /// Which credential source answered the last contact with the remote.
    pub credential_source: Option<CredentialSource>,
    pub last_contact_at: Option<String>,
    pub last_contact_succeeded: Option<bool>,
    /// Whether a contact offers the stored token first. Always: sm-2eo.6
    /// fixed that order, and the credential helper answers only when the
    /// host turns the token away.
    pub prefer_stored_token: bool,
    /// Why the fetch of a `--check` failed, when it did.
    pub fetch_error: Option<String>,
    pub actions: Vec<OwnerAction>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteHealth {
    pub scope: ContactScope,
    /// What the library does with the address.
    pub role: RemoteRole,
    pub key: String,
    /// The URL as it may be shown.
    pub url: String,
    /// How many skills come from it; 0 for the backup remote.
    pub skill_count: usize,
    /// `None` when no contact succeeded since it is kept (RFC 3339).
    pub last_successful_contact: Option<String>,
    /// The credential source seen answering that contact, when it could
    /// tell.
    pub credential_source: Option<CredentialSource>,
    /// Pushes, for the backup remote's one push address; automatic reads,
    /// for a skill source.
    pub consecutive_failures: u32,
    pub last_failure_at: Option<String>,
    /// While automatic reads leave it alone: until when (RFC 3339).
    pub retry_after: Option<String>,
}

/// What the library does with a remote's address. Origin with a push URL
/// of its own is two addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteRole {
    Fetch,
    Push,
    FetchAndPush,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutomaticRounds {
    pub enabled: bool,
    pub interval_secs: Option<u64>,
    /// Whether rounds apply updates, or only check.
    pub applies_updates: bool,
    /// The last round, or check from the tray, whichever came last.
    pub last_run_at: Option<String>,
    pub last_round: Option<LastRound>,
    /// `None` while rounds are off.
    pub next_due_at: Option<String>,
    /// Repositories automatic reads leave alone for now.
    pub repositories_backing_off: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct LastRound {
    pub finished_at: String,
    pub counts: RoundCounts,
}

/// The report from what is on record. No network: not even for an object a
/// partial clone would fetch on demand.
pub fn build(store: &SkillStore) -> Result<HealthReport, AppError> {
    let _local_only = LocalOnly::begin();
    build_report(store, None)
}

/// Check every skill source that a check reads, and fetch from the backup
/// remote, then report. A check leaves local edits and source states alone,
/// as `skills check --all --force` does: it only records what it finds.
pub fn check_and_build(store: &SkillStore) -> Result<HealthReport, AppError> {
    let checks = Checks {
        unrecorded: check_sources(store)?,
        backup_fetch_error: check_backup(store),
    };
    build_report(store, Some(checks))
}

/// What checking first found that the record does not keep.
struct Checks {
    unrecorded: Vec<UnrecordedCheck>,
    backup_fetch_error: Option<String>,
}

fn build_report(store: &SkillStore, checks: Option<Checks>) -> Result<HealthReport, AppError> {
    let skills = store.get_all_skills_strict().map_err(AppError::db)?;
    let now = Utc::now();
    let reachability = auto_round_state::repositories();
    let base = central_repo::base_dir();
    let skills_dir = central_repo::skills_dir();
    let checked = checks.is_some();
    let (unrecorded, backup_fetch_error) = match checks {
        Some(checks) => (checks.unrecorded, checks.backup_fetch_error),
        None => (Vec::new(), None),
    };

    let updates = updates_health(store, &skills, &reachability, now, unrecorded)?;
    // A configuration git cannot read leaves get_status no origin to report:
    // that is no backup that is not set up.
    let backup_status =
        git_backup::origin_url(&skills_dir).and_then(|_| git_backup::get_status(&skills_dir));
    let backup = backup_health(&skills_dir, &backup_status, backup_fetch_error);
    let mut remotes = backup_remotes(&skills_dir, &base);
    remotes.extend(source_remotes(
        &skills,
        &reachability,
        &skills_dir,
        &base,
        now,
    ));
    let automatic_rounds = automatic_rounds(store, &reachability, now);
    let legacy_adoption = legacy_adoption(&skills);
    let local_edits = local_edits_health(store, &skills);

    Ok(HealthReport {
        generated_at: now.to_rfc3339(),
        checked,
        needs_owner: !updates.groups.is_empty()
            || !updates.unrecorded_checks.is_empty()
            || backup.needs_owner
            || legacy_adoption.is_some(),
        updates,
        backup,
        remotes,
        automatic_rounds,
        legacy_adoption,
        local_edits,
    })
}

/// Review summary of uncheckpointed `local`/`import` edits and unannotated
/// `git`/`skillssh` edits. Best-effort and strictly local (zero network calls).
fn local_edits_health(store: &SkillStore, skills: &[SkillRecord]) -> LocalEditsHealthSummary {
    let changes_by_id = baseline::local_changes_for(store, skills).unwrap_or_else(|err| {
        log::warn!("health report: could not compute local changes: {err:#}");
        Default::default()
    });

    let mut summary = LocalEditsHealthSummary::default();
    for skill in skills {
        let is_local = baseline::is_checkpoint_source(&skill.source_type);
        let is_git = baseline::is_git_source(&skill.source_type);
        if !is_local && !is_git {
            continue;
        }
        let Some(changes) = changes_by_id.get(&skill.id) else {
            continue;
        };

        if is_local && changes.state == baseline::LocalState::Untracked {
            summary.unseeded_local_count += 1;
            continue;
        }
        if changes.state != baseline::LocalState::Changed {
            continue;
        }

        let noted_paths: HashSet<String> = change_notes::load(&skill.id)
            .unwrap_or_default()
            .into_iter()
            .map(|note| note.path)
            .collect();
        let changed_files: Vec<String> = changes
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect();
        let unannotated_file_count = changed_files
            .iter()
            .filter(|path| !noted_paths.contains(*path))
            .count();

        if is_local {
            let checkpoint_note =
                baseline::summary_for_skill(skill).and_then(|info| info.checkpoint_note);
            summary
                .uncheckpointed_local_skills
                .push(LocalEditHealthItem {
                    id: skill.id.clone(),
                    name: skill.name.clone(),
                    source_type: skill.source_type.clone(),
                    changed_file_count: changed_files.len(),
                    unannotated_file_count,
                    changed_files,
                    baseline_revision: changes.baseline_revision.clone(),
                    checkpoint_note,
                });
        } else if unannotated_file_count > 0 {
            summary.unannotated_git_skills.push(LocalEditHealthItem {
                id: skill.id.clone(),
                name: skill.name.clone(),
                source_type: skill.source_type.clone(),
                changed_file_count: changed_files.len(),
                unannotated_file_count,
                changed_files,
                baseline_revision: changes.baseline_revision.clone(),
                checkpoint_note: None,
            });
        }
    }

    let order = |a: &LocalEditHealthItem, b: &LocalEditHealthItem| {
        a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id))
    };
    summary.uncheckpointed_local_skills.sort_by(order);
    summary.unannotated_git_skills.sort_by(order);
    summary.inbox_pending_count = store.count_pending_inbox_entries().unwrap_or_else(|err| {
        log::warn!("health report: could not count pending inbox entries: {err:#}");
        0
    });
    summary
}

/// The old library, while taking it in is unfinished: its record is still
/// kept, a skill's folder or the local folder it was taken from is still in
/// it, however either is spelled (sm-2eo.7 R9), or a skill taken in still
/// has no sync record (sm-2eo.7 R8). Not one whose record waits for a sync
/// snapshot no sync has brought: nothing is for the owner to do (R12). One
/// a snapshot here, or on its way, has yet to give its record is (R13), and
/// so is any while which skills wait cannot be read (R14).
fn legacy_adoption(skills: &[SkillRecord]) -> Option<LegacyAdoptionHealth> {
    let root = central_repo::legacy_root()?;
    let library = central_repo::base_dir();
    let records_due = central_repo::legacy_adoption_unfinished()
        || crate::core::sync_metadata::snapshot_here_or_arriving();
    let (awaiting_records, awaiting_unknown) = match records_due {
        true => match central_repo::try_skills_awaiting_sync_records() {
            Ok(awaiting) => (awaiting, false),
            Err(_) => (BTreeSet::new(), true),
        },
        false => (BTreeSet::new(), false),
    };
    let in_old_library = |path: Option<&str>| {
        path.is_some_and(|path| {
            central_repo::relative_below_old(Path::new(path), &root, &library).is_some()
        })
    };
    let skills_left: Vec<String> = skills
        .iter()
        .filter(|skill| {
            let paths = [
                Some(skill.central_path.as_str()),
                skill.source_ref.as_deref(),
                skill.source_ref_resolved.as_deref(),
            ];
            paths.into_iter().any(in_old_library) || awaiting_records.contains(&skill.id)
        })
        .map(|skill| skill.name.clone())
        .collect();
    if skills_left.is_empty() && !awaiting_unknown && !central_repo::legacy_adoption_unfinished() {
        return None;
    }
    Some(LegacyAdoptionHealth {
        legacy_root: root.to_string_lossy().into_owned(),
        skills_left,
    })
}

// ── updates ──

/// One skill, as the report sees it.
struct Assessed<'a> {
    skill: &'a SkillRecord,
    state: SkillState,
    hold: Option<HoldDetail>,
}

fn updates_health(
    store: &SkillStore,
    skills: &[SkillRecord],
    reachability: &[RepositoryReachability],
    now: DateTime<Utc>,
    unrecorded_checks: Vec<UnrecordedCheck>,
) -> Result<UpdatesHealth, AppError> {
    let audit_holds = audit_policy::active_holds(store)?;
    let assessed: Vec<Assessed> = skills
        .iter()
        .map(|skill| assess(skill, audit_holds.get(&skill.id).copied()))
        .collect();

    let mut counts: BTreeMap<SkillState, usize> =
        SkillState::ALL.iter().map(|state| (*state, 0)).collect();
    for skill in &assessed {
        *counts.entry(skill.state).or_default() += 1;
    }
    let pinned_in_source_state = assessed
        .iter()
        .filter(|skill| skill.state == SkillState::Pinned)
        .filter_map(|skill| {
            Some(PinnedSkill {
                id: skill.skill.id.clone(),
                name: skill.skill.name.clone(),
                source_state: source_state_of(skill.skill)?,
                suggested_sources: suggested_sources(skill.skill),
            })
        })
        .collect();
    let owner_skills: Vec<&Assessed> = assessed
        .iter()
        .filter(|skill| skill.state.needs_owner())
        .collect();

    Ok(UpdatesHealth {
        total: skills.len(),
        needs_owner: owner_skills.len(),
        counts,
        groups: owner_groups(&owner_skills, reachability, now),
        pinned_in_source_state,
        unrecorded_checks,
    })
}

/// The one state `skill` is in. `audit_hold` is the hold an update attempt
/// left it in, if any, with the held outcome where it is on record.
///
/// A pin comes first: it is the owner's answer to every other state, as
/// `skills update` reports it. A held merge waits for the owner whatever its
/// source does. A source found gone or unreachable comes before an update
/// held from before: an update from it cannot be taken either way. A local
/// or imported skill whose source folder is missing has failed, as
/// `skills update` reports it.
fn assess(skill: &SkillRecord, audit_hold: Option<Option<UpdateOutcome>>) -> Assessed<'_> {
    let assessed = |state, hold| Assessed { skill, state, hold };
    if pinning::holds_for(&skill.id, &skill.source_type) {
        return assessed(SkillState::Pinned, None);
    }
    if let Some(merge) = pending_merge(&skill.id) {
        return assessed(
            SkillState::HeldMergeConflict,
            merge.as_ref().map(merge_hold),
        );
    }
    if let Some(state) = source_state_of(skill) {
        return assessed(state, None);
    }
    if let Some(hold) = auto_round_state::current_hold(skill) {
        return assessed(held_state(Some(hold.outcome)), Some(remembered_hold(&hold)));
    }
    if let Some(outcome) = audit_hold {
        let logged = HoldDetail {
            automatic: false,
            remote_revision: None,
            held_at: None,
        };
        return assessed(held_state(outcome), Some(logged));
    }
    let checkable = matches!(
        skill.source_type.as_str(),
        "git" | "skillssh" | "local" | "import"
    ) && !source_state::has_no_source(skill);
    let state = match skill.update_status.as_str() {
        _ if !checkable => SkillState::Skipped,
        "error" | SOURCE_MISSING => SkillState::Failed,
        "update_available" => SkillState::UpdateAvailable,
        "up_to_date" => SkillState::UpToDate,
        _ => SkillState::Unknown,
    };
    assessed(state, None)
}

/// The status a check records for a local or imported skill whose source
/// folder is gone.
const SOURCE_MISSING: &str = "source_missing";

/// The held merge that waits for the owner to resolve it, if any. One that
/// cannot be read counts as held, with nothing known of it: something is
/// left that only the owner can settle.
fn pending_merge(skill_id: &str) -> Option<Option<PendingMerge>> {
    match skill_update_merge::pending::load(skill_id) {
        Ok(merge) => merge.map(Some),
        Err(_) => Some(None),
    }
}

fn merge_hold(merge: &PendingMerge) -> HoldDetail {
    HoldDetail {
        automatic: false,
        remote_revision: Some(merge.target_revision.clone()),
        held_at: DateTime::<Utc>::from_timestamp(merge.created_at, 0).map(|at| at.to_rfc3339()),
    }
}

fn held_state(outcome: Option<UpdateOutcome>) -> SkillState {
    match outcome {
        Some(UpdateOutcome::HeldRemovals) => SkillState::HeldRemovals,
        Some(UpdateOutcome::HeldOverwrites) => SkillState::HeldOverwrites,
        Some(UpdateOutcome::HeldMergeConflict) => SkillState::HeldMergeConflict,
        _ => SkillState::HeldBack,
    }
}

/// A hold rounds remember: their own, or a manual update's.
fn remembered_hold(hold: &AutoHold) -> HoldDetail {
    HoldDetail {
        automatic: !hold.manual,
        remote_revision: Some(hold.remote_revision.clone()),
        held_at: rfc3339_from_millis(hold.held_at),
    }
}

fn source_state_of(skill: &SkillRecord) -> Option<SkillState> {
    match skill.update_status.as_str() {
        source_state::SOURCE_GONE => Some(SkillState::SourceGone),
        source_state::SOURCE_UNREACHABLE => Some(SkillState::SourceUnreachable),
        _ => None,
    }
}

/// The watched upstreams a skill whose source is gone could switch to.
fn suggested_sources(skill: &SkillRecord) -> Vec<SuggestedSource> {
    source_state::switch_watches(skill)
        .into_iter()
        .map(|watch| {
            let location = watch_location(&watch);
            SuggestedSource {
                git_url: addresses_shown(&watch.git_url),
                watch_id: watch.id,
                subpath: location_shown(location.subpath.as_deref()),
                branch: location_shown(location.branch.as_deref()),
                location_unverified: location.unverified(),
                subpath_unverified: location.subpath_unverified,
                branch_unverified: location.branch_unverified,
            }
        })
        .collect()
}

/// A watch's branch or subpath as it may be shown.
pub(crate) fn location_shown(part: Option<&str>) -> Option<String> {
    part.map(addresses_shown).filter(|shown| !shown.is_empty())
}

/// Where a watched upstream points in its repository.
pub(crate) struct WatchLocation {
    pub subpath: Option<String>,
    pub branch: Option<String>,
    /// Whether part of the folder, or of the branch, as kept was left out,
    /// which may have been part of its name.
    pub subpath_unverified: bool,
    pub branch_unverified: bool,
}

impl WatchLocation {
    /// Whether part of either was left out.
    pub fn unverified(&self) -> bool {
        self.subpath_unverified || self.branch_unverified
    }
}

/// A watch's folder and branch: as kept, when this version kept them; an
/// older version's cut at a `?` or `#`, which it may have taken with them
/// from a tree link (a query can carry a token). Git takes a `#` in a branch
/// name, and a folder can have one, so what is cut may have been part of the
/// name: the location is then unverified.
pub(crate) fn watch_location(watch: &WatchedUpstream) -> WatchLocation {
    let is_ambiguous = |part: &Option<String>| {
        !watch.components_trusted
            && part
                .as_deref()
                .is_some_and(|part| part.contains(['?', '#']))
    };
    let usable = |part: &Option<String>| {
        let kept = part.as_deref()?;
        let name = if is_ambiguous(part) {
            kept.split(['?', '#']).next()?
        } else {
            kept
        };
        Some(name.to_string()).filter(|name| !name.is_empty())
    };
    WatchLocation {
        subpath: usable(&watch.subpath),
        branch: usable(&watch.branch),
        subpath_unverified: is_ambiguous(&watch.subpath),
        branch_unverified: is_ambiguous(&watch.branch),
    }
}

/// The skills that need the owner, one group per cause, repository and
/// error, in the order of the causes, the repositories and the errors.
fn owner_groups(
    skills: &[&Assessed],
    reachability: &[RepositoryReachability],
    now: DateTime<Utc>,
) -> Vec<OwnerGroup> {
    type GroupKey = (SkillState, String, Option<String>);
    let mut by_cause: BTreeMap<GroupKey, Vec<&Assessed>> = BTreeMap::new();
    for skill in skills {
        let repository_key = auto_round_state::repository_of(skill.skill)
            .map_or_else(String::new, |repository| repository.key);
        let error = skill_error(skill.skill).filter(|_| !skill.state.is_hold());
        by_cause
            .entry((skill.state, repository_key, error))
            .or_default()
            .push(skill);
    }
    let mut groups: Vec<OwnerGroup> = by_cause
        .into_iter()
        .map(|((cause, _, error), members)| owner_group(cause, error, &members, reachability, now))
        .collect();
    groups.sort_by(|a, b| {
        let url = |group: &OwnerGroup| group.repository.as_ref().map(|repo| repo.url.clone());
        (a.cause, url(a), &a.error).cmp(&(b.cause, url(b), &b.error))
    });
    groups
}

fn owner_group(
    cause: SkillState,
    error: Option<String>,
    members: &[&Assessed],
    reachability: &[RepositoryReachability],
    now: DateTime<Utc>,
) -> OwnerGroup {
    let repository =
        auto_round_state::repository_of(members[0].skill).map(|repository| GroupRepository {
            key: repository.key,
            url: repository.display_url,
        });
    // When a hold began is on record; when a check first found another
    // state is not, so only the last check is told.
    let since = members
        .iter()
        .filter(|_| cause.is_hold())
        .filter_map(|member| member.hold.as_ref()?.held_at.clone())
        .min();
    let last_checked_at = members
        .iter()
        .filter_map(|member| member.skill.last_checked_at)
        .max()
        .and_then(rfc3339_from_millis);
    let next_retry_at = repository
        .as_ref()
        .and_then(|repository| {
            reachability
                .iter()
                .find(|entry| entry.key == repository.key)
        })
        .and_then(|entry| waiting_until(entry, now));

    let mut skills: Vec<OwnerSkill> = members
        .iter()
        .map(|member| OwnerSkill {
            id: member.skill.id.clone(),
            name: member.skill.name.clone(),
            source_type: member.skill.source_type.clone(),
            hold: member.hold.clone(),
            suggested_sources: suggested_sources(member.skill),
        })
        .collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));

    let repository_key = repository
        .as_ref()
        .map_or("local", |repository| repository.key.as_str());
    let mut id = format!("{}:{repository_key}", cause.as_str());
    if let Some(error) = &error {
        let digest = format!("{:x}", Sha256::digest(error.as_bytes()));
        id = format!("{id}:{}", &digest[..12]);
    }
    OwnerGroup {
        id,
        cause,
        actions: group_actions(repository.is_some()),
        repository,
        error,
        since,
        last_checked_at,
        next_retry_at,
        skills,
    }
}

/// Every skill of a group with a repository is a git or skills.sh skill: it
/// can be pinned and kept as local. A local skill can only be updated again
/// or pointed at a Git source.
fn group_actions(from_repository: bool) -> Vec<OwnerAction> {
    let mut actions = vec![OwnerAction::Retry, OwnerAction::PointAtAnotherSource];
    if from_repository {
        actions.extend([OwnerAction::KeepLocal, OwnerAction::Pin]);
    }
    actions
}

fn skill_error(skill: &SkillRecord) -> Option<String> {
    skill
        .last_check_error
        .as_deref()
        .map(str::trim)
        .filter(|error| !error.is_empty())
        .map(addresses_shown)
}

// ── backup ──

/// Upstream states in which the backup has nowhere to push to.
const STRANDED: [&str; 3] = ["no_upstream", "detached", "unrelated_histories"];

fn backup_health(
    skills_dir: &Path,
    status: &anyhow::Result<git_backup::GitBackupStatus>,
    fetch_error: Option<String>,
) -> BackupHealth {
    let status = match status {
        Ok(status) => status,
        Err(err) => return unreadable_backup(skills_dir, &format!("{err:#}"), fetch_error),
    };
    let history = &status.push_history;
    let configured = status.is_repo && status.remote_url.is_some();
    // The banner's own test (`BackupHealthBanner`), and the states in which
    // a push has nowhere to land.
    let needs_owner = history.last_push_error.is_some()
        || status.upstream_health == "push_failed"
        || STRANDED.contains(&status.upstream_health.as_str())
        || fetch_error.is_some();
    let contact = status.last_remote_contact.as_ref();
    BackupHealth {
        configured,
        needs_owner: configured && needs_owner,
        status: status.upstream_health.clone(),
        remote_url: status.remote_url.as_deref().map(addresses_shown),
        branch: status.branch.clone(),
        last_successful_push: history.last_push_success_at.clone(),
        last_failed_push: history.last_push_failure_at.clone(),
        consecutive_push_failures: history.consecutive_push_failures,
        commits_waiting: status.commits_waiting,
        last_error: history.last_push_error.as_deref().map(addresses_shown),
        credential_source: contact.map(|contact| contact.credential_source),
        last_contact_at: contact.map(|contact| contact.at.clone()),
        last_contact_succeeded: contact.map(|contact| contact.succeeded),
        prefer_stored_token: true,
        fetch_error,
        actions: vec![OwnerAction::OpenBackup],
    }
}

/// A backup whose status cannot be read needs the owner: nothing says its
/// pushes land.
fn unreadable_backup(skills_dir: &Path, error: &str, fetch_error: Option<String>) -> BackupHealth {
    let origin = git_backup::origin_url(skills_dir);
    let remote_url = origin.as_ref().ok().cloned().flatten();
    BackupHealth {
        configured: !matches!(origin, Ok(None)),
        needs_owner: true,
        status: "unknown".to_string(),
        remote_url: remote_url.as_deref().map(addresses_shown),
        branch: None,
        last_successful_push: None,
        last_failed_push: None,
        consecutive_push_failures: 0,
        commits_waiting: None,
        last_error: Some(format!(
            "Could not read the backup status: {}",
            addresses_shown(error)
        )),
        credential_source: None,
        last_contact_at: None,
        last_contact_succeeded: None,
        prefer_stored_token: true,
        fetch_error,
        actions: vec![OwnerAction::OpenBackup],
    }
}

// ── remotes ──

/// Origin's fetch address, and each push address of its own: an address
/// that is both is one row, with the contacts kept for that address. The
/// push history is kept for origin's fetch address and branch, whatever
/// addresses pushed, so it is told on the backup card only.
fn backup_remotes(skills_dir: &Path, base: &Path) -> Vec<RemoteHealth> {
    let Some(fetch_url) = git_backup::raw_remote_url(skills_dir) else {
        return Vec::new();
    };
    let push_urls: Vec<String> = git_backup::run_git(
        skills_dir,
        &["remote", "get-url", "--push", "--all", "origin"],
    )
    .map(|urls| urls.lines().map(str::to_string).collect())
    .unwrap_or_default();
    let fetch_key = auto_round_state::repository_for_url(&fetch_url).key;
    let pushes_to_fetch_url = push_urls.is_empty()
        || push_urls
            .iter()
            .any(|url| auto_round_state::repository_for_url(url).key == fetch_key);

    let mut endpoints = vec![(
        fetch_url,
        if pushes_to_fetch_url {
            RemoteRole::FetchAndPush
        } else {
            RemoteRole::Fetch
        },
    )];
    for url in push_urls {
        let key = auto_round_state::repository_for_url(&url).key;
        let listed = endpoints
            .iter()
            .any(|(listed, _)| auto_round_state::repository_for_url(listed).key == key);
        if !listed {
            endpoints.push((url, RemoteRole::Push));
        }
    }

    endpoints
        .into_iter()
        .map(|(url, role)| {
            let repository = auto_round_state::repository_for_url(&url);
            let contact = latest_contact(vec![
                kept_contact(remote_contacts::last_success(
                    base,
                    ContactScope::Backup,
                    &url,
                )),
                credential_record(backup_identity::last_success(
                    skills_dir,
                    ContactScope::Backup,
                    &url,
                )),
            ]);
            RemoteHealth {
                scope: ContactScope::Backup,
                role,
                key: repository.key,
                url: repository.display_url,
                skill_count: 0,
                last_successful_contact: contact.as_ref().map(|contact| contact.at.clone()),
                credential_source: contact.and_then(|contact| contact.credential_source),
                consecutive_failures: 0,
                last_failure_at: None,
                retry_after: None,
            }
        })
        .collect()
}

fn source_remotes(
    skills: &[SkillRecord],
    reachability: &[RepositoryReachability],
    skills_dir: &Path,
    base: &Path,
    now: DateTime<Utc>,
) -> Vec<RemoteHealth> {
    // Each repository, with one of its URLs and how many skills come from it.
    let mut sources: BTreeMap<String, (String, String, usize)> = BTreeMap::new();
    for skill in skills {
        let Some(repository) = auto_round_state::repository_of(skill) else {
            continue;
        };
        let clone_url = source_clone_url(skill);
        sources
            .entry(repository.key)
            .or_insert((repository.display_url, clone_url, 0))
            .2 += 1;
    }
    let contacts = remote_contacts::successful_contacts(base);
    let mut remotes: Vec<RemoteHealth> = sources
        .into_iter()
        .map(|(key, (url, clone_url, skill_count))| {
            let recorded = contacts
                .iter()
                .find(|contact| contact.scope == ContactScope::Source && contact.key == key)
                .cloned();
            let entry = reachability.iter().find(|entry| entry.key == key);
            let credential = credential_record(backup_identity::last_success(
                skills_dir,
                ContactScope::Source,
                &clone_url,
            ));
            // The rounds note the same reads a kept contact records, after
            // it and without what answered it, so their time counts only for
            // a source with no contact kept, as before contacts were. Then it
            // is a contact of its own, weighed against the credential
            // records' (which wins a tie).
            let contact = match kept_contact(recorded) {
                Some(kept) => latest_contact(vec![Some(kept), credential]),
                None => {
                    let reached = entry
                        .and_then(|entry| entry.last_success_at)
                        .and_then(rfc3339_from_millis)
                        .map(|at| Contact {
                            at,
                            credential_source: None,
                        });
                    latest_contact(vec![reached, credential])
                }
            };
            RemoteHealth {
                scope: ContactScope::Source,
                role: RemoteRole::Fetch,
                last_successful_contact: contact.as_ref().map(|contact| contact.at.clone()),
                credential_source: contact.and_then(|contact| contact.credential_source),
                consecutive_failures: entry.map_or(0, |entry| entry.consecutive_failures),
                last_failure_at: entry
                    .and_then(|entry| entry.last_failure_at)
                    .and_then(rfc3339_from_millis),
                retry_after: entry.and_then(|entry| waiting_until(entry, now)),
                key,
                url,
                skill_count,
            }
        })
        .collect();
    remotes.sort_by(|a, b| a.url.cmp(&b.url));
    remotes
}

/// The URL a skill's source is read from, as the credential records name it.
fn source_clone_url(skill: &SkillRecord) -> String {
    crate::commands::skills::git_source_from_skill(skill)
        .map(|source| source.clone_url)
        .unwrap_or_default()
}

/// A successful contact: when, and the credential source seen answering
/// that very contact, if it could tell.
struct Contact {
    at: String,
    credential_source: Option<CredentialSource>,
}

fn kept_contact(contact: Option<remote_contacts::SuccessfulContact>) -> Option<Contact> {
    contact.map(|contact| Contact {
        at: contact.at,
        credential_source: contact.credential_source,
    })
}

fn credential_record(contact: Option<backup_identity::RemoteContact>) -> Option<Contact> {
    contact.map(|contact| Contact {
        at: contact.at,
        credential_source: Some(contact.credential_source),
    })
}

/// The latest of `contacts`; one whose time does not parse loses.
fn latest_contact(contacts: Vec<Option<Contact>>) -> Option<Contact> {
    contacts
        .into_iter()
        .flatten()
        .max_by_key(|contact| DateTime::parse_from_rfc3339(&contact.at).ok())
}

// ── automatic rounds ──

fn automatic_rounds(
    store: &SkillStore,
    reachability: &[RepositoryReachability],
    now: DateTime<Utc>,
) -> AutomaticRounds {
    let interval = skill_auto_updater::read_interval(store);
    let last_run = skill_auto_updater::read_last_run(store);
    let last_round = auto_round_state::last_round(store);
    let next_due_at = interval.and_then(|interval| match &last_round {
        Some(round) => {
            skill_auto_updater::next_due_at(store, round.finished_at).and_then(rfc3339_from_millis)
        }
        // No round finished yet: the next comes after the last tray check, or
        // at the scheduler's next look, which is now.
        None => Some(
            last_run
                .and_then(|last| {
                    chrono::Duration::from_std(interval)
                        .ok()
                        .map(|wait| last + wait)
                })
                .unwrap_or(now)
                .to_rfc3339(),
        ),
    });
    AutomaticRounds {
        enabled: interval.is_some(),
        interval_secs: interval.map(|interval| interval.as_secs()),
        applies_updates: skill_auto_updater::apply_enabled(store),
        last_run_at: last_run.map(|last| last.to_rfc3339()),
        last_round: last_round.map(|round| LastRound {
            finished_at: rfc3339_from_millis(round.finished_at).unwrap_or_default(),
            counts: round.counts,
        }),
        next_due_at,
        repositories_backing_off: reachability
            .iter()
            .filter(|entry| waiting_until(entry, now).is_some())
            .count(),
    }
}

// ── checking first ──

/// Check each skill a check reads, as `skills check --all --force` does:
/// each repository read once, off the repo lock, and each skill's outcome
/// recorded under it. A failure the check records on a skill is reported
/// from there; one that could not be recorded is returned. A database that
/// cannot be read stops the check.
fn check_sources(store: &SkillStore) -> Result<Vec<UnrecordedCheck>, AppError> {
    use crate::commands::skills::prefetch_skill_remotes;

    let skills: Vec<SkillRecord> = store
        .get_all_skills_strict()
        .map_err(AppError::db)?
        .into_iter()
        .filter(|skill| {
            matches!(
                skill.source_type.as_str(),
                "git" | "skillssh" | "local" | "import"
            ) && !source_state::has_no_source(skill)
                && !source_state::is_source_state(&skill.update_status)
        })
        .collect();
    let proxy = store.proxy_url();
    let mut prefetched = prefetch_skill_remotes(store, &skills, true, proxy.as_deref());

    let mut unrecorded = Vec::new();
    for skill in &skills {
        let remote = prefetched.remove(&skill.id);
        match check_one(store, &skill.id, remote, proxy.as_deref())? {
            Checked::Recorded | Checked::Gone => {}
            Checked::FailureRecorded(error) => {
                log::info!("health check: {} could not be checked: {error}", skill.id);
            }
            Checked::Unrecorded(error) => unrecorded.push(UnrecordedCheck {
                id: skill.id.clone(),
                name: skill.name.clone(),
                error,
            }),
        }
    }
    Ok(unrecorded)
}

/// What checking one skill left on its record. Errors are scrubbed.
enum Checked {
    /// Its outcome was written.
    Recorded,
    /// The check failed, and its failure was written.
    FailureRecorded(String),
    /// Nothing this check found was written.
    Unrecorded(String),
    /// The skill was removed meanwhile: nothing to check.
    Gone,
}

/// How often a skill whose source moved while its remote was read is read
/// again, at the source it reads now.
const REMOTE_READS: usize = 3;

/// Check `skill_id` under the repo lock against `remote`, read off it. A
/// repoint while the remote was read leaves `remote` behind: the skill's
/// current source is read then, off the lock again, rather than the skill
/// passed over as though it were checked.
fn check_one(
    store: &SkillStore,
    skill_id: &str,
    remote: Option<crate::commands::skills::PrefetchedRemote>,
    proxy: Option<&str>,
) -> Result<Checked, AppError> {
    use crate::commands::skills::prefetch_skill_remote;
    let read_again = || prefetch_skill_remote(store, skill_id, true, proxy);
    check_one_with_reads(store, skill_id, remote, read_again)
}

/// [`check_one`], reading the remote again with `read_again`.
fn check_one_with_reads(
    store: &SkillStore,
    skill_id: &str,
    mut remote: Option<crate::commands::skills::PrefetchedRemote>,
    mut read_again: impl FnMut() -> Option<crate::commands::skills::PrefetchedRemote>,
) -> Result<Checked, AppError> {
    use crate::commands::skills::{
        check_skill_update_internal_with_remote, git_source_from_skill, ApplyPrefetchedOutcome,
    };

    for attempt in 1..=REMOTE_READS {
        let lock = RepoLock::acquire_foreground("health check").map_err(AppError::db)?;
        let Some(current) = store.get_skill_by_id(skill_id).map_err(AppError::db)? else {
            return Ok(Checked::Gone);
        };
        // No read finds a source that cannot be parsed: that is the cause.
        if reads_a_remote(&current) {
            if let Err(err) = git_source_from_skill(&current) {
                return Ok(Checked::Unrecorded(addresses_shown(&err.message)));
            }
        }
        let read_is_current =
            !reads_a_remote(&current) || remote.as_ref().is_some_and(|read| read.is_for(&current));
        if read_is_current {
            match check_skill_update_internal_with_remote(store, skill_id, true, remote.take()) {
                Ok(ApplyPrefetchedOutcome::Applied(_)) => return Ok(Checked::Recorded),
                Ok(ApplyPrefetchedOutcome::StaleStamp) => {}
                Err(err) => return failure_kept_or_not(store, skill_id, &err),
            }
        }
        // The row moved on since the read: read again, off the lock, while
        // there is a write left to try.
        drop(lock);
        if attempt < REMOTE_READS {
            remote = read_again();
        }
    }
    Ok(Checked::Unrecorded(
        "The skill's source changed each time it was read; check again.".to_string(),
    ))
}

/// What a check that failed with `err` came to, read back under the lock
/// it was written under.
fn failure_kept_or_not(
    store: &SkillStore,
    skill_id: &str,
    err: &AppError,
) -> Result<Checked, AppError> {
    let error = addresses_shown(&err.message);
    let after = store.get_skill_by_id(skill_id).map_err(AppError::db)?;
    Ok(match after {
        None => Checked::Gone,
        Some(after) if failure_recorded(err, &after) => Checked::FailureRecorded(error),
        Some(_) => Checked::Unrecorded(error),
    })
}

/// Whether checking `skill` reads its remote, which happens off the lock.
fn reads_a_remote(skill: &SkillRecord) -> bool {
    matches!(skill.source_type.as_str(), "git" | "skillssh")
        && !source_state::is_source_state(&skill.update_status)
}

/// Whether the failed check `err` wrote its failure, as read back under the
/// same lock. The check reports a git error only once the failure is
/// written; a refused write is a database error, whatever else wrote the
/// skill's record meanwhile.
fn failure_recorded(err: &AppError, after: &SkillRecord) -> bool {
    err.kind == ErrorKind::Git && after.last_check_error.as_deref() == Some(err.message.as_str())
}

/// Fetch from the backup remote, which refreshes what the Backup page shows
/// and records the contact. Says why the fetch failed, if it did: the fetch
/// itself keeps that to itself, as the Backup page's refresh does.
fn check_backup(store: &SkillStore) -> Option<String> {
    crate::commands::git_backup::sync_engine_pref(store);
    let failure = match git_backup::fetch_remote_reporting(&central_repo::skills_dir()) {
        Ok(failure) => failure,
        Err(err) => Some(err),
    }?;
    let error = addresses_shown(&format!("{failure:#}"));
    log::info!("health check: backup fetch failed: {error}");
    Some(error)
}

// ── times ──

fn rfc3339_from_millis(millis: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(millis).map(|at| at.to_rfc3339())
}

/// Until when automatic reads leave a repository alone, if they still do.
fn waiting_until(entry: &RepositoryReachability, now: DateTime<Utc>) -> Option<String> {
    entry
        .retry_after
        .filter(|retry_after| *retry_after > now.timestamp_millis())
        .and_then(rfc3339_from_millis)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod local_edits_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::MutexGuard;
    use tempfile::{tempdir, TempDir};

    struct TestLib {
        _lock: MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
    }

    impl Drop for TestLib {
        fn drop(&mut self) {
            central_repo::set_test_config_path_override(None);
            central_repo::set_test_home_dir_override(None);
            central_repo::set_test_base_dir_override(None);
        }
    }

    fn test_lib() -> TestLib {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
        central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
        fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        TestLib {
            _lock: lock,
            _tmp: tmp,
            store,
        }
    }

    fn insert_skill(store: &SkillStore, id: &str, source_type: &str) -> (SkillRecord, PathBuf) {
        let dir = central_repo::skills_dir().join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("---\nname: {id}\n---\nv1\n")).unwrap();
        let is_git = matches!(source_type, "git" | "skillssh");
        let rev = "1".repeat(40);
        let record = SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: source_type.to_string(),
            source_ref: is_git.then(|| "https://git.test/team/skills.git".to_string()),
            source_ref_resolved: is_git.then(|| "https://git.test/team/skills.git".to_string()),
            source_subpath: is_git.then(|| format!("skills/{id}")),
            source_branch: None,
            source_revision: is_git.then(|| rev.clone()),
            remote_revision: is_git.then_some(rev),
            central_path: dir.to_string_lossy().to_string(),
            content_hash: Some(crate::core::content_hash::hash_directory(&dir).unwrap()),
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: if is_git { "up_to_date" } else { "local_only" }.to_string(),
            last_checked_at: Some(1),
            last_check_error: None,
        };
        store.insert_skill(&record).unwrap();
        (record, dir)
    }

    #[test]
    fn local_edits_review_surfaces_uncheckpointed_and_unannotated_without_tripping_needs_owner() {
        let lib = test_lib();
        let store = &lib.store;

        // 1. Checkpointed local skill, later edited in place -> uncheckpointed_local_skills
        let (_local_edited, local_edited_dir) = insert_skill(store, "hermes-local", "local");
        baseline::accept_checkpoint(store, "hermes-local", Some("initial"), false).unwrap();
        fs::write(
            local_edited_dir.join("SKILL.md"),
            "---\nname: hermes-local\n---\nedited by hermes\n",
        )
        .unwrap();

        // 2. Checkpointed import skill, clean -> should NOT appear
        let (_import_clean, _import_clean_dir) = insert_skill(store, "import-clean", "import");
        baseline::accept_checkpoint(store, "import-clean", None, false).unwrap();

        // 3. Legacy unseeded local skill -> counted in unseeded_local_count
        let (_unseeded, _unseeded_dir) = insert_skill(store, "legacy-local", "local");

        // 4. Git skill edited without change notes -> unannotated_git_skills
        let (_git_unannotated, git_unannotated_dir) = insert_skill(store, "git-raw", "git");
        baseline::record(
            "git-raw",
            &"1".repeat(40),
            baseline::Origin::Install,
            &git_unannotated_dir,
        )
        .unwrap();
        fs::write(
            git_unannotated_dir.join("SKILL.md"),
            "---\nname: git-raw\n---\nlocal tweak\n",
        )
        .unwrap();

        // 5. Git skill edited WITH change note covering all changed files -> NOT unannotated
        let (git_annotated, git_annotated_dir) = insert_skill(store, "git-noted", "git");
        baseline::record(
            "git-noted",
            &"1".repeat(40),
            baseline::Origin::Install,
            &git_annotated_dir,
        )
        .unwrap();
        fs::write(
            git_annotated_dir.join("SKILL.md"),
            "---\nname: git-noted\n---\nexplained tweak\n",
        )
        .unwrap();
        change_notes::set_note(store, &git_annotated, "SKILL.md", "tailored for local workflow")
            .unwrap();

        let report = build(store).unwrap();
        assert!(
            !report.needs_owner,
            "local_edits is an informational review queue and must not trip needs_owner"
        );
        assert_eq!(report.local_edits.unseeded_local_count, 1);

        assert_eq!(report.local_edits.uncheckpointed_local_skills.len(), 1);
        let local_item = &report.local_edits.uncheckpointed_local_skills[0];
        assert_eq!(local_item.id, "hermes-local");
        assert_eq!(local_item.changed_files, vec!["SKILL.md"]);
        assert_eq!(local_item.checkpoint_note.as_deref(), Some("initial"));

        assert_eq!(report.local_edits.unannotated_git_skills.len(), 1);
        let git_item = &report.local_edits.unannotated_git_skills[0];
        assert_eq!(git_item.id, "git-raw");
        assert_eq!(git_item.changed_file_count, 1);
        assert_eq!(git_item.unannotated_file_count, 1);
        assert_eq!(git_item.changed_files, vec!["SKILL.md"]);

        // Accepting the checkpoint clears it from the review queue.
        baseline::accept_checkpoint(store, "hermes-local", Some("reviewed"), false).unwrap();
        let after = build(store).unwrap();
        assert!(!after.needs_owner);
        assert!(after.local_edits.uncheckpointed_local_skills.is_empty());
    }

    #[test]
    fn health_report_counts_pending_inbox_entries_purely_in_sqlite_without_tripping_needs_owner() {
        use crate::core::target_registry::{
            DeploymentTargetRecord, OwnershipClass, TargetEntryRecord, TargetKind, UserDisposition,
        };

        let scratch = central_repo::Scratch::new();
        let store = &SkillStore::new(&scratch.path().join("inbox-health.db")).unwrap();

        let target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:profile:offline-test".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("profile:offline-test".to_string()),
                project_id: None,
                display_name: "Hermes (offline-test)".to_string(),
                // Non-existent path proves health_report does zero disk scan.
                skills_dir: scratch
                    .path()
                    .join("nonexistent-hermes-dir")
                    .to_string_lossy()
                    .to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "hermes_profile".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let cases = [
            ("e1", OwnershipClass::AgentAuthored, UserDisposition::Inbox),
            ("e2", OwnershipClass::VendorBundledEdited, UserDisposition::Inbox),
            ("e3", OwnershipClass::LibraryDiverged, UserDisposition::Inbox),
            ("e4", OwnershipClass::VendorBundled, UserDisposition::Inbox),
            ("e5", OwnershipClass::LibraryMatch, UserDisposition::Inbox),
            ("e6", OwnershipClass::ThirdParty, UserDisposition::Inbox),
            ("e7", OwnershipClass::AgentAuthored, UserDisposition::Ignored),
            ("e8", OwnershipClass::VendorBundledEdited, UserDisposition::ExternalOwned),
        ];
        for (id, class, disp) in cases {
            store
                .upsert_target_entry(&TargetEntryRecord {
                    id: id.to_string(),
                    target_id: target.id.clone(),
                    relative_path: id.to_string(),
                    found_path: format!("/nonexistent/{id}"),
                    frontmatter_name: Some(id.to_string()),
                    fingerprint: None,
                    ownership_class: class,
                    matched_skill_id: None,
                    user_disposition: disp,
                    owner_hint: None,
                    link_target: None,
                    first_seen_at: 1,
                    last_seen_at: 1,
                })
                .unwrap();
        }

        let report = build(store).unwrap();
        assert!(
            !report.needs_owner,
            "pending inbox entries are informational only and must never flip needs_owner"
        );
        assert_eq!(report.local_edits.inbox_pending_count, 3);
    }
}
