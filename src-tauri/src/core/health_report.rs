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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Serialize;

use sha2::{Digest, Sha256};

use super::auto_round_state::{self, AutoHold, RepositoryReachability};
use super::backup_identity::{self, CredentialSource};
use super::error::{AppError, ErrorKind};
use super::git_fetcher::addresses_shown;
use super::local_only::LocalOnly;
use super::ownership_classifier::{self, OwnershipContext, UnmanagedEntryInput, OWNER_HINT_HINDSIGHT};
use super::preset_bindings;
use super::preset_composition::{self, PresetCompositionDiagnostic};
use super::remote_contacts;
pub use super::remote_contacts::ContactScope;
use super::repo_lock::RepoLock;
use super::skill_auto_updater::{self, RoundCounts};
use super::skill_identity::{self, LibraryIdentityReportDto, NonWakingPathStatus};
use super::skill_store::{SkillRecord, SkillStore};
use super::skill_update_merge::pending::PendingMerge;
use super::source_state;
use super::sync_engine::EntryKind;
use super::target_registry::{self, DeploymentTargetRecord, OwnershipClass};
use super::target_sync;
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
    /// Strictly read-only deployment pointer integrity, broken links, and
    /// library frontmatter identity collision summary (`F5`, `B-8`, `B-11`).
    #[serde(default)]
    pub deployment_integrity: DeploymentIntegrityReport,
    /// Strictly read-only preset-to-target drift and composition diagnostic
    /// summary (`B-4`, `B-5`). Ordinary target drift is informational only;
    /// non-empty `composition_diagnostics` (e.g., cross-device merged cycles
    /// or unreadable `fork-preset-includes.*.json` files) flips `needs_owner`.
    #[serde(default)]
    pub preset_drift: PresetDriftHealthSummary,
}

/// Summary of one bound target with outstanding preset drift in [`PresetDriftHealthSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TargetPresetDriftSummaryItem {
    pub target_id: String,
    pub target_display_name: String,
    pub target_kind: String,
    pub reachability: String,
    pub bound_preset_count: usize,
    pub in_sync_count: usize,
    pub missing_count: usize,
    pub excluded_present_count: usize,
    pub blocked_count: usize,
    pub ad_hoc_extra_count: usize,
}

/// Strictly read-only preset-binding drift & composition diagnostics summary
/// attached to [`HealthReport`]. Works on `SkillStore::open_read_only` and
/// pre-`v12` databases with zero disk writes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PresetDriftHealthSummary {
    pub bound_targets_count: usize,
    pub drifted_targets_count: usize,
    pub missing_count: usize,
    pub excluded_present_count: usize,
    pub blocked_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drifted_targets: Vec<TargetPresetDriftSummaryItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub composition_diagnostics: Vec<PresetCompositionDiagnostic>,
    /// Populated when reading preset composition diagnostics or evaluating
    /// target preset drift fails (e.g. corrupted diagnostics JSON or SQLite
    /// query error). Flips `needs_owner = true` so `/health` fails closed
    /// instead of reporting an unevaluated section as healthy
    /// (`AGY-W9-W2-8`, `CODEX-W9-W2-7`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspection_error: Option<String>,
}

/// One global/shared deployment whose live pointer status is `foreign_replaced`
/// or `missing` during read-only inspection (`F5` / `A-5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeploymentIntegrityItem {
    pub deployment_id: String,
    pub skill_id: String,
    pub skill_name: String,
    pub target_id: String,
    pub target_label: String,
    pub target_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_link_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_hint: Option<String>,
    #[serde(default)]
    pub can_relink: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relink_blocked_reason: Option<String>,
}

/// One positively verified dangling symlink/junction on a reachable target root —
/// either a tracked deployment (`deployment_id: Some(...)`, remediate via
/// Forget/Relink) or an unmanaged scanned `target_entries` row (`entry_id: Some(...)`,
/// remediate via `targets clean-broken <entry_id>`) (`A-6`, `CODEX-W8-W2-13`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrokenLinkIntegrityItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
    /// `"tracked_deployment"` or `"unmanaged_entry"`.
    pub source_kind: String,
    pub target_id: String,
    pub target_label: String,
    pub relative_path: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
    #[serde(default)]
    pub can_remove: bool,
    #[serde(default)]
    pub can_relink: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

/// Strictly read-only deployment integrity and skill-identity summary attached
/// to [`HealthReport`]. Never writes to SQLite or disk, so it works on both
/// live and `SkillStore::open_read_only` (`PRAGMA query_only = ON`) handles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeploymentIntegrityReport {
    pub foreign_replaced_count: usize,
    pub foreign_replaced: Vec<DeploymentIntegrityItem>,
    pub missing_deployment_count: usize,
    pub missing_deployments: Vec<DeploymentIntegrityItem>,
    pub broken_link_count: usize,
    pub broken_links: Vec<BrokenLinkIntegrityItem>,
    pub identity_collision_count: usize,
    pub slug_mismatch_count: usize,
    pub identity_report: LibraryIdentityReportDto,
    pub hindsight_diverged_count: usize,
    #[serde(default)]
    pub inspection_incomplete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inspection_warnings: Vec<String>,
}

impl Default for DeploymentIntegrityReport {
    fn default() -> Self {
        Self {
            foreign_replaced_count: 0,
            foreign_replaced: Vec::new(),
            missing_deployment_count: 0,
            missing_deployments: Vec::new(),
            broken_link_count: 0,
            broken_links: Vec::new(),
            identity_collision_count: 0,
            slug_mismatch_count: 0,
            identity_report: LibraryIdentityReportDto {
                total_skills_scanned: 0,
                duplicate_frontmatter_groups: Vec::new(),
                slug_name_mismatches: Vec::new(),
            },
            hindsight_diverged_count: 0,
            inspection_incomplete: false,
            inspection_warnings: Vec::new(),
        }
    }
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
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        build_report_in_pass(store, checks)
    })
}

fn build_report_in_pass(
    store: &SkillStore,
    checks: Option<Checks>,
) -> Result<HealthReport, AppError> {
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
    let deployment_integrity = deployment_integrity_health(store);
    let preset_drift = preset_drift_health(store);

    Ok(HealthReport {
        generated_at: now.to_rfc3339(),
        checked,
        needs_owner: !updates.groups.is_empty()
            || !updates.unrecorded_checks.is_empty()
            || backup.needs_owner
            || legacy_adoption.is_some()
            || !preset_drift.composition_diagnostics.is_empty()
            || preset_drift.inspection_error.is_some(),
        updates,
        backup,
        remotes,
        automatic_rounds,
        legacy_adoption,
        local_edits,
        deployment_integrity,
        preset_drift,
    })
}

/// Strictly read-only preset-to-target drift and composition diagnostics
/// summary (`Wave 2`). Ordinary drift is informational only (never trips
/// `needs_owner`); non-empty `composition_diagnostics` or any read/decode
/// failure (`inspection_error`) DOES flip `needs_owner` (`AGY-W9-W2-8`,
/// `CODEX-W9-W2-7`).
fn preset_drift_health(store: &SkillStore) -> PresetDriftHealthSummary {
    let mut summary = PresetDriftHealthSummary::default();
    let mut errors: Vec<String> = Vec::new();

    match preset_composition::list_composition_diagnostics(store) {
        Ok(diagnostics) => {
            summary.composition_diagnostics = diagnostics;
        }
        Err(err) => {
            let msg = format!("could not read preset composition diagnostics: {}", err.message);
            log::warn!("health report: {msg}");
            summary
                .composition_diagnostics
                .push(PresetCompositionDiagnostic {
                    preset_id: String::new(),
                    included_preset_id: None,
                    kind: "unreadable_diagnostics".to_string(),
                    message: err.message,
                });
            errors.push(msg);
        }
    }

    let reports = match preset_bindings::evaluate_all_target_preset_drifts(store) {
        Ok(reports) => reports,
        Err(err) => {
            let msg = format!("could not evaluate preset drift: {}", err.message);
            log::warn!("health report: {msg}");
            errors.push(msg);
            summary.inspection_error = Some(errors.join("; "));
            return summary;
        }
    };
    summary.bound_targets_count = reports.len();
    for report in reports {
        let blocked = report.blocked_disabled_count + report.blocked_foreign_count;
        summary.missing_count += report.missing_count;
        summary.excluded_present_count += report.excluded_present_count;
        summary.blocked_count += blocked;
        if report.missing_count > 0 || report.excluded_present_count > 0 || blocked > 0 {
            summary.drifted_targets.push(TargetPresetDriftSummaryItem {
                target_id: report.target_id,
                target_display_name: report.target_display_name,
                target_kind: report.target_kind.as_str().to_string(),
                reachability: report.reachability,
                bound_preset_count: report.bound_presets.len(),
                in_sync_count: report.in_sync_count,
                missing_count: report.missing_count,
                excluded_present_count: report.excluded_present_count,
                blocked_count: blocked,
                ad_hoc_extra_count: report.ad_hoc_extra_count,
            });
        }
    }
    summary.drifted_targets_count = summary.drifted_targets.len();
    if !errors.is_empty() {
        summary.inspection_error = Some(errors.join("; "));
    }
    summary
}

