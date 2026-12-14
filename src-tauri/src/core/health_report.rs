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
//!   unreachable repository are one group with its error stated once. A pinned
//!   skill is the owner's act already (owner's decision 2): it counts as
//!   pinned, as `skills update` reports it, and a source state beside its pin
//!   is listed apart.
//! - **Backup.** The backup status as the Backup page and banner read it
//!   (sm-2eo.5, sm-2eo.6): it needs the owner exactly when the banner shows.
//! - **Remotes.** The backup remote and each repository skills come from, with
//!   the last successful contact (`remote_contacts`) and any backoff.
//! - **Automatic rounds.** How rounds are set, the last one's counts, and when
//!   the next is due (`auto_round_state`).
//!
//! Every URL and error in it is cut free of credentials, user parts, queries
//! and fragments.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::auto_round_state::{self, AutoHold, RepositoryReachability};
use super::backup_identity::CredentialSource;
use super::error::AppError;
use super::local_only::LocalOnly;
use super::remote_contacts;
pub use super::remote_contacts::ContactScope;
use super::repo_lock::RepoLock;
use super::skill_auto_updater::{self, RoundCounts};
use super::skill_store::{SkillRecord, SkillStore};
use super::source_state::{self, SourceSuggestion};
use super::update_outcome::UpdateOutcome;
use super::{audit_policy, backup_health, central_repo, git_backup, pinning, skill_update_merge};

#[derive(Debug, Clone, Serialize)]
pub struct HealthReport {
    /// When the report was put together (RFC 3339).
    pub generated_at: String,
    /// Whether the sources and the backup remote were checked first.
    pub checked: bool,
    /// Whether anything needs the owner: a group of skills or the backup.
    pub needs_owner: bool,
    pub updates: UpdatesHealth,
    pub backup: BackupHealth,
    pub remotes: Vec<RemoteHealth>,
    pub automatic_rounds: AutomaticRounds,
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
}

/// Skills from one repository (or local skills) that need the owner for one
/// cause, stated once.
#[derive(Debug, Clone, Serialize)]
pub struct OwnerGroup {
    /// `<cause>:<repository key>`, or `<cause>:local` for skills that have no
    /// repository.
    pub id: String,
    pub cause: SkillState,
    /// `None` for skills that are not installed from a Git repository.
    pub repository: Option<GroupRepository>,
    /// The error of the skill checked last, for the whole group.
    pub error: Option<String>,
    /// The earliest time a skill of the group was found in this state, where
    /// it is on record (RFC 3339).
    pub since: Option<String>,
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
    /// The skill's own error, only where it is not the group's.
    pub error: Option<String>,
    /// What the hold is, for a held skill.
    pub hold: Option<HoldDetail>,
    /// Watched upstreams a skill whose source is gone could switch to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggested_sources: Vec<SourceSuggestion>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HoldDetail {
    /// Whether an automatic round decided it (and passes over the skill
    /// until the remote moves).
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
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupHealth {
    /// Whether the library is a Git repository with a remote to push to.
    pub configured: bool,
    /// Exactly when the backup banner shows: the last push failed.
    pub needs_owner: bool,
    /// The Backup page's status: `healthy`, `push_failed`, `no_remote`,
    /// `no_upstream`, `unrelated_histories`, `detached`, or `unknown` when
    /// it could not be read.
    pub status: String,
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
    pub actions: Vec<OwnerAction>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteHealth {
    pub scope: ContactScope,
    pub key: String,
    /// The URL as it may be shown.
    pub url: String,
    /// How many skills come from it; 0 for the backup remote.
    pub skill_count: usize,
    /// `None` when no contact succeeded since it is kept (RFC 3339).
    pub last_successful_contact: Option<String>,
    /// The credential source last seen answering a successful contact.
    pub credential_source: Option<CredentialSource>,
    pub consecutive_failures: u32,
    pub last_failure_at: Option<String>,
    /// While automatic reads leave it alone: until when (RFC 3339).
    pub retry_after: Option<String>,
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
    build_report(store, false)
}

/// Check every skill source that a check reads, and the backup remote, then
/// report. A check leaves local edits and source states alone, as
/// `skills check --all --force` does: it only records what it finds.
pub fn check_and_build(store: &SkillStore) -> Result<HealthReport, AppError> {
    check_sources(store)?;
    check_backup(store);
    build_report(store, true)
}

fn build_report(store: &SkillStore, checked: bool) -> Result<HealthReport, AppError> {
    let skills = store.get_all_skills().map_err(AppError::db)?;
    let now = Utc::now();
    let reachability = auto_round_state::repositories();
    let base = central_repo::base_dir();

    let updates = updates_health(store, &skills, &reachability, now);
    let backup_status = backup_status();
    let backup = backup_health(&backup_status);
    let remotes = remotes_health(&skills, &reachability, &backup_status, &base, now);
    let automatic_rounds = automatic_rounds(store, &reachability, now);

    Ok(HealthReport {
        generated_at: now.to_rfc3339(),
        checked,
        needs_owner: !updates.groups.is_empty() || backup.needs_owner,
        updates,
        backup,
        remotes,
        automatic_rounds,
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
) -> UpdatesHealth {
    let audit_holds = audit_policy::active_holds(store);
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
            })
        })
        .collect();
    let owner_skills: Vec<&Assessed> = assessed
        .iter()
        .filter(|skill| skill.state.needs_owner())
        .collect();