/// Strictly read-only deployment integrity, broken-link, and library identity
/// inspection (`F5`, `B-8`, `B-11`, `CODEX-W8-W2-1`, `CODEX-W8-W2-13`).
/// Zero SQLite writes, zero disk writes, strictly non-waking for stopped WSL
/// distributions, and fail-visible (`inspection_incomplete`) when any probe or
/// query cannot be completed.
fn cached_target_protection_guard<'a>(
    store: &SkillStore,
    target_by_id: &HashMap<&str, &DeploymentTargetRecord>,
    guard_cache: &'a mut HashMap<String, Result<target_sync::TargetProtectionGuard, String>>,
    target_id: &str,
) -> Option<&'a Result<target_sync::TargetProtectionGuard, String>> {
    if !guard_cache.contains_key(target_id) {
        let target = target_by_id.get(target_id).copied()?;
        let effective_root = skill_identity::effective_target_skills_dir(store, target);
        if effective_root.trim().is_empty()
            || skill_identity::is_offline_or_stopped_wsl_path(&effective_root).is_some()
        {
            return None;
        }
        let loaded = target_sync::TargetProtectionGuard::load(Path::new(&effective_root))
            .map_err(|err| format!("{err:#}"));
        guard_cache.insert(target_id.to_string(), loaded);
    }
    guard_cache.get(target_id)
}

fn evaluate_foreign_relink_eligibility(
    store: &SkillStore,
    target_by_id: &HashMap<&str, &DeploymentTargetRecord>,
    guard_cache: &mut HashMap<String, Result<target_sync::TargetProtectionGuard, String>>,
    target_id: &str,
    relative_path: &str,
    target_path: &str,
    skill_name: &str,
) -> (bool, Option<String>) {
    let slot = Path::new(target_path);
    match skill_identity::resolve_path_non_waking(slot, false, false) {
        NonWakingPathStatus::Resolved {
            entry_kind: EntryKind::Symlink | EntryKind::Junction,
            ..
        } => {}
        NonWakingPathStatus::Resolved { is_dir: true, .. } => {
            return (
                false,
                Some(
                    "Occupied by a real directory on disk; move it aside manually or Forget Record to keep it external"
                        .to_string(),
                ),
            );
        }
        NonWakingPathStatus::Resolved { is_dir: false, .. } => {
            return (
                false,
                Some(
                    "Occupied by a regular file on disk; move it aside manually or Forget Record to keep it external"
                        .to_string(),
                ),
            );
        }
        NonWakingPathStatus::UnavailableOffline { reason } => {
            return (false, Some(format!("Target is offline ({reason})")));
        }
        _ => {
            return (
                false,
                Some(
                    "Slot is not a symlink or junction on disk; refresh or Forget Record instead"
                        .to_string(),
                ),
            );
        }
    }

    match cached_target_protection_guard(store, target_by_id, guard_cache, target_id) {
        Some(Ok(guard)) => {
            if let Some(reason) = guard.protected_reason(relative_path, slot, Some(skill_name)) {
                (false, Some(format!("Protected entry ({reason})")))
            } else {
                (true, None)
            }
        }
        Some(Err(err)) => (
            false,
            Some(format!(
                "Target protection metadata could not be verified ({err})"
            )),
        ),
        None => (
            false,
            Some("Target root is unavailable or offline; cannot verify re-link safety".to_string()),
        ),
    }
}

fn evaluate_protection_for_broken_link(
    store: &SkillStore,
    target_by_id: &HashMap<&str, &DeploymentTargetRecord>,
    guard_cache: &mut HashMap<String, Result<target_sync::TargetProtectionGuard, String>>,
    target_id: &str,
    relative_path: &str,
    entry_path: &Path,
    frontmatter_name: Option<&str>,
) -> (bool, Option<String>) {
    match cached_target_protection_guard(store, target_by_id, guard_cache, target_id) {
        Some(Ok(guard)) => {
            if let Some(reason) =
                guard.protected_reason(relative_path, entry_path, frontmatter_name)
            {
                (
                    false,
                    Some(format!("Protected entry ({reason}); cannot modify automatically")),
                )
            } else {
                (true, None)
            }
        }
        Some(Err(err)) => (
            false,
            Some(format!(
                "Target protection metadata could not be verified ({err})"
            )),
        ),
        None => (
            false,
            Some("Target root is unavailable or offline; rescan when available".to_string()),
        ),
    }
}