    UpdatesHealth {
        total: skills.len(),
        needs_owner: owner_skills.len(),
        counts,
        groups: owner_groups(&owner_skills, reachability, now),
        pinned_in_source_state,
    }
}

/// The one state `skill` is in. `audit_hold` is the hold an update attempt
/// left it in, if any, with its outcome where the row is still kept.
///
/// A pin comes first: it is the owner's answer to every other state, as
/// `skills update` reports it. Holds come before source states, as
/// [`UpdateOutcome::from_git_update`] orders them.
fn assess(skill: &SkillRecord, audit_hold: Option<Option<UpdateOutcome>>) -> Assessed<'_> {
    let assessed = |state, hold| Assessed { skill, state, hold };
    if pinning::holds_for(&skill.id, &skill.source_type) {
        return assessed(SkillState::Pinned, None);
    }
    if has_pending_merge(&skill.id) {
        return assessed(SkillState::HeldMergeConflict, None);
    }
    if let Some(hold) = auto_round_state::current_hold(skill) {
        return assessed(held_state(Some(hold.outcome)), Some(automatic_hold(&hold)));
    }
    if let Some(outcome) = audit_hold {
        let manual = HoldDetail {
            automatic: false,
            remote_revision: None,
            held_at: None,
        };
        return assessed(held_state(outcome), Some(manual));
    }
    if let Some(state) = source_state_of(skill) {
        return assessed(state, None);
    }
    let checkable = matches!(
        skill.source_type.as_str(),
        "git" | "skillssh" | "local" | "import"
    ) && !source_state::has_no_source(skill);
    let state = match skill.update_status.as_str() {
        _ if !checkable => SkillState::Skipped,
        "error" => SkillState::Failed,
        "update_available" => SkillState::UpdateAvailable,
        "up_to_date" => SkillState::UpToDate,
        _ => SkillState::Unknown,
    };
    assessed(state, None)
}

/// A held merge waits for the owner to resolve it. One that cannot be read
/// counts as held: something is left that only the owner can settle.
fn has_pending_merge(skill_id: &str) -> bool {
    skill_update_merge::pending::load(skill_id).map_or(true, |merge| merge.is_some())
}

fn held_state(outcome: Option<UpdateOutcome>) -> SkillState {
    match outcome {
        Some(UpdateOutcome::HeldRemovals) => SkillState::HeldRemovals,
        Some(UpdateOutcome::HeldOverwrites) => SkillState::HeldOverwrites,
        Some(UpdateOutcome::HeldMergeConflict) => SkillState::HeldMergeConflict,
        _ => SkillState::HeldBack,
    }
}

fn automatic_hold(hold: &AutoHold) -> HoldDetail {
    HoldDetail {
        automatic: true,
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

/// The skills that need the owner, one group per repository and cause, in
/// the order of the causes and then of the repositories.
fn owner_groups(
    skills: &[&Assessed],
    reachability: &[RepositoryReachability],
    now: DateTime<Utc>,
) -> Vec<OwnerGroup> {
    let mut by_cause_and_repository: BTreeMap<(SkillState, String), Vec<&Assessed>> =
        BTreeMap::new();
    for skill in skills {
        let repository_key = auto_round_state::repository_of(skill.skill)
            .map_or_else(String::new, |repository| repository.key);
        by_cause_and_repository
            .entry((skill.state, repository_key))
            .or_default()
            .push(skill);
    }
    let mut groups: Vec<OwnerGroup> = by_cause_and_repository
        .into_iter()
        .map(|((cause, _), members)| owner_group(cause, &members, reachability, now))
        .collect();
    groups.sort_by(|a, b| {
        let url = |group: &OwnerGroup| group.repository.as_ref().map(|repo| repo.url.clone());
        (a.cause, url(a)).cmp(&(b.cause, url(b)))
    });
    groups
}

fn owner_group(
    cause: SkillState,
    members: &[&Assessed],
    reachability: &[RepositoryReachability],
    now: DateTime<Utc>,
) -> OwnerGroup {
    let repository =
        auto_round_state::repository_of(members[0].skill).map(|repository| GroupRepository {
            key: repository.key,
            url: repository.display_url,
        });
    // The error of the skill checked last speaks for the group.
    let error = members
        .iter()
        .filter_map(|member| Some((member.skill.last_checked_at, skill_error(member.skill)?)))
        .max_by_key(|(checked_at, _)| *checked_at)
        .map(|(_, error)| error)
        .filter(|_| !cause.is_hold());
    let since = if cause.is_hold() {
        members
            .iter()
            .filter_map(|member| member.hold.as_ref()?.held_at.clone())
            .min()
    } else {
        members
            .iter()
            .filter_map(|member| member.skill.last_checked_at)
            .min()
            .and_then(rfc3339_from_millis)
    };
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
        .map(|member| {
            let own_error = skill_error(member.skill).filter(|own| Some(own) != error.as_ref());
            OwnerSkill {
                id: member.skill.id.clone(),
                name: member.skill.name.clone(),
                source_type: member.skill.source_type.clone(),
                error: own_error.filter(|_| !cause.is_hold()),
                hold: member.hold.clone(),
                suggested_sources: source_state::switch_suggestions(member.skill),
            }
        })
        .collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));

    let repository_key = repository
        .as_ref()
        .map_or("local", |repository| repository.key.as_str());
    OwnerGroup {
        id: format!("{}:{repository_key}", cause.as_str()),
        cause,
        actions: group_actions(repository.is_some()),
        repository,
        error,
        since,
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
        .map(backup_health::sanitize)
}

// ── backup ──

/// The backup status the Backup page reads, or why it could not be read.
fn backup_status() -> Result<git_backup::GitBackupStatus, String> {
    git_backup::get_status(&central_repo::skills_dir())
        .map_err(|err| backup_health::sanitize(&format!("{err:#}")))
}

fn backup_health(status: &Result<git_backup::GitBackupStatus, String>) -> BackupHealth {
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            return BackupHealth {
                configured: false,
                needs_owner: false,
                status: "unknown".to_string(),
                remote_url: None,
                branch: None,
                last_successful_push: None,
                last_failed_push: None,
                consecutive_push_failures: 0,
                commits_waiting: None,
                last_error: Some(format!("Could not read the backup status: {error}")),
                credential_source: None,
                last_contact_at: None,
                last_contact_succeeded: None,
                actions: vec![OwnerAction::OpenBackup],
            }
        }
    };
    let history = &status.push_history;
    // The banner's own test (`BackupHealthBanner`), so the two never differ.
    let needs_owner = history.last_push_error.is_some() || status.upstream_health == "push_failed";
    let contact = status.last_remote_contact.as_ref();
    BackupHealth {
        configured: status.is_repo && status.remote_url.is_some(),
        needs_owner,
        status: status.upstream_health.clone(),
        remote_url: status.remote_url.clone(),
        branch: status.branch.clone(),
        last_successful_push: history.last_push_success_at.clone(),
        last_failed_push: history.last_push_failure_at.clone(),
        consecutive_push_failures: history.consecutive_push_failures,
        commits_waiting: status.commits_waiting,
        last_error: history
            .last_push_error
            .as_deref()
            .map(backup_health::sanitize),
        credential_source: contact.map(|contact| contact.credential_source),
        last_contact_at: contact.map(|contact| contact.at.clone()),
        last_contact_succeeded: contact.map(|contact| contact.succeeded),
        actions: vec![OwnerAction::OpenBackup],
    }
}

// ── remotes ──