fn deployment_integrity_health(store: &SkillStore) -> DeploymentIntegrityReport {
    let mut report = DeploymentIntegrityReport::default();
    let mut seen_warnings: HashSet<String> = HashSet::new();
    let mut push_warning = |report: &mut DeploymentIntegrityReport, msg: String| {
        report.inspection_incomplete = true;
        if seen_warnings.insert(msg.clone()) {
            report.inspection_warnings.push(msg);
        }
    };

    let targets = match store.list_deployment_targets() {
        Ok(targets) => targets,
        Err(err) => {
            log::warn!("health report: could not list deployment targets: {err}");
            push_warning(
                &mut report,
                format!("Could not read deployment targets: {err}"),
            );
            Vec::new()
        }
    };
    let target_by_id: HashMap<&str, &DeploymentTargetRecord> =
        targets.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut protection_guard_cache: HashMap<
        String,
        Result<target_sync::TargetProtectionGuard, String>,
    > = HashMap::new();

    // 1. Live read-only pointer check across enabled GlobalAgent & SharedDir targets.
    match crate::commands::inbox::inspect_deployment_pointers_readonly(store, None) {
        Ok(pointer_report) => {
            for skipped in pointer_report.skipped_targets {
                push_warning(
                    &mut report,
                    format!(
                        "Skipped deployment pointer check on {} ({}): {}",
                        skipped.display_name, skipped.target_id, skipped.reason
                    ),
                );
            }
            for warning in pointer_report.unverified_warnings {
                push_warning(&mut report, warning);
            }
            for item in pointer_report.items {
                if item.is_broken_link {
                    let already_tracked = report.broken_links.iter().any(|existing| {
                        skill_identity::same_physical_entry_non_waking(
                            Path::new(&existing.path),
                            Path::new(&item.target_path),
                        )
                    });
                    let (tracked_can_relink, tracked_blocked_reason) =
                        evaluate_protection_for_broken_link(
                            store,
                            &target_by_id,
                            &mut protection_guard_cache,
                            &item.target_id,
                            &item.relative_path,
                            Path::new(&item.target_path),
                            Some(&item.skill_name),
                        );
                    if !already_tracked {
                        report.broken_links.push(BrokenLinkIntegrityItem {
                            entry_id: None,
                            deployment_id: Some(item.deployment_id.clone()),
                            skill_id: Some(item.skill_id.clone()),
                            skill_name: Some(item.skill_name.clone()),
                            source_kind: "tracked_deployment".to_string(),
                            target_id: item.target_id.clone(),
                            target_label: item.target_display_name.clone(),
                            relative_path: item.relative_path.clone(),
                            path: item.target_path.clone(),
                            link_target: item.actual_link_target.clone(),
                            can_remove: false,
                            can_relink: tracked_can_relink,
                            blocked_reason: if tracked_can_relink {
                                None
                            } else {
                                tracked_blocked_reason.clone()
                            },
                        });
                    }
                    if item.observed_status == "foreign_replaced" {
                        report.foreign_replaced.push(DeploymentIntegrityItem {
                            deployment_id: item.deployment_id,
                            skill_id: item.skill_id,
                            skill_name: item.skill_name,
                            target_id: item.target_id,
                            target_label: item.target_display_name,
                            target_path: item.target_path,
                            actual_link_target: item.actual_link_target,
                            owner_hint: item.owner_hint,
                            can_relink: tracked_can_relink,
                            relink_blocked_reason: if tracked_can_relink {
                                None
                            } else {
                                tracked_blocked_reason
                            },
                        });
                    }
                    continue;
                }

                match item.observed_status.as_str() {
                    "foreign_replaced" => {
                        let (can_relink, relink_blocked_reason) = evaluate_foreign_relink_eligibility(
                            store,
                            &target_by_id,
                            &mut protection_guard_cache,
                            &item.target_id,
                            &item.relative_path,
                            &item.target_path,
                            &item.skill_name,
                        );
                        report.foreign_replaced.push(DeploymentIntegrityItem {
                            deployment_id: item.deployment_id,
                            skill_id: item.skill_id,
                            skill_name: item.skill_name,
                            target_id: item.target_id,
                            target_label: item.target_display_name,
                            target_path: item.target_path,
                            actual_link_target: item.actual_link_target,
                            owner_hint: item.owner_hint,
                            can_relink,
                            relink_blocked_reason,
                        });
                    }
                    "missing" => {
                        report.missing_deployments.push(DeploymentIntegrityItem {
                            deployment_id: item.deployment_id,
                            skill_id: item.skill_id,
                            skill_name: item.skill_name,
                            target_id: item.target_id,
                            target_label: item.target_display_name,
                            target_path: item.target_path,
                            actual_link_target: item.actual_link_target,
                            owner_hint: item.owner_hint,
                            can_relink: false,
                            relink_blocked_reason: None,
                        });
                    }
                    _ => {}
                }
            }
        }
        Err(err) => {
            log::warn!("health report: could not inspect deployment pointers: {err}");
            push_warning(
                &mut report,
                format!("Could not inspect deployment pointers: {err}"),
            );
        }
    }

    let dep_order = |a: &DeploymentIntegrityItem, b: &DeploymentIntegrityItem| {
        a.target_label
            .cmp(&b.target_label)
            .then_with(|| a.skill_name.cmp(&b.skill_name))
            .then_with(|| a.deployment_id.cmp(&b.deployment_id))
    };
    report.foreign_replaced.sort_by(dep_order);
    report.missing_deployments.sort_by(dep_order);
    report.foreign_replaced_count = report.foreign_replaced.len();
    report.missing_deployment_count = report.missing_deployments.len();

    // 2. Persisted BrokenLink entries still positively dangling on reachable
    //    non-offline roots, plus Hindsight divergence count.
    let entries = match store.list_target_entries(None) {
        Ok(entries) => entries,
        Err(err) => {
            log::warn!("health report: could not list target entries: {err}");
            push_warning(
                &mut report,
                format!("Could not read target entries: {err}"),
            );
            Vec::new()
        }
    };
    let effective_home = target_registry::effective_home_dir();
    let central_skills_dir = central_repo::skills_dir();
    let mut seen_hindsight_paths: Vec<PathBuf> = Vec::new();
    let mut root_status_cache: HashMap<String, bool> = HashMap::new();

    for entry in &entries {
        if entry.ownership_class != OwnershipClass::BrokenLink
            && entry.owner_hint.as_deref() != Some(OWNER_HINT_HINDSIGHT)
        {
            continue;
        }
        let Some(target) = target_by_id.get(entry.target_id.as_str()).copied() else {
            continue;
        };
        let effective_root = skill_identity::effective_target_skills_dir(store, target);
        let root_ok = match root_status_cache.get(&target.id).copied() {
            Some(ok) => ok,
            None => {
                let ok = if effective_root.trim().is_empty() {
                    push_warning(
                        &mut report,
                        format!(
                            "Skipped entry inspection on {} ({}): empty skills_dir",
                            target.display_name, target.id
                        ),
                    );
                    false
                } else if let Some(reason) =
                    skill_identity::is_offline_or_stopped_wsl_path(&effective_root)
                {
                    push_warning(
                        &mut report,
                        format!(
                            "Skipped entry inspection on {} ({}): {reason}",
                            target.display_name, target.id
                        ),
                    );
                    false
                } else {
                    match skill_identity::resolve_path_non_waking(
                        Path::new(&effective_root),
                        true,
                        false,
                    ) {
                        NonWakingPathStatus::Resolved { is_dir: true, .. } => true,
                        NonWakingPathStatus::UnavailableOffline { reason } => {
                            push_warning(
                                &mut report,
                                format!(
                                    "Skipped entry inspection on {} ({}): {reason}",
                                    target.display_name, target.id
                                ),
                            );
                            false
                        }
                        NonWakingPathStatus::HopLimitOrLoop { .. } => {
                            push_warning(
                                &mut report,
                                format!(
                                    "Skipped entry inspection on {} ({}): target root exceeded symlink hop limit or looped",
                                    target.display_name, target.id
                                ),
                            );
                            false
                        }
                        NonWakingPathStatus::IoError(msg) => {
                            push_warning(
                                &mut report,
                                format!(
                                    "Skipped entry inspection on {} ({}): {msg}",
                                    target.display_name, target.id
                                ),
                            );
                            false
                        }
                        _ => false,
                    }
                };
                root_status_cache.insert(target.id.clone(), ok);
                ok
            }
        };
        if !root_ok {
            continue;
        }

        let entry_path = if entry.relative_path.trim().is_empty() {
            PathBuf::from(&entry.found_path)
        } else {
            target_sync::safety::join_rel_segments(Path::new(&effective_root), &entry.relative_path)
        };

        if entry.ownership_class == OwnershipClass::BrokenLink {
            match skill_identity::resolve_path_non_waking(&entry_path, false, false) {
                NonWakingPathStatus::Resolved {
                    resolved_path,
                    entry_kind: EntryKind::Symlink | EntryKind::Junction,
                    ..
                } => match skill_identity::resolve_path_non_waking(&resolved_path, true, false) {
                    NonWakingPathStatus::Broken {
                        first_leaf_link_target,
                    } => {
                        let already_reported = report.broken_links.iter().any(|existing| {
                            skill_identity::same_physical_entry_non_waking(
                                Path::new(&existing.path),
                                &entry_path,
                            )
                        });
                        if !already_reported {
                            let link_target = first_leaf_link_target
                                .as_deref()
                                .map(ownership_classifier::clean_link_target_display)
                                .or_else(|| entry.link_target.clone());
                            let guard_ref = match cached_target_protection_guard(
                                store,
                                &target_by_id,
                                &mut protection_guard_cache,
                                &target.id,
                            ) {
                                Some(Ok(g)) => Some(Ok(g)),
                                Some(Err(e)) => Some(Err(e.as_str())),
                                None => None,
                            };
                            let (can_remove, blocked_reason) =
                                crate::commands::inbox::evaluate_broken_link_removal_eligibility_readonly(
                                    store,
                                    &target.id,
                                    &effective_root,
                                    entry,
                                    guard_ref,
                                );
                            report.broken_links.push(BrokenLinkIntegrityItem {
                                entry_id: Some(entry.id.clone()),
                                deployment_id: None,
                                skill_id: None,
                                skill_name: None,
                                source_kind: "unmanaged_entry".to_string(),
                                target_id: target.id.clone(),
                                target_label: target.display_name.clone(),
                                relative_path: entry.relative_path.clone(),
                                path: entry_path.to_string_lossy().to_string(),
                                link_target,
                                can_remove,
                                can_relink: false,
                                blocked_reason,
                            });
                        }
                    }
                    NonWakingPathStatus::HopLimitOrLoop { .. } => {
                        push_warning(
                            &mut report,
                            format!(
                                "Skipped broken-link verification for '{}' on {}: symlink chain exceeded hop limit or looped",
                                entry.relative_path, target.display_name
                            ),
                        );
                    }
                    NonWakingPathStatus::UnavailableOffline { reason } => {
                        push_warning(
                            &mut report,
                            format!(
                                "Skipped broken-link verification for '{}' on {}: {reason}",
                                entry.relative_path, target.display_name
                            ),
                        );
                    }
                    NonWakingPathStatus::IoError(msg) => {
                        push_warning(
                            &mut report,
                            format!(
                                "Could not verify link '{}' on {}: {msg}",
                                entry.relative_path, target.display_name
                            ),
                        );
                    }
                    // Repaired link or inconclusive missing-tail: do not report as broken.
                    NonWakingPathStatus::Resolved { .. }
                    | NonWakingPathStatus::MissingTail { .. } => {}
                },
                NonWakingPathStatus::HopLimitOrLoop { .. } => {
                    push_warning(
                        &mut report,
                        format!(
                            "Skipped broken-link verification for '{}' on {}: path exceeded symlink hop limit or looped",
                            entry.relative_path, target.display_name
                        ),
                    );
                }
                NonWakingPathStatus::UnavailableOffline { reason } => {
                    push_warning(
                        &mut report,
                        format!(
                            "Skipped broken-link verification for '{}' on {}: {reason}",
                            entry.relative_path, target.display_name
                        ),
                    );
                }
                NonWakingPathStatus::IoError(msg) => {
                    push_warning(
                        &mut report,
                        format!(
                            "Could not inspect '{}' on {}: {msg}",
                            entry.relative_path, target.display_name
                        ),
                    );
                }
                _ => {}
            }
        } else if entry.owner_hint.as_deref() == Some(OWNER_HINT_HINDSIGHT) {
            if !seen_hindsight_paths
                .iter()
                .any(|p| skill_identity::same_physical_entry_non_waking(p, &entry_path))
            {
                let mut ctx = OwnershipContext::new(Path::new(&effective_root))
                    .with_central_skills_dir(&central_skills_dir);
                if let Some(ref home) = effective_home {
                    ctx = ctx.with_effective_home(home);
                }
                match ownership_classifier::classify_unmanaged_entry(
                    &ctx,
                    &UnmanagedEntryInput {
                        entry_path: &entry_path,
                        relative_path: &entry.relative_path,
                        frontmatter_name: entry.frontmatter_name.as_deref(),
                    },
                ) {
                    Ok(dec) => {
                        if dec.diverged_from_canonical {
                            report.hindsight_diverged_count += 1;
                        }
                    }
                    Err(err) => {
                        push_warning(
                            &mut report,
                            format!(
                                "Could not verify Hindsight copy '{}' on {}: {err:#}",
                                entry.relative_path, target.display_name
                            ),
                        );
                    }
                }
                seen_hindsight_paths.push(entry_path);
            }
        }
    }

    // Also probe the well-known Antigravity Hindsight copy even before any scan.
    if let Some(ref home) = effective_home {
        let agy_root = home.join(".gemini").join("config").join("skills");
        let agy_hindsight = agy_root.join("hindsight-coding-agent");
        if matches!(
            skill_identity::resolve_path_non_waking(&agy_hindsight, false, false),
            NonWakingPathStatus::Resolved { is_dir: true, .. }
        ) && !seen_hindsight_paths
            .iter()
            .any(|p| skill_identity::same_physical_entry_non_waking(p, &agy_hindsight))
        {
            let ctx = OwnershipContext::new(&agy_root)
                .with_effective_home(home)
                .with_central_skills_dir(&central_skills_dir);
            if let Ok(dec) = ownership_classifier::classify_unmanaged_entry(
                &ctx,
                &UnmanagedEntryInput {
                    entry_path: &agy_hindsight,
                    relative_path: "hindsight-coding-agent",
                    frontmatter_name: Some("hindsight-coding-agent"),
                },
            ) {
                if dec.diverged_from_canonical {
                    report.hindsight_diverged_count += 1;
                }
            }
        }
    }

    report.broken_links.sort_by(|a, b| {
        a.target_label
            .cmp(&b.target_label)
            .then_with(|| a.relative_path.cmp(&b.relative_path))
            .then_with(|| a.source_kind.cmp(&b.source_kind))
            .then_with(|| a.deployment_id.cmp(&b.deployment_id))
            .then_with(|| a.entry_id.cmp(&b.entry_id))
    });
    report.broken_link_count = report.broken_links.len();

    // 3. Library-wide frontmatter identity collision & slug mismatch audit.
    match skill_identity::audit_library_identity(store) {
        Ok(identity_report) => {
            report.identity_collision_count = identity_report.duplicate_frontmatter_groups.len();
            report.slug_mismatch_count = identity_report.slug_name_mismatches.len();
            report.identity_report = identity_report;
        }
        Err(err) => {
            log::warn!("health report: could not audit library identity: {err}");
            push_warning(
                &mut report,
                format!("Could not audit library identity: {err}"),
            );
        }
    }

    report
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
    let current_hold = auto_round_state::current_hold(skill);
    // sm-3b2 (`AGY-W10-W1-2`, `CODEX-W10-W1-11`): when a subsequent check or
    // update failed strictly AFTER the hold was recorded (`update_status ==
    // "error"` with `last_check_error` and `last_checked_at > hold.held_at`),
    // skip BOTH the remembered `fork-auto-hold` AND the matching SQLite
    // `audit_hold` slot so `/health` surfaces the active failure.
    let newer_error_supersedes_hold = current_hold
        .as_ref()
        .is_some_and(|hold| has_newer_error_than_hold(skill, hold));
    if let Some(hold) = current_hold {
        if !newer_error_supersedes_hold {
            return assessed(held_state(Some(hold.outcome)), Some(remembered_hold(&hold)));
        }
    }
    if !newer_error_supersedes_hold {
        if let Some(outcome) = audit_hold {
            let logged = HoldDetail {
                automatic: false,
                remote_revision: None,
                held_at: None,
            };
            return assessed(held_state(outcome), Some(logged));
        }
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

/// Whether `skill` recorded an active check/update failure strictly after
/// `hold` was recorded (`sm-3b2`).
fn has_newer_error_than_hold(skill: &SkillRecord, hold: &AutoHold) -> bool {
    skill.update_status == "error"
        && skill_error(skill).is_some()
        && skill
            .last_checked_at
            .is_some_and(|checked_at| checked_at > hold.held_at)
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

    #[test]
    fn deployment_integrity_works_read_only_and_reports_foreign_broken_identity_and_hindsight() {
        use crate::commands::inbox::scan_deployment_target_internal;
        use crate::core::skill_store::SkillTargetRecord;
        use crate::core::target_registry::{DeploymentTargetRecord, TargetKind};

        let lib = test_lib();
        let store = &lib.store;
        let home = lib._tmp.path().join("home");

        // 1. Seed same-frontmatter-name collision pair: `handoff` and `handoff-2` (both `name: handoff`).
        let (handoff, _handoff_dir) = insert_skill(store, "handoff", "local");
        let handoff2_dir = central_repo::skills_dir().join("handoff-2");
        fs::create_dir_all(&handoff2_dir).unwrap();
        fs::write(
            handoff2_dir.join("SKILL.md"),
            "---\nname: handoff\ndescription: second handoff\n---\nv2\n",
        )
        .unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "handoff-2".to_string(),
                name: "handoff-2".to_string(),
                description: Some("second handoff".to_string()),
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: handoff2_dir.to_string_lossy().to_string(),
                content_hash: Some(crate::core::content_hash::hash_directory(&handoff2_dir).unwrap()),
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: Some(1),
                last_check_error: None,
            })
            .unwrap();

        // 2. Seed global:claude_code deployment whose link was repointed to ~/.agents/skills/orca-cli.
        let claude_skills = home.join(".claude").join("skills");
        let agents_orca = home.join(".agents").join("skills").join("orca-cli");
        fs::create_dir_all(&claude_skills).unwrap();
        fs::create_dir_all(&agents_orca).unwrap();
        fs::write(agents_orca.join("SKILL.md"), "---\nname: orca-cli\n---\n# orca\n").unwrap();

        let dep_link = claude_skills.join("orca-cli");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&agents_orca, &dep_link).is_err() {
                junction::create(&agents_orca, &dep_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&agents_orca, &dep_link).unwrap();
        }

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_skills.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "st-orca".to_string(),
                skill_id: handoff.id.clone(),
                tool: "claude_code".to_string(),
                target_path: dep_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: handoff.content_hash.clone(),
            })
            .unwrap();

        // 3. Seed an unmanaged dangling link in claude_skills and scan it into target_entries.
        let gone_src = lib._tmp.path().join("gone-health-skill");
        fs::create_dir_all(&gone_src).unwrap();
        fs::write(gone_src.join("SKILL.md"), "---\nname: gone\n---\n").unwrap();
        let broken_link = claude_skills.join("dangling-health");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&gone_src, &broken_link).is_err() {
                junction::create(&gone_src, &broken_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&gone_src, &broken_link).unwrap();
        }
        fs::remove_dir_all(&gone_src).unwrap();
        scan_deployment_target_internal(store, "global:claude_code").unwrap();

        // Reset deployment status back to stale "ok" to prove read-only HealthReport detects live drift without writing!
        store
            .in_write_transaction(|conn| {
                conn.execute("UPDATE deployments SET status = 'ok'", [])?;
                Ok(())
            })
            .unwrap();

        // 4. Seed divergent Hindsight copy in ~/.gemini/config/skills vs ~/.agents/skills.
        let shared_hindsight = home.join(".agents").join("skills").join("hindsight-coding-agent");
        let agy_hindsight = home
            .join(".gemini")
            .join("config")
            .join("skills")
            .join("hindsight-coding-agent");
        fs::create_dir_all(&shared_hindsight).unwrap();
        fs::create_dir_all(&agy_hindsight).unwrap();
        fs::write(
            shared_hindsight.join("SKILL.md"),
            "---\nname: hindsight-coding-agent\n---\nshort copy\n",
        )
        .unwrap();
        fs::write(
            agy_hindsight.join("SKILL.md"),
            "---\nname: hindsight-coding-agent\n---\ndiverged large copy\n",
        )
        .unwrap();

        // Check on live store AND on strictly read-only SkillStore (`PRAGMA query_only = ON`).
        let live_report = build(store).unwrap();
        let ro_store = SkillStore::open_read_only(&central_repo::db_path()).unwrap();
        let ro_report = build(&ro_store).unwrap();

        for report in [&live_report, &ro_report] {
            assert!(!report.needs_owner);
            let di = &report.deployment_integrity;
            assert_eq!(di.foreign_replaced_count, 1);
            assert_eq!(di.foreign_replaced[0].owner_hint.as_deref(), Some("orca"));
            assert_eq!(di.broken_link_count, 1);
            assert_eq!(di.broken_links[0].relative_path, "dangling-health");
            assert_eq!(di.identity_collision_count, 1);
            assert_eq!(
                di.identity_report.duplicate_frontmatter_groups[0].frontmatter_name,
                "handoff"
            );
            assert_eq!(di.slug_mismatch_count, 1);
            assert_eq!(di.hindsight_diverged_count, 1);
        }

        // Verify HealthReport did NOT mutate SQLite deployments.status.
        let deps = store.list_deployments_for_target("global:claude_code").unwrap();
        assert_eq!(deps[0].status, "ok");
    }

    #[test]
    fn w2_r1_deployment_integrity_separates_tracked_broken_links_and_flags_incomplete() {
        use crate::core::skill_identity::OfflineRootGuard;
        use crate::core::skill_store::SkillTargetRecord;
        use crate::core::target_registry::{DeploymentTargetRecord, TargetKind};

        let lib = test_lib();
        let store = &lib.store;
        let home = lib._tmp.path().join("home");

        let (sk_broken, _) = insert_skill(store, "tracked-dangling", "local");
        let (sk_absent, _) = insert_skill(store, "tracked-absent", "local");
        let (sk_chain, _) = insert_skill(store, "tracked-18hop", "local");

        let claude_skills = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_skills.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // 1. Tracked dangling symlink -> MUST appear in broken_links with deployment_id: Some(...), NOT missing_deployments.
        let gone_src = lib._tmp.path().join("gone-tracked-dest");
        fs::create_dir_all(&gone_src).unwrap();
        let tracked_dangling_link = claude_skills.join("tracked-dangling");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&gone_src, &tracked_dangling_link).is_err() {
                junction::create(&gone_src, &tracked_dangling_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&gone_src, &tracked_dangling_link).unwrap();
        }
        fs::remove_dir_all(&gone_src).unwrap();

        store
            .insert_target(&SkillTargetRecord {
                id: "st-tracked-dangling".to_string(),
                skill_id: sk_broken.id.clone(),
                tool: "claude_code".to_string(),
                target_path: tracked_dangling_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        // 2. Absent tracked deployment (leaf does not exist) -> MUST appear in missing_deployments.
        let absent_path = claude_skills.join("tracked-absent");
        store
            .insert_target(&SkillTargetRecord {
                id: "st-tracked-absent".to_string(),
                skill_id: sk_absent.id.clone(),
                tool: "claude_code".to_string(),
                target_path: absent_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        // 3. 18-hop symlink chain terminating at the real skill dir -> NOT broken, sets inspection_incomplete!
        let hops_dir = lib._tmp.path().join("health-hops");
        fs::create_dir_all(&hops_dir).unwrap();
        let mut prev = PathBuf::from(&sk_chain.central_path);
        for i in (1..=17).rev() {
            let hop = hops_dir.join(format!("hop-{i:02}"));
            #[cfg(windows)]
            {
                if std::os::windows::fs::symlink_dir(&prev, &hop).is_err() {
                    junction::create(&prev, &hop).unwrap();
                }
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&prev, &hop).unwrap();
            }
            prev = hop;
        }
        let chain_link = claude_skills.join("tracked-18hop");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&prev, &chain_link).is_err() {
                junction::create(&prev, &chain_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&prev, &chain_link).unwrap();
        }
        store
            .insert_target(&SkillTargetRecord {
                id: "st-tracked-18hop".to_string(),
                skill_id: sk_chain.id.clone(),
                tool: "claude_code".to_string(),
                target_path: chain_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: None,
            })
            .unwrap();

        // 4. Offline target root -> sets inspection_incomplete without waking.
        let offline_root = lib._tmp.path().join("offline-codex-root");
        fs::create_dir_all(&offline_root).unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:codex".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "codex".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Codex".to_string(),
                skills_dir: offline_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let _offline = OfflineRootGuard::new(vec![offline_root]);
        let report = build(store).unwrap();
        let di = &report.deployment_integrity;

        assert_eq!(
            di.missing_deployment_count, 1,
            "only absent deployment belongs in missing_deployments: {:?}",
            di.missing_deployments
        );
        assert_eq!(di.missing_deployments[0].skill_id, sk_absent.id);

        assert_eq!(
            di.broken_link_count, 1,
            "tracked dangling link belongs in broken_links (and 18-hop must NOT): {:?}",
            di.broken_links
        );
        assert_eq!(di.broken_links[0].entry_id, None);
        assert!(di.broken_links[0].deployment_id.is_some());
        assert_eq!(di.broken_links[0].source_kind, "tracked_deployment");
        assert_eq!(di.broken_links[0].skill_id.as_deref(), Some(sk_broken.id.as_str()));

        assert!(
            di.inspection_incomplete,
            "18-hop chain and offline root must set inspection_incomplete"
        );
        assert!(
            di.inspection_warnings.len() >= 2,
            "expected warnings for both 18-hop and offline target: {:?}",
            di.inspection_warnings
        );
    }

    #[test]
    fn w3_r1_health_deployment_integrity_surfaces_relink_and_broken_link_eligibility() {
        use crate::core::target_registry::{DeploymentRecord, DeploymentTargetRecord, TargetKind};

        let lib = test_lib();
        let store = &lib.store;
        let home = central_repo::home_base_dir().parent().unwrap().to_path_buf();
        let claude_skills = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_skills.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let (sk_link, _) = insert_skill(store, "foreign-link", "local");
        let (sk_real, _) = insert_skill(store, "foreign-real", "local");

        // 1. Foreign symlink -> can_relink = true
        let ext_dir = lib._tmp.path().join("ext-target");
        fs::create_dir_all(&ext_dir).unwrap();
        fs::write(ext_dir.join("SKILL.md"), "---\nname: foreign-link\n---\n").unwrap();
        let link_slot = claude_skills.join("foreign-link");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&ext_dir, &link_slot).is_err() {
                junction::create(&ext_dir, &link_slot).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&ext_dir, &link_slot).unwrap();
        }

        // 2. Real directory replacing tracked symlink -> can_relink = false with reason
        let real_slot = claude_skills.join("foreign-real");
        fs::create_dir_all(&real_slot).unwrap();
        fs::write(real_slot.join("SKILL.md"), "---\nname: foreign-real\n---\n").unwrap();

        // 3. One eligible unmanaged broken link + one `.bundled_manifest`-protected broken link
        let gone_a = lib._tmp.path().join("gone-a");
        let gone_b = lib._tmp.path().join("gone-b");
        fs::create_dir_all(&gone_a).unwrap();
        fs::create_dir_all(&gone_b).unwrap();
        let broken_ok = claude_skills.join("broken-ok");
        let broken_protected = claude_skills.join("bundled-broken");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&gone_a, &broken_ok).is_err() {
                junction::create(&gone_a, &broken_ok).unwrap();
            }
            if std::os::windows::fs::symlink_dir(&gone_b, &broken_protected).is_err() {
                junction::create(&gone_b, &broken_protected).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&gone_a, &broken_ok).unwrap();
            std::os::unix::fs::symlink(&gone_b, &broken_protected).unwrap();
        }
        fs::remove_dir_all(&gone_a).unwrap();
        fs::remove_dir_all(&gone_b).unwrap();
        fs::write(
            claude_skills.join(".bundled_manifest"),
            "bundled-broken:abc123\n",
        )
        .unwrap();

        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-flink".to_string(),
                skill_id: sk_link.id.clone(),
                target_id: "global:claude_code".to_string(),
                relative_path: "foreign-link".to_string(),
                target_path: link_slot.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: sk_link.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-freal".to_string(),
                skill_id: sk_real.id.clone(),
                target_id: "global:claude_code".to_string(),
                relative_path: "foreign-real".to_string(),
                target_path: real_slot.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: sk_real.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        crate::commands::inbox::scan_deployment_target_internal(store, "global:claude_code")
            .unwrap();

        let report = build(store).unwrap();
        let di = &report.deployment_integrity;

        let link_item = di
            .foreign_replaced
            .iter()
            .find(|i| i.deployment_id == "dep-flink")
            .expect("foreign symlink item");
        assert!(link_item.can_relink);
        assert!(link_item.relink_blocked_reason.is_none());

        let real_item = di
            .foreign_replaced
            .iter()
            .find(|i| i.deployment_id == "dep-freal")
            .expect("foreign real dir item");
        assert!(!real_item.can_relink);
        assert!(
            real_item
                .relink_blocked_reason
                .as_deref()
                .unwrap_or("")
                .contains("real directory"),
            "got: {:?}",
            real_item.relink_blocked_reason
        );

        let ok_broken = di
            .broken_links
            .iter()
            .find(|b| b.relative_path == "broken-ok")
            .expect("eligible broken link");
        assert!(ok_broken.can_remove);
        assert!(!ok_broken.can_relink);
        assert!(ok_broken.blocked_reason.is_none());

        let prot_broken = di
            .broken_links
            .iter()
            .find(|b| b.relative_path == "bundled-broken")
            .expect("protected broken link");
        assert!(!prot_broken.can_remove);
        assert!(!prot_broken.can_relink);
        assert!(
            prot_broken
                .blocked_reason
                .as_deref()
                .unwrap_or("")
                .contains(".bundled_manifest"),
            "got: {:?}",
            prot_broken.blocked_reason
        );
    }

    #[test]
    fn w3_r2_health_report_broken_link_eligibility_detects_repointed_dangling_link() {
        use crate::core::target_registry::{DeploymentTargetRecord, TargetKind};

        let lib = test_lib();
        let store = &lib.store;
        let home = lib._tmp.path().join("home");
        let claude_skills = home.join(".claude").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_skills.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let make_link = |src: &Path, dst: &Path| {
            #[cfg(windows)]
            {
                if std::os::windows::fs::symlink_dir(src, dst).is_err() {
                    junction::create(src, dst).unwrap();
                }
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(src, dst).unwrap();
            }
        };

        let gone_fresh = lib._tmp.path().join("gone-health-fresh");
        let gone_old = lib._tmp.path().join("gone-health-old");
        let gone_new = lib._tmp.path().join("gone-health-new");
        for d in [&gone_fresh, &gone_old, &gone_new] {
            fs::create_dir_all(d).unwrap();
        }

        let link_fresh = claude_skills.join("fresh-dangling");
        let link_repointed = claude_skills.join("repointed-dangling");
        make_link(&gone_fresh, &link_fresh);
        make_link(&gone_old, &link_repointed);
        fs::remove_dir_all(&gone_fresh).unwrap();
        fs::remove_dir_all(&gone_old).unwrap();

        crate::commands::inbox::scan_deployment_target_internal(store, "global:claude_code")
            .unwrap();

        // Repoint `repointed-dangling` to a different missing destination after scan.
        #[cfg(windows)]
        let _ = fs::remove_dir(&link_repointed);
        #[cfg(not(windows))]
        let _ = fs::remove_file(&link_repointed);
        make_link(&gone_new, &link_repointed);
        fs::remove_dir_all(&gone_new).unwrap();

        let report = build(store).unwrap();
        let di = &report.deployment_integrity;

        let fresh = di
            .broken_links
            .iter()
            .find(|b| b.relative_path == "fresh-dangling")
            .expect("fresh broken link");
        assert!(fresh.can_remove);
        assert!(fresh.blocked_reason.is_none());

        let repointed = di
            .broken_links
            .iter()
            .find(|b| b.relative_path == "repointed-dangling")
            .expect("repointed broken link");
        assert!(!repointed.can_remove);
        assert!(
            repointed
                .blocked_reason
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("rescan"),
            "repointed broken link in Health must require rescan, got: {:?}",
            repointed.blocked_reason
        );
    }

    #[test]
    fn w2_preset_drift_health_is_informational_while_composition_diagnostics_flag_needs_owner() {
        let lib = test_lib();
        let store = &lib.store;

        // Seed two presets and one skill, bind to a target without deploying so
        // ordinary drift (`missing_count == 1`) exists.
        let skill_dir = central_repo::skills_dir().join("s-health-drift");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "---\nname: s-health-drift\n---\n").unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "s-health-drift".into(),
                name: "s-health-drift".into(),
                description: None,
                source_type: "local".into(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: skill_dir.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".into(),
                update_status: "local_only".into(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        for (pid, name) in [("p-health-a", "Health A"), ("p-health-b", "Health B")] {
            store
                .insert_scenario(&crate::core::skill_store::ScenarioRecord {
                    id: pid.into(),
                    name: name.into(),
                    description: None,
                    icon: None,
                    sort_order: 0,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
        }
        store
            .add_skill_to_scenario("p-health-a", "s-health-drift")
            .unwrap();

        let target_dir = lib._tmp.path().join("health-drift-agent");
        fs::create_dir_all(&target_dir).unwrap();
        let target = DeploymentTargetRecord {
            id: target_registry::global_target_id("health_drift_agent"),
            kind: target_registry::TargetKind::GlobalAgent,
            agent_key: "health_drift_agent".into(),
            instance_key: None,
            project_id: None,
            display_name: "Health Drift Agent".into(),
            skills_dir: target_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".into()),
            auto_link_identical: false,
            discovery_source: "manual".into(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&target).unwrap();
        preset_bindings::bind_preset_to_target(store, &target.id, "p-health-a").unwrap();

        // Read-only store handle must succeed with zero writes; ordinary drift
        // is informational and does NOT flip `needs_owner`.
        let ro_store = SkillStore::open_read_only(&central_repo::db_path()).unwrap();
        let report = build(&ro_store).unwrap();
        assert!(!report.needs_owner, "ordinary preset drift must not flip needs_owner");
        assert_eq!(report.preset_drift.bound_targets_count, 1);
        assert_eq!(report.preset_drift.drifted_targets_count, 1);
        assert_eq!(report.preset_drift.missing_count, 1);
        assert!(report.preset_drift.composition_diagnostics.is_empty());

        // Inject a cross-device merged cycle via metadata reindex -> records
        // non-fatal diagnostic that DOES flip `needs_owner`!
        crate::core::sync_metadata::write_all_from_db(store).unwrap();
        let file_a = preset_composition::includes_file_path("p-health-a").unwrap();
        let file_b = preset_composition::includes_file_path("p-health-b").unwrap();
        crate::core::sync_metadata::atomic_write_json(
            &file_a,
            &serde_json::json!({
                "schema_version": 1,
                "preset_id": "p-health-a",
                "includes": [{ "preset_id": "p-health-b", "sort_order": 0 }]
            }),
        )
        .unwrap();
        crate::core::sync_metadata::atomic_write_json(
            &file_b,
            &serde_json::json!({
                "schema_version": 1,
                "preset_id": "p-health-b",
                "includes": [{ "preset_id": "p-health-a", "sort_order": 0 }]
            }),
        )
        .unwrap();
        crate::core::sync_metadata::reindex_from_metadata(store).unwrap();

        let ro_after = SkillStore::open_read_only(&central_repo::db_path()).unwrap();
        let report_after = build(&ro_after).unwrap();
        assert!(
            report_after.needs_owner,
            "composition cycle diagnostics must flip needs_owner"
        );
        assert_eq!(report_after.preset_drift.composition_diagnostics.len(), 1);
        assert_eq!(
            report_after.preset_drift.composition_diagnostics[0].kind,
            "cycle_skipped"
        );
    }

    #[test]
    fn w2_r1_health_fails_closed_on_malformed_diagnostics_and_drift_query_failure() {
        let lib = test_lib();
        let store = &lib.store;

        // 1. Corrupted `preset_composition_diagnostics` JSON must flip `needs_owner`
        //    and surface visibly in JSON and plain text instead of failing open.
        store
            .set_setting("preset_composition_diagnostics", "{not valid json")
            .unwrap();
        let report = build(store).unwrap();
        assert!(
            report.needs_owner,
            "malformed composition diagnostics JSON must flip needs_owner"
        );
        assert!(
            report.preset_drift.inspection_error.is_some(),
            "inspection_error must be set on unreadable diagnostics JSON"
        );
        assert!(report
            .preset_drift
            .composition_diagnostics
            .iter()
            .any(|d| d.kind == "unreadable_diagnostics"));
        let plain = super::tests::health_cli::render_plain(&report);
        assert!(plain.contains("Preset inspection failed"), "{plain}");
        let rendered = super::tests::health_cli::run(store, false, true).unwrap();
        let exit_code = match rendered.finish() {
            Ok(()) => 0,
            Err(err) => super::tests::health_cli::exit_code_for(&err),
        };
        assert_eq!(exit_code, 3, "malformed diagnostics must exit with code 3");

        // 2. Clear diagnostics and break `target_preset_bindings` schema so drift
        //    query returns an actual SQLite error (distinct from a pre-v12 absent table).
        store
            .set_setting("preset_composition_diagnostics", "[]")
            .unwrap();
        store
            .in_write_transaction(|conn| {
                conn.execute_batch(
                    "DROP TABLE target_preset_bindings;
                     CREATE TABLE target_preset_bindings (broken_col INTEGER);",
                )
            })
            .unwrap();
        let drift_err_report = build(store).unwrap();
        assert!(
            drift_err_report.needs_owner,
            "actual drift query error must flip needs_owner"
        );
        assert!(
            drift_err_report
                .preset_drift
                .inspection_error
                .as_deref()
                .is_some_and(|m| m.contains("could not evaluate preset drift")),
            "expected drift error in inspection_error: {:?}",
            drift_err_report.preset_drift.inspection_error
        );
        let drift_plain = super::tests::health_cli::render_plain(&drift_err_report);
        assert!(
            drift_plain.contains("Preset inspection failed"),
            "{drift_plain}"
        );
        assert!(
            drift_plain.contains("preset drift inspection failed"),
            "{drift_plain}"
        );
        let drift_rendered = super::tests::health_cli::run(store, false, true).unwrap();
        let drift_exit_code = match drift_rendered.finish() {
            Ok(()) => 0,
            Err(err) => super::tests::health_cli::exit_code_for(&err),
        };
        assert_eq!(
            drift_exit_code, 3,
            "failed drift query must exit with code 3"
        );
    }

    #[test]
    fn sm_3b2_newer_update_error_supersedes_older_auto_hold_in_health_report() {
        let lib = test_lib();
        let store = &lib.store;

        let dir = central_repo::skills_dir().join("held-then-errored");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\nname: held-then-errored\n---\n").unwrap();

        let hold_time = 1_700_000_000_000i64;
        let newer_error_time = hold_time + 60_000;
        let record = SkillRecord {
            id: "held-then-errored".to_string(),
            name: "held-then-errored".to_string(),
            description: None,
            source_type: "git".to_string(),
            source_ref: Some("https://github.com/acme/repo.git".to_string()),
            source_ref_resolved: Some("https://github.com/acme/repo.git".to_string()),
            source_subpath: None,
            source_branch: None,
            source_revision: Some("rev-old".to_string()),
            remote_revision: Some("rev-new".to_string()),
            central_path: dir.to_string_lossy().to_string(),
            content_hash: None,
            enabled: true,
            created_at: hold_time,
            updated_at: hold_time,
            status: "ok".to_string(),
            update_status: "error".to_string(),
            last_checked_at: Some(newer_error_time),
            last_check_error: Some("Failed to install: Access is denied (os error 5)".to_string()),
        };
        store.insert_skill(&record).unwrap();

        // Record a real bound auto-hold via `auto_round_state`, then stamp its
        // `held_at` earlier than `last_checked_at` to reproduce sm-3b2.
        {
            let _attempt = auto_round_state::AutomaticAttempt::begin(&record.id);
            let pending = [crate::commands::skills::PendingRemoval {
                location: "library".to_string(),
                path: "gone.md".to_string(),
            }];
            auto_round_state::remember_hold_unlocked(&record, "rev-new", &pending);
        }
        let mut hold = auto_round_state::auto_hold(&record.id)
            .expect("auto_round_state should have recorded a bound hold");
        hold.held_at = hold_time;
        crate::core::fork_files::write(
            crate::core::fork_files::ForkConcern::AutoHold,
            &record.id,
            &hold,
        )
        .unwrap();
        assert!(
            auto_round_state::current_hold(&record).is_some(),
            "hold fixture must genuinely bind to record"
        );

        // Also populate the matching SQLite `audit_active_hold:<id>` slot just
        // like production `audit_policy` does (`AGY-W10-W1-2`, `CODEX-W10-W1-11`).
        store
            .set_setting(
                &format!("audit_active_hold:{}", record.id),
                r#"{"hold":"episode-1","held_as":"held_removals"}"#,
            )
            .unwrap();
        assert!(
            audit_policy::active_holds(store)
                .unwrap()
                .contains_key(&record.id),
            "fixture must carry both fork-auto-hold and SQLite audit_hold"
        );

        // 1. Newer error (`last_checked_at > held_at`) must supersede BOTH holds
        //    and surface as Failed with its error message and needs_owner = true.
        let report = build(store).unwrap();
        assert!(report.needs_owner);
        assert_eq!(
            report.updates.counts.get(&SkillState::Failed).copied().unwrap_or(0),
            1
        );
        assert_eq!(
            report
                .updates
                .counts
                .get(&SkillState::HeldRemovals)
                .copied()
                .unwrap_or(0),
            0
        );
        let group = report
            .updates
            .groups
            .iter()
            .find(|g| g.skills.iter().any(|s| s.id == record.id))
            .expect("skill should appear in owner groups");
        assert_eq!(group.cause, SkillState::Failed);
        assert_eq!(
            group.error.as_deref(),
            Some("Failed to install: Access is denied (os error 5)")
        );

        // 2. Equal timestamps (`last_checked_at == held_at`): hold still wins.
        hold.held_at = newer_error_time;
        crate::core::fork_files::write(
            crate::core::fork_files::ForkConcern::AutoHold,
            &record.id,
            &hold,
        )
        .unwrap();
        let equal_report = build(store).unwrap();
        assert!(equal_report.needs_owner);
        assert_eq!(
            equal_report
                .updates
                .counts
                .get(&SkillState::HeldRemovals)
                .copied()
                .unwrap_or(0),
            1
        );
        assert_eq!(
            equal_report
                .updates
                .counts
                .get(&SkillState::Failed)
                .copied()
                .unwrap_or(0),
            0
        );

        // 3. Hold strictly newer than `last_checked_at`: hold still wins.
        hold.held_at = newer_error_time + 60_000;
        crate::core::fork_files::write(
            crate::core::fork_files::ForkConcern::AutoHold,
            &record.id,
            &hold,
        )
        .unwrap();
        let held_report = build(store).unwrap();
        assert!(held_report.needs_owner);
        assert_eq!(
            held_report
                .updates
                .counts
                .get(&SkillState::HeldRemovals)
                .copied()
                .unwrap_or(0),
            1
        );
        assert_eq!(
            held_report
                .updates
                .counts
                .get(&SkillState::Failed)
                .copied()
                .unwrap_or(0),
            0
        );
    }

    #[test]
    fn health_report_marks_inspection_incomplete_and_never_flags_wsl_deployment_missing_on_probe_timeout()
    {
        use crate::core::target_registry::hermes_profiles::{
            self, WslRunningProbeResult, WSL_RUNNING_PROBE_TIMEOUT,
        };
        use crate::core::target_registry::{DeploymentRecord, DeploymentTargetRecord, TargetKind};

        let lib = test_lib();
        let store = &lib.store;
        let _guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
            WslRunningProbeResult::TimedOut(WSL_RUNNING_PROBE_TIMEOUT),
        ));
        let (skill, _) = insert_skill(store, "wsl-timeout-skill", "git");

        let wsl_root = r"\\wsl.localhost\stopped-test-distro-sm-a9x\home\u\.freehand\skills";
        let wsl_slot =
            r"\\wsl.localhost\stopped-test-distro-sm-a9x\home\u\.freehand\skills\wsl-timeout-skill";
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:freehand".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "freehand".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Freehand".to_string(),
                skills_dir: wsl_root.to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "custom_tool".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-wsl-timeout".to_string(),
                skill_id: skill.id.clone(),
                target_id: "global:freehand".to_string(),
                relative_path: "wsl-timeout-skill".to_string(),
                target_path: wsl_slot.to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        let report = build(store).unwrap();
        assert!(
            report.deployment_integrity.inspection_incomplete,
            "timed-out WSL probe must mark deployment_integrity.inspection_incomplete"
        );
        assert_eq!(
            report.deployment_integrity.missing_deployment_count, 0,
            "timed-out WSL probe must never misclassify WSL deployments as missing on disk"
        );
        assert!(report.deployment_integrity.missing_deployments.is_empty());
        assert!(
            report
                .deployment_integrity
                .inspection_warnings
                .iter()
                .any(|w| w.contains("wsl_probe_timed_out:stopped-test-distro-sm-a9x")),
            "expected wsl_probe_timed_out warning, got: {:?}",
            report.deployment_integrity.inspection_warnings
        );
    }

    #[test]
    fn health_report_reuses_single_wsl_probe_across_multi_root_pass_and_reprobes_on_next_call() {
        use crate::core::target_registry::hermes_profiles::{
            self, WslRunningProbeResult, WSL_RUNNING_PROBE_TIMEOUT,
        };
        use crate::core::target_registry::{
            DeploymentRecord, DeploymentTargetRecord, OwnershipClass, TargetEntryRecord,
            TargetKind, UserDisposition,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let lib = test_lib();
        let store = &lib.store;
        let (skill, _) = insert_skill(store, "wsl-pass-skill", "git");

        for (id, distro) in [
            ("global:freehand", "wsl-pass-a"),
            ("instance:hermes:wsl:pass-b", "wsl-pass-b"),
        ] {
            let root = format!(r"\\wsl.localhost\{distro}\home\u\.hermes\skills");
            store
                .upsert_deployment_target(&DeploymentTargetRecord {
                    id: id.to_string(),
                    kind: if id.starts_with("global:") {
                        TargetKind::GlobalAgent
                    } else {
                        TargetKind::AgentInstance
                    },
                    agent_key: if id.starts_with("global:") {
                        "freehand".to_string()
                    } else {
                        "hermes".to_string()
                    },
                    instance_key: id.strip_prefix("instance:hermes:").map(str::to_string),
                    project_id: None,
                    display_name: format!("WSL {distro}"),
                    skills_dir: root.clone(),
                    disabled_dir: None,
                    recursive_scan: false,
                    sync_mode_override: Some("copy".to_string()),
                    auto_link_identical: false,
                    discovery_source: "wsl_manual".to_string(),
                    enabled: true,
                    hidden: false,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            store
                .upsert_deployment(&DeploymentRecord {
                    id: format!("dep-{distro}"),
                    skill_id: skill.id.clone(),
                    target_id: id.to_string(),
                    relative_path: "wsl-pass-skill".to_string(),
                    target_path: format!(r"{root}\wsl-pass-skill"),
                    mode: "copy".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: skill.content_hash.clone(),
                    deployed_tree_oid: None,
                })
                .unwrap();
            store
                .upsert_target_entry(&TargetEntryRecord {
                    id: format!("entry-{distro}"),
                    target_id: id.to_string(),
                    relative_path: "broken-item".to_string(),
                    found_path: format!(r"{root}\broken-item"),
                    frontmatter_name: Some("broken-item".to_string()),
                    fingerprint: None,
                    link_target: None,
                    ownership_class: OwnershipClass::BrokenLink,
                    matched_skill_id: None,
                    owner_hint: None,
                    user_disposition: UserDisposition::Inbox,
                    first_seen_at: 1,
                    last_seen_at: 1,
                })
                .unwrap();
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(Mutex::new(WslRunningProbeResult::TimedOut(
            WSL_RUNNING_PROBE_TIMEOUT,
        )));
        let calls_ref = Arc::clone(&calls);
        let state_ref = Arc::clone(&state);
        let _runner = hermes_profiles::scoped_test_wsl_probe_runner(Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            state_ref.lock().unwrap().clone()
        }));

        // First health_report pass inspects multiple WSL targets (pointers + persisted entries)
        // using EXACTLY 1 WSL probe.
        let r1 = build(store).unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "multi-target health_report pass must invoke WSL probe exactly once"
        );
        assert!(r1.deployment_integrity.inspection_incomplete);
        assert!(r1
            .deployment_integrity
            .inspection_warnings
            .iter()
            .any(|w| w.contains("wsl_probe_timed_out:wsl-pass-a")));

        // Immediate second health_report pass re-probes fresh and sees the updated outcome.
        *state.lock().unwrap() = WslRunningProbeResult::Confirmed(Vec::new());
        let r2 = build(store).unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "second distinct health_report pass must re-probe fresh"
        );
        assert!(r2
            .deployment_integrity
            .inspection_warnings
            .iter()
            .any(|w| w.contains("wsl_distro_stopped:wsl-pass-a")));
    }
}