fn remotes_health(
    skills: &[SkillRecord],
    reachability: &[RepositoryReachability],
    backup_status: &Result<git_backup::GitBackupStatus, String>,
    base: &std::path::Path,
    now: DateTime<Utc>,
) -> Vec<RemoteHealth> {
    let mut remotes: Vec<RemoteHealth> = backup_remote(backup_status, base).into_iter().collect();

    let mut sources: BTreeMap<String, (String, usize)> = BTreeMap::new();
    for repository in skills.iter().filter_map(auto_round_state::repository_of) {
        sources
            .entry(repository.key)
            .or_insert((repository.display_url, 0))
            .1 += 1;
    }
    let contacts = remote_contacts::successful_contacts(base);
    let mut source_remotes: Vec<RemoteHealth> = sources
        .into_iter()
        .map(|(key, (url, skill_count))| {
            let contact = contacts
                .iter()
                .find(|contact| contact.scope == ContactScope::Source && contact.key == key);
            let entry = reachability.iter().find(|entry| entry.key == key);
            RemoteHealth {
                scope: ContactScope::Source,
                last_successful_contact: latest(
                    contact.map(|contact| contact.at.clone()),
                    entry
                        .and_then(|entry| entry.last_success_at)
                        .and_then(rfc3339_from_millis),
                ),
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
    source_remotes.sort_by(|a, b| a.url.cmp(&b.url));
    remotes.extend(source_remotes);
    remotes
}

/// The backup remote, when one is configured. A successful push is a
/// successful contact too, and was kept before contacts were.
fn backup_remote(
    backup_status: &Result<git_backup::GitBackupStatus, String>,
    base: &std::path::Path,
) -> Option<RemoteHealth> {
    let status = backup_status.as_ref().ok()?;
    status.remote_url.as_ref()?;
    let raw_url = git_backup::raw_remote_url(&central_repo::skills_dir())?;
    let repository = auto_round_state::repository_for_url(&raw_url);
    let contact = remote_contacts::last_success(base, ContactScope::Backup, &raw_url);
    let answered_last = status
        .last_remote_contact
        .as_ref()
        .filter(|contact| contact.succeeded);
    let history = &status.push_history;
    Some(RemoteHealth {
        scope: ContactScope::Backup,
        key: repository.key,
        url: repository.display_url,
        skill_count: 0,
        last_successful_contact: latest(
            latest(
                contact.as_ref().map(|contact| contact.at.clone()),
                answered_last.map(|contact| contact.at.clone()),
            ),
            history.last_push_success_at.clone(),
        ),
        credential_source: contact
            .and_then(|contact| contact.credential_source)
            .or(answered_last.map(|contact| contact.credential_source)),
        consecutive_failures: history.consecutive_push_failures,
        last_failure_at: history.last_push_failure_at.clone(),
        retry_after: None,
    })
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

/// Check each skill a check reads, as `skills check --all --force` does: off
/// the repo lock for the remote, under it for the record. A failure is
/// recorded on the skill and reported from there.
fn check_sources(store: &SkillStore) -> Result<(), AppError> {
    use crate::commands::skills::{check_skill_update_internal_with_remote, prefetch_skill_remote};

    let proxy = store.proxy_url();
    for skill in store.get_all_skills().map_err(AppError::db)? {
        let checkable = matches!(
            skill.source_type.as_str(),
            "git" | "skillssh" | "local" | "import"
        ) && !source_state::has_no_source(&skill)
            && !source_state::is_source_state(&skill.update_status);
        if !checkable {
            continue;
        }
        let prefetched = prefetch_skill_remote(store, &skill.id, true, proxy.as_deref());
        let _lock = RepoLock::acquire_foreground("health check").map_err(AppError::db)?;
        if let Err(err) =
            check_skill_update_internal_with_remote(store, &skill.id, true, prefetched)
        {
            log::info!(
                "health check: {} could not be checked: {}",
                skill.id,
                err.message
            );
        }
    }
    Ok(())
}

/// Fetch from the backup remote, which refreshes what the Backup page shows
/// and records the contact. Best effort, as the Backup page's own refresh.
fn check_backup(store: &SkillStore) {
    crate::commands::git_backup::sync_engine_pref(store);
    if let Err(err) = git_backup::fetch_remote(&central_repo::skills_dir()) {
        log::info!(
            "health check: backup fetch failed: {}",
            backup_health::sanitize(&format!("{err:#}"))
        );
    }
}

// ── times ──

fn rfc3339_from_millis(millis: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(millis).map(|at| at.to_rfc3339())
}

/// The later of two RFC 3339 times; one that does not parse loses.
fn latest(a: Option<String>, b: Option<String>) -> Option<String> {
    let parsed = |at: &String| DateTime::parse_from_rfc3339(at).ok();
    match (a, b) {
        (Some(a), Some(b)) => Some(if parsed(&b) > parsed(&a) { b } else { a }),
        (a, b) => a.or(b),
    }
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
