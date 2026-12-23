//! Per-deployment base tree tracking, symmetric 3-way target/library sync,
//! and opt-in copy-to-symlink conversion (`sm-w5y.4`).
//!
//! Replaces mtime-based sync guessing with exact 5-state classification using
//! per-deployment Git trees pinned in `cache_dir()/baselines.git` under
//! `refs/deployments/<deployment_id>`. All 3-way merges reuse
//! `core::skill_update_merge::{merge_text, exposure}` and never write conflict
//! markers to disk.

mod merge_plan;
pub(crate) mod safety;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::core::audit_log::AuditDraft;
use crate::core::baseline::{
    self, is_checkpoint_source, record_checkpoint_unlocked, validate_manifest_rel_path,
    BaselineFile, CommittedRefPin, DeploymentTreeData, IgnoreFile,
};
use crate::core::change_notes::MAX_NOTE_CHARS;
use crate::core::skill_identity;
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::skill_update_merge::exposure::{
    ensure_replacement_keeps_local_only, ensure_update_keeps_local_only, CheckFiles, Written,
};
use crate::core::skill_update_merge::{self, ConflictKind};
use crate::core::target_registry::hermes_profiles;
use crate::core::target_registry::{
    self, DeploymentRecord, DeploymentTargetRecord, OwnershipClass, TargetKind, UserDisposition,
};
use crate::core::{content_hash, file_watcher, sync_engine, tool_service};

#[allow(unused_imports)]
pub(crate) use safety::{
    capture_managed_manifest, ensure_no_symlink_ancestors, inspect_protected_entries,
    manifests_equal, park_recovery_dir, swap_dir_with_symlink_deferred,
    unsupported_symlink_target_reason, validated_library_dir, validated_target_path,
    CommittedSymlinkSwap, DirManifest, FullInventory, ObservedSkillDir, TargetMutationLock,
    TargetProtectionGuard,
};

use safety::{
    carry_over_local_only_files, manifest_from_tree_data, place_new_dir_checked_deferred,
    preserve_shared_dir_modes, swap_dir_checked_deferred, two_phase_swap_dirs_deferred,
    StagedTargetSync,
};

// ── public DTOs ──

/// Exact sync classification of one deployment against its central library copy
/// and its last-synced `deployed_tree_oid` base tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetSyncState {
    /// Symlink or junction resolving to the skill's central library directory.
    LinkedInSync,
    /// Copy whose managed content, `.gitignore` rules, and (on Unix) exec bits match central.
    InSync,
    /// Central matches `base`; target copy has edits -> safe fast-forward pull.
    TargetEdited,
    /// Target copy matches `base`; central has edits -> safe fast-forward push.
    LibraryAhead,
    /// Both central and target changed relative to `base` -> 3-way merge.
    Diverged,
    /// Copy differs from central and no verified `deployed_tree_oid` base tree is available.
    DivergedNoBase,
    /// Recorded target path does not exist on disk.
    Missing,
    /// Recorded target path was replaced by an unexpected type or foreign symlink.
    ForeignReplaced,
}

impl TargetSyncState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinkedInSync => "linked_in_sync",
            Self::InSync => "in_sync",
            Self::TargetEdited => "target_edited",
            Self::LibraryAhead => "library_ahead",
            Self::Diverged => "diverged",
            Self::DivergedNoBase => "diverged_no_base",
            Self::Missing => "missing",
            Self::ForeignReplaced => "foreign_replaced",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentSyncStatus {
    pub deployment_id: String,
    pub skill_id: String,
    pub skill_name: String,
    pub target_id: String,
    pub target_display_name: String,
    pub relative_path: String,
    pub target_path: String,
    pub mode: String,
    pub state: TargetSyncState,
    pub has_base_tree: bool,
    pub deployed_tree_oid: Option<String>,
    pub clean_auto_mergeable: bool,
    pub differing_files: Vec<String>,
    pub library_changed_files: Vec<String>,
    pub target_changed_files: Vec<String>,
    pub conflicting_files: Vec<String>,
    /// Authoritative backend eligibility for `convert_copy_to_symlink` (`CODEX-W3-9`).
    #[serde(default)]
    pub can_convert_to_symlink: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cannot_convert_reason: Option<String>,
}

/// Outcome of `pull_from_target` or `push_to_target` (or their `--dry-run` previews).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSyncOutcome {
    pub ok: bool,
    pub dry_run: bool,
    pub action: String,
    pub deployment_id: String,
    pub skill_id: String,
    pub skill_name: String,
    pub target_id: String,
    pub target_display_name: String,
    pub state_before: TargetSyncState,
    pub state_after: TargetSyncState,
    pub changed: bool,
    pub deployed_tree_oid: Option<String>,
    pub affected_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserved_local_only: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refreshed_siblings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_siblings: Vec<String>,
    pub checkpoint_updated: bool,
}

/// Caller choice for one conflicting file during `merge_with_target`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum TargetResolutionChoice {
    KeepLibrary,
    KeepTarget,
    CustomContent { content: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetFileResolution {
    pub path: String,
    #[serde(flatten)]
    pub choice: TargetResolutionChoice,
}

/// One conflicting file returned when `merge_with_target` cannot auto-merge cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetMergeConflictDto {
    pub path: String,
    pub kind: ConflictKind,
    pub description: String,
    pub base_content: Option<String>,
    pub library_content: Option<String>,
    pub target_content: Option<String>,
    /// Explicit side presence so binary modify-vs-delete conflicts identify which
    /// side deleted the file even when binary text contents are omitted (`CODEX-W3-11`).
    pub base_present: bool,
    pub library_present: bool,
    pub target_present: bool,
    pub is_binary: bool,
}

/// Result of `merge_with_target`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TargetMergeOutcome {
    Conflicts {
        deployment_id: String,
        skill_id: String,
        skill_name: String,
        target_id: String,
        dry_run: bool,
        /// Deterministic SHA-256 witness over `(deployment_id, base_tree_oid,
        /// center inventory, target inventory)` used to bind user resolutions to
        /// the exact trees reviewed (`CODEX-W3-6`).
        merge_witness: String,
        /// True when `expected_witness` was supplied and no longer matches live disk
        /// state; zero disk writes occurred and `conflicts` holds the full fresh preview.
        #[serde(default)]
        witness_stale: bool,
        auto_merged_files: Vec<String>,
        conflicts: Vec<TargetMergeConflictDto>,
    },
    Merged {
        deployment_id: String,
        skill_id: String,
        skill_name: String,
        target_id: String,
        dry_run: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge_witness: Option<String>,
        state_before: TargetSyncState,
        deployed_tree_oid: Option<String>,
        auto_merged_files: Vec<String>,
        resolved_files: Vec<String>,
        kept_library_files: Vec<String>,
        took_target_files: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        preserved_library_local_only: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        preserved_target_local_only: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refreshed_siblings: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped_siblings: Vec<String>,
        checkpoint_updated: bool,
    },
}

/// One differing managed file between the central library skill and a target copy (`CODEX-W3-5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSkillDiffFileDto {
    pub path: String,
    /// `"added"` (present only in target), `"removed"` (present only in library), or `"modified"`.
    pub status: String,
    /// `"text"` | `"binary"` | `"too_large"` | `"permission_only"`
    pub content_kind: String,
    pub library_present: bool,
    pub target_present: bool,
    pub library_text: Option<String>,
    pub target_text: Option<String>,
    pub unified_diff: Option<String>,
    pub executable_library: bool,
    pub executable_target: bool,
}

/// Read-only managed-file comparison between a central library skill and either a
/// tracked deployment or an unmanaged matched inbox entry (`CODEX-W3-5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSkillDiffDto {
    pub target_id: String,
    pub target_display_name: String,
    pub skill_id: String,
    pub skill_name: String,
    pub relative_path: String,
    pub target_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_entry_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<TargetSyncState>,
    pub files: Vec<TargetSkillDiffFileDto>,
}

/// Result of converting a single `InSync` copy deployment to a directory symlink.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvertToSymlinkResult {
    pub ok: bool,
    pub dry_run: bool,
    pub changed: bool,
    pub deployment_id: String,
    pub skill_id: String,
    pub skill_name: String,
    pub target_id: String,
    pub relative_path: String,
    pub target_path: String,
    pub mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkIdenticalItem {
    pub target_id: String,
    pub target_display_name: String,
    pub relative_path: String,
    pub target_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Result of 1-click bulk `link_identical_for_target` (or its `--dry-run` preview).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkIdenticalReport {
    pub ok: bool,
    pub dry_run: bool,
    pub linked: Vec<LinkIdenticalItem>,
    pub skipped_bundled_or_hub: Vec<LinkIdenticalItem>,
    pub skipped_diverged: Vec<LinkIdenticalItem>,
    pub skipped_unsupported_target: Vec<LinkIdenticalItem>,
    pub failed: Vec<LinkIdenticalItem>,
}

// ── shared helpers exported pub(crate) for Stage 1B ──

/// Effective enabled predicate for a deployment: requires the deployment row,
/// its parent target, and (for global agents) the global tool toggle to all be
/// enabled (`CODEX-W2-7`).
pub(crate) fn is_deployment_effectively_enabled(
    dep: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    disabled_tools: &[String],
) -> bool {
    dep.enabled
        && target.enabled
        && (target.kind != TargetKind::GlobalAgent
            || !disabled_tools.iter().any(|k| k == &target.agent_key))
}

/// Serialize `forget_deployment` under `TargetMutationLock` (`RepoLock` ->
/// per-target lock) so concurrent sync/convert/adopt cannot race with forget
/// or leave orphaned `refs/deployments/<id>` pins (`CODEX-W2-17`).
pub fn forget_deployment_locked(
    store: &SkillStore,
    deployment_id: &str,
    mark_external_owned: bool,
) -> Result<Option<DeploymentRecord>> {
    let Some(existing) = store.get_deployment(deployment_id)? else {
        return Ok(None);
    };
    let _lock = TargetMutationLock::acquire(&existing.target_id, "forget deployment")?;
    let removed =
        store.forget_deployment_db_only_preserving_siblings(deployment_id, mark_external_owned)?;
    if let Some(ref dep) = removed {
        baseline::forget_deployment_tree(&dep.id);
    }
    Ok(removed)
}

/// Locked DB-only deployment removal with an optional non-waking missing-on-disk
/// witness check (`CODEX-W8-W3-1`).
///
/// When `require_missing_on_disk` is `true`, verifies under `TargetMutationLock`
/// that the target root is reachable without waking stopped WSL and that NO
/// entry (symlink, junction, directory, file, or dangling link) exists at the
/// deployment slot before dropping the SQLite row.
pub fn forget_deployment_locked_checked(
    store: &SkillStore,
    deployment_id: &str,
    mark_external_owned: bool,
    require_missing_on_disk: bool,
) -> std::result::Result<Option<DeploymentRecord>, crate::core::error::AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        forget_deployment_locked_checked_in_pass(
            store,
            deployment_id,
            mark_external_owned,
            require_missing_on_disk,
        )
    })
}

fn forget_deployment_locked_checked_in_pass(
    store: &SkillStore,
    deployment_id: &str,
    mark_external_owned: bool,
    require_missing_on_disk: bool,
) -> std::result::Result<Option<DeploymentRecord>, crate::core::error::AppError> {
    use crate::core::error::{AppError, TargetConflictDetail};
    use crate::core::skill_identity::{self, NonWakingPathStatus};

    let Some(preview) = store.get_deployment(deployment_id).map_err(AppError::db)? else {
        return Ok(None);
    };
    let _lock = TargetMutationLock::acquire(&preview.target_id, "forget deployment")
        .map_err(|err| AppError::io(format!("{err:#}")))?;

    let Some(existing) = store.get_deployment(deployment_id).map_err(AppError::db)? else {
        return Ok(None);
    };

    if require_missing_on_disk {
        let target = store
            .get_deployment_target(&existing.target_id)
            .map_err(AppError::db)?
            .ok_or_else(|| {
                AppError::target_conflict(
                    format!(
                        "Cannot verify missing deployment '{}': target '{}' is no longer registered",
                        existing.id, existing.target_id
                    ),
                    vec![TargetConflictDetail {
                        path: existing.target_path.clone(),
                        reason: "target missing".to_string(),
                    }],
                )
            })?;

        let effective_root = skill_identity::effective_target_skills_dir(store, &target);
        if effective_root.trim().is_empty() {
            return Err(AppError::target_conflict(
                format!(
                    "Cannot verify missing deployment on target '{}': skills_dir is empty",
                    target.display_name
                ),
                vec![TargetConflictDetail {
                    path: existing.target_path.clone(),
                    reason: "empty skills_dir".to_string(),
                }],
            ));
        }

        if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(&effective_root) {
            return Err(AppError::target_conflict(
                format!(
                    "Cannot verify missing deployment on offline target '{}': {reason}",
                    target.display_name
                ),
                vec![TargetConflictDetail {
                    path: effective_root,
                    reason,
                }],
            ));
        }

        let root_path = Path::new(&effective_root);
        match skill_identity::resolve_path_non_waking(root_path, true, false) {
            NonWakingPathStatus::Resolved { is_dir: true, .. }
            | NonWakingPathStatus::MissingTail { .. } => {}
            NonWakingPathStatus::Resolved { is_dir: false, .. } => {
                return Err(AppError::target_conflict(
                    format!(
                        "Cannot verify missing deployment on target '{}': skills root is not a directory",
                        target.display_name
                    ),
                    vec![TargetConflictDetail {
                        path: effective_root,
                        reason: "target root is not a directory".to_string(),
                    }],
                ));
            }
            NonWakingPathStatus::UnavailableOffline { reason } => {
                return Err(AppError::target_conflict(
                    format!(
                        "Cannot verify missing deployment on offline target '{}': {reason}",
                        target.display_name
                    ),
                    vec![TargetConflictDetail {
                        path: effective_root,
                        reason,
                    }],
                ));
            }
            NonWakingPathStatus::Broken { .. }
            | NonWakingPathStatus::HopLimitOrLoop { .. }
            | NonWakingPathStatus::IoError(_) => {
                return Err(AppError::target_conflict(
                    format!(
                        "Cannot verify missing deployment on target '{}': target root is inaccessible",
                        target.display_name
                    ),
                    vec![TargetConflictDetail {
                        path: effective_root,
                        reason: "target root inaccessible".to_string(),
                    }],
                ));
            }
        }

        let rel_path = safety::validate_relative_path(&existing.relative_path)
            .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
        let current_slot = safety::join_rel_segments(root_path, &rel_path);
        let recorded_raw = existing.target_path.trim();
        if recorded_raw.is_empty() || recorded_raw.starts_with("global://") {
            return Err(AppError::target_conflict(
                "Recorded deployment path differs from current target root or is no longer missing on disk; refresh first",
                vec![TargetConflictDetail {
                    path: existing.target_path.clone(),
                    reason: "recorded deployment path is missing or unresolved".to_string(),
                }],
            ));
        }
        if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(recorded_raw) {
            return Err(AppError::target_conflict(
                format!(
                    "Cannot verify missing deployment at recorded path '{recorded_raw}': {reason}"
                ),
                vec![TargetConflictDetail {
                    path: recorded_raw.to_string(),
                    reason,
                }],
            ));
        }
        let recorded_slot = Path::new(recorded_raw);

        let verify_missing_slot = |slot_path: &Path, label: &str| -> std::result::Result<(PathBuf, PathBuf), AppError> {
            match skill_identity::resolve_path_non_waking(slot_path, false, true) {
                NonWakingPathStatus::MissingTail {
                    existing_ancestor,
                    tail,
                } => Ok((existing_ancestor, tail)),
                NonWakingPathStatus::Resolved { .. } => Err(AppError::target_conflict(
                    "Recorded deployment path differs from current target root or is no longer missing on disk; refresh first",
                    vec![TargetConflictDetail {
                        path: slot_path.to_string_lossy().to_string(),
                        reason: format!("{label} exists on disk"),
                    }],
                )),
                NonWakingPathStatus::UnavailableOffline { reason } => Err(AppError::target_conflict(
                    format!(
                        "Cannot verify missing deployment at '{}': {reason}",
                        slot_path.display()
                    ),
                    vec![TargetConflictDetail {
                        path: slot_path.to_string_lossy().to_string(),
                        reason,
                    }],
                )),
                NonWakingPathStatus::Broken { .. }
                | NonWakingPathStatus::HopLimitOrLoop { .. }
                | NonWakingPathStatus::IoError(_) => Err(AppError::target_conflict(
                    format!(
                        "Cannot verify missing deployment at '{}': path is inaccessible",
                        slot_path.display()
                    ),
                    vec![TargetConflictDetail {
                        path: slot_path.to_string_lossy().to_string(),
                        reason: "path inaccessible".to_string(),
                    }],
                )),
            }
        };

        let (cur_anc, cur_tail) = verify_missing_slot(&current_slot, "current target slot")?;
        let (rec_anc, rec_tail) = verify_missing_slot(recorded_slot, "recorded deployment slot")?;

        // Fail closed (`CODEX-W8-W3-1`): require affirmative OS physical identity
        // equality of the deepest existing ancestor directories AND component-exact
        // codepoint equality of their missing tails (zero Unicode/ASCII case-folding,
        // so distinct NTFS siblings like `Key` vs Kelvin `Key` never equate).
        let ancestors_agree = matches!(
            (
                skill_identity::physical_entry_id_non_waking(&cur_anc),
                skill_identity::physical_entry_id_non_waking(&rec_anc),
            ),
            (Some(cur_anc_id), Some(rec_anc_id)) if cur_anc_id == rec_anc_id
        );
        let tails_agree = match (
            exact_missing_tail_components(&cur_tail),
            exact_missing_tail_components(&rec_tail),
        ) {
            (Some(cur_comps), Some(rec_comps)) => cur_comps == rec_comps,
            _ => false,
        };
        let slots_agree = ancestors_agree && tails_agree;

        if !slots_agree {
            return Err(AppError::target_conflict(
                "Recorded deployment path differs from current target root or is no longer missing on disk; refresh first",
                vec![TargetConflictDetail {
                    path: recorded_raw.to_string(),
                    reason: format!(
                        "recorded path '{}' differs from current target slot '{}'",
                        recorded_slot.display(),
                        current_slot.display()
                    ),
                }],
            ));
        }
    }

    let removed = store
        .forget_deployment_db_only_preserving_siblings(deployment_id, mark_external_owned)
        .map_err(AppError::db)?;
    if let Some(ref dep) = removed {
        baseline::forget_deployment_tree(&dep.id);
    }
    Ok(removed)
}

fn exact_missing_tail_components(tail: &Path) -> Option<Vec<std::ffi::OsString>> {
    let mut comps = Vec::new();
    for comp in tail.components() {
        match comp {
            std::path::Component::Normal(seg) => comps.push(seg.to_os_string()),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    (!comps.is_empty()).then_some(comps)
}

fn ensure_target_wsl_running(target: &DeploymentTargetRecord, target_path: &str) -> Result<()> {
    hermes_profiles::ensure_wsl_path_running(&target.skills_dir)?;
    hermes_profiles::ensure_wsl_path_running(target_path)?;
    Ok(())
}

// ── exact 5-state sync classification ──

/// Classify the exact sync state of a single deployment by ID (read-only).
pub fn classify_deployment_sync(
    store: &SkillStore,
    deployment_id: &str,
) -> Result<DeploymentSyncStatus> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
        classify_deployment_sync_records_with_store(store, &deployment, &target, &skill)
    })
}

/// Classify all active tracked deployments under `target_id` (read-only).
///
/// Disabled deployment rows (`!deployment.enabled`, such as project skills parked under
/// `skills-disabled`) are excluded so they cannot fail active `target.skills_dir` containment
/// or pollute active target sync status. Parent target enablement is intentionally NOT
/// filtered here so explicit status queries on a named paused target still classify retained
/// enabled deployments; aggregate callers filter disabled targets themselves.
pub fn classify_target_deployments(
    store: &SkillStore,
    target_id: &str,
) -> Result<Vec<DeploymentSyncStatus>> {
    hermes_profiles::with_wsl_probe_pass(|| classify_target_deployments_in_pass(store, target_id))
}

fn classify_target_deployments_in_pass(
    store: &SkillStore,
    target_id: &str,
) -> Result<Vec<DeploymentSyncStatus>> {
    let target = store
        .get_deployment_target(target_id)?
        .with_context(|| format!("deployment target not found: {target_id}"))?;
    let enabled_deployments: Vec<DeploymentRecord> = store
        .list_deployments_for_target(target_id)?
        .into_iter()
        .filter(|dep| dep.enabled)
        .collect();
    if enabled_deployments.is_empty() {
        return Ok(Vec::new());
    }
    // Lexical non-waking WSL check BEFORE touching disk (`AGY-W2-2`, `CODEX-W2-8`).
    hermes_profiles::ensure_wsl_path_running(&target.skills_dir)?;

    let mut statuses = Vec::with_capacity(enabled_deployments.len());
    for deployment in enabled_deployments {
        let skill = store
            .get_skill_by_id(&deployment.skill_id)?
            .with_context(|| {
                format!(
                    "skill not found for deployment {}: {}",
                    deployment.id, deployment.skill_id
                )
            })?;
        statuses.push(classify_deployment_sync_records_with_store(
            store,
            &deployment,
            &target,
            &skill,
        )?);
    }
    Ok(statuses)
}

/// Captured immutable observations + classification for a single deployment so
/// mutating commands reuse the exact same observations across authorization,
/// protected/local-only checks, staging, and final swap (`CODEX-W2-6`).
pub(crate) struct ObservedClassification {
    pub(crate) central_dir: PathBuf,
    pub(crate) target_dir: PathBuf,
    pub(crate) status: DeploymentSyncStatus,
    pub(crate) base_tree: Option<DeploymentTreeData>,
    pub(crate) center_obs: Option<ObservedSkillDir>,
    pub(crate) target_obs: Option<ObservedSkillDir>,
}

fn observe_and_classify(
    deployment: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
) -> Result<ObservedClassification> {
    observe_and_classify_under_root(deployment, target, skill, None)
}

/// Full deployment observation helper exported for `core::target_deploy`,
/// optionally validating `deployment.target_path` against an explicit root
/// (such as `target.disabled_dir` for disabled project/linked deployments).
pub(crate) fn observe_deployment_for_deploy(
    deployment: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
    root_dir_override: Option<(&str, &str)>,
) -> Result<ObservedClassification> {
    observe_and_classify_under_root(deployment, target, skill, root_dir_override)
}

fn observe_and_classify_under_root(
    deployment: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
    root_dir_override: Option<(&str, &str)>,
) -> Result<ObservedClassification> {
    // Non-waking lexical WSL guard BEFORE any filesystem syscall (`AGY-W2-2`, `CODEX-W2-8`).
    if let Some((_, override_root)) = root_dir_override {
        hermes_profiles::ensure_wsl_path_running(override_root)?;
    }
    ensure_target_wsl_running(target, &deployment.target_path)?;

    let central_dir = validated_library_dir(&skill.name, &skill.central_path)?;
    let target_dir = match root_dir_override {
        Some((root_label, root_dir)) => safety::validated_target_path_under_root(
            &target.id,
            root_label,
            root_dir,
            &deployment.relative_path,
            &deployment.target_path,
        )?,
        None => validated_target_path(target, &deployment.relative_path, &deployment.target_path)?,
    };

    let mut status = DeploymentSyncStatus {
        deployment_id: deployment.id.clone(),
        skill_id: skill.id.clone(),
        skill_name: skill.name.clone(),
        target_id: target.id.clone(),
        target_display_name: target.display_name.clone(),
        relative_path: deployment.relative_path.clone(),
        target_path: target_dir.to_string_lossy().to_string(),
        mode: deployment.mode.clone(),
        state: TargetSyncState::Missing,
        has_base_tree: false,
        deployed_tree_oid: deployment.deployed_tree_oid.clone(),
        clean_auto_mergeable: false,
        differing_files: Vec::new(),
        library_changed_files: Vec::new(),
        target_changed_files: Vec::new(),
        conflicting_files: Vec::new(),
        can_convert_to_symlink: false,
        cannot_convert_reason: None,
    };

    let disk_state = sync_engine::classify_target(&target_dir, Some(&central_dir))?;
    if matches!(deployment.mode.as_str(), "symlink" | "junction") {
        status.state = match disk_state {
            sync_engine::TargetState::Absent => TargetSyncState::Missing,
            sync_engine::TargetState::LinkToSource => TargetSyncState::LinkedInSync,
            sync_engine::TargetState::ForeignLink
            | sync_engine::TargetState::RealDir
            | sync_engine::TargetState::RealFile => TargetSyncState::ForeignReplaced,
        };
        return Ok(ObservedClassification {
            central_dir,
            target_dir,
            status,
            base_tree: None,
            center_obs: None,
            target_obs: None,
        });
    }

    // Validate `deployed_tree_oid` against `refs/deployments/<deployment.id>` (`CODEX-W2-20`).
    let base_tree = match deployment.deployed_tree_oid.as_deref() {
        Some(oid) => baseline::read_verified_deployment_tree(&deployment.id, oid)?,
        None => None,
    };
    let base_content = base_tree.as_ref().map(|t| t.content_manifest.as_slice());
    status.has_base_tree = base_tree.is_some();

    match disk_state {
        sync_engine::TargetState::Absent => {
            let center_obs = ObservedSkillDir::capture(&central_dir, base_content)?;
            status.state = TargetSyncState::Missing;
            return Ok(ObservedClassification {
                central_dir,
                target_dir,
                status,
                base_tree,
                center_obs: Some(center_obs),
                target_obs: None,
            });
        }
        sync_engine::TargetState::LinkToSource
        | sync_engine::TargetState::ForeignLink
        | sync_engine::TargetState::RealFile => {
            status.state = TargetSyncState::ForeignReplaced;
            return Ok(ObservedClassification {
                central_dir,
                target_dir,
                status,
                base_tree,
                center_obs: None,
                target_obs: None,
            });
        }
        sync_engine::TargetState::RealDir => {}
    }

    let center_obs = ObservedSkillDir::capture(&central_dir, base_content)?;
    let target_obs = ObservedSkillDir::capture(&target_dir, base_content)?;

    let center_manifest = &center_obs.managed_manifest;
    let target_manifest = &target_obs.managed_manifest;

    if manifests_equal(center_manifest, target_manifest) {
        status.state = TargetSyncState::InSync;
        status.clean_auto_mergeable = true;
        return Ok(ObservedClassification {
            central_dir,
            target_dir,
            status,
            base_tree,
            center_obs: Some(center_obs),
            target_obs: Some(target_obs),
        });
    }

    let differing = safety::diff_manifests(center_manifest, target_manifest);
    let Some(ref bt) = base_tree else {
        status.state = TargetSyncState::DivergedNoBase;
        status.differing_files = differing;
        return Ok(ObservedClassification {
            central_dir,
            target_dir,
            status,
            base_tree: None,
            center_obs: Some(center_obs),
            target_obs: Some(target_obs),
        });
    };

    let base_manifest = manifest_from_tree_data(bt);
    let center_same_as_base = manifests_equal(center_manifest, &base_manifest);
    let target_same_as_base = manifests_equal(target_manifest, &base_manifest);

    if center_same_as_base && !target_same_as_base {
        status.state = TargetSyncState::TargetEdited;
        status.differing_files = differing;
        status.target_changed_files = safety::diff_manifests(&base_manifest, target_manifest);
        status.clean_auto_mergeable = true;
        return Ok(ObservedClassification {
            central_dir,
            target_dir,
            status,
            base_tree,
            center_obs: Some(center_obs),
            target_obs: Some(target_obs),
        });
    }

    if target_same_as_base && !center_same_as_base {
        status.state = TargetSyncState::LibraryAhead;
        status.differing_files = differing;
        status.library_changed_files = safety::diff_manifests(&base_manifest, center_manifest);
        status.clean_auto_mergeable = true;
        return Ok(ObservedClassification {
            central_dir,
            target_dir,
            status,
            base_tree,
            center_obs: Some(center_obs),
            target_obs: Some(target_obs),
        });
    }

    // Both sides changed relative to base: run the exact case-sensitivity-aware
    // and exec-bit-aware in-memory merge planner (`CODEX-W2-3`, `CODEX-W2-19`).
    let case_insensitive = publication_is_case_insensitive(&central_dir, &target_dir);
    let plan = merge_plan::plan_target_merge(
        bt,
        &base_manifest,
        &center_obs,
        &target_obs,
        case_insensitive,
        cfg!(unix),
    )?;
    let conflicts: Vec<String> = plan.conflicts.into_iter().map(|c| c.path).collect();

    status.state = TargetSyncState::Diverged;
    status.differing_files = differing;
    status.library_changed_files = safety::diff_manifests(&base_manifest, center_manifest);
    status.target_changed_files = safety::diff_manifests(&base_manifest, target_manifest);
    status.clean_auto_mergeable = conflicts.is_empty();
    status.conflicting_files = conflicts;

    Ok(ObservedClassification {
        central_dir,
        target_dir,
        status,
        base_tree,
        center_obs: Some(center_obs),
        target_obs: Some(target_obs),
    })
}

/// Classify a `(deployment, target, skill)` triple without mutating disk or SQLite.
pub fn classify_deployment_sync_records(
    deployment: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
) -> Result<DeploymentSyncStatus> {
    hermes_profiles::with_wsl_probe_pass(|| {
        Ok(observe_and_classify(deployment, target, skill)?.status)
    })
}

/// Authoritative eligibility check for converting a tracked copy deployment into
/// a symlink, mirroring every guard in `convert_copy_to_symlink` (`CODEX-W3-9`).
pub(crate) fn evaluate_copy_to_symlink_eligibility(
    store: &SkillStore,
    deployment: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
    status: &DeploymentSyncStatus,
    target_dir: &Path,
    target_obs: Option<&ObservedSkillDir>,
) -> (bool, Option<String>) {
    if deployment.mode != "copy" {
        return (
            false,
            Some(format!("Deployment is already in '{}' mode", deployment.mode)),
        );
    }
    if !deployment.enabled {
        return (
            false,
            Some("Disabled deployments cannot be converted to a symlink".to_string()),
        );
    }
    if let Some(reason) = unsupported_symlink_target_reason(store, target) {
        return (false, Some(reason));
    }
    if status.state != TargetSyncState::InSync {
        return (
            false,
            Some(format!(
                "Copy is '{}' and must be in_sync before converting to a symlink",
                status.state.as_str()
            )),
        );
    }
    if let Some(obs) = target_obs {
        if !obs.protected_entries.is_empty() {
            return (
                false,
                Some(format!(
                    "Target contains protected entries: {}",
                    obs.protected_entries.join(", ")
                )),
            );
        }
        if obs.has_local_only_files() {
            return (
                false,
                Some(format!(
                    "Target contains target-only ignored files ({}) that replacing with a symlink would destroy",
                    obs.local_only_files.join(", ")
                )),
            );
        }
    }
    match TargetProtectionGuard::load(Path::new(&target.skills_dir)) {
        Ok(guard) => {
            if let Some(reason) =
                guard.protected_reason(&deployment.relative_path, target_dir, Some(&skill.name))
            {
                return (
                    false,
                    Some(format!("Skill is protected ({reason}) and must remain a copy")),
                );
            }
        }
        Err(err) => {
            return (false, Some(format!("{err:#}")));
        }
    }
    (true, None)
}

/// Classify a `(deployment, target, skill)` triple AND populate authoritative
/// `can_convert_to_symlink` / `cannot_convert_reason` using `store`.
pub(crate) fn classify_deployment_sync_records_with_store(
    store: &SkillStore,
    deployment: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
) -> Result<DeploymentSyncStatus> {
    let mut observed = observe_and_classify(deployment, target, skill)?;
    let (can_convert, cannot_reason) = evaluate_copy_to_symlink_eligibility(
        store,
        deployment,
        target,
        skill,
        &observed.status,
        &observed.target_dir,
        observed.target_obs.as_ref(),
    );
    observed.status.can_convert_to_symlink = can_convert;
    observed.status.cannot_convert_reason = cannot_reason;
    Ok(observed.status)
}

/// Live on-disk redundancy inspection used by `remove_redundant_project_skill`
/// to verify no unpushed edits, target-only ignored files, or protected entries
/// exist right before deleting an overlapping project copy (`CODEX-W3-2`).
pub(crate) struct RedundancyObservation {
    pub(crate) status: DeploymentSyncStatus,
    pub(crate) has_local_only_files: bool,
    pub(crate) local_only_files: Vec<String>,
    pub(crate) protected_entries: Vec<String>,
}

pub(crate) fn observe_deployment_for_redundancy(
    deployment: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
) -> Result<RedundancyObservation> {
    let observed = observe_and_classify(deployment, target, skill)?;
    let (has_local_only_files, local_only_files, protected_entries) = match observed.target_obs {
        Some(obs) => (
            obs.has_local_only_files(),
            obs.local_only_files,
            obs.protected_entries,
        ),
        None => (false, Vec::new(), Vec::new()),
    };
    Ok(RedundancyObservation {
        status: observed.status,
        has_local_only_files,
        local_only_files,
        protected_entries,
    })
}

const MAX_DIFF_FILE_BYTES: usize = 1024 * 1024;

fn build_unified_text_diff(
    path: &str,
    library_text: Option<&str>,
    target_text: Option<&str>,
) -> Option<String> {
    let mut opts = git2::DiffOptions::new();
    opts.context_lines(3);
    let old_bytes = library_text.unwrap_or("").as_bytes();
    let new_bytes = target_text.unwrap_or("").as_bytes();
    let old_path = library_text.map(|_| Path::new(path));
    let new_path = target_text.map(|_| Path::new(path));
    let mut patch = git2::Patch::from_buffers(
        old_bytes,
        old_path,
        new_bytes,
        new_path,
        Some(&mut opts),
    )
    .ok()?;
    let buf = patch.to_buf().ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn classify_diff_side(bytes: &[u8]) -> (&'static str, Option<String>) {
    if bytes.len() > MAX_DIFF_FILE_BYTES {
        return ("too_large", None);
    }
    if !skill_update_merge::is_text(bytes) {
        return ("binary", None);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => ("text", Some(text.to_string())),
        Err(_) => ("binary", None),
    }
}

fn diff_observed_managed_trees(
    center_obs: &ObservedSkillDir,
    target_obs: &ObservedSkillDir,
) -> Vec<TargetSkillDiffFileDto> {
    let center_entries: BTreeMap<String, crate::core::baseline::ManagedTreeEntry> = center_obs
        .managed_tree_entries()
        .into_iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    let target_entries: BTreeMap<String, crate::core::baseline::ManagedTreeEntry> = target_obs
        .managed_tree_entries()
        .into_iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect();

    let mut all_paths: Vec<String> = center_entries
        .keys()
        .chain(target_entries.keys())
        .cloned()
        .collect();
    all_paths.sort();
    all_paths.dedup();

    let mut files = Vec::new();
    for path in all_paths {
        match (center_entries.get(&path), target_entries.get(&path)) {
            (None, Some(tgt)) => {
                let (kind, target_text) = classify_diff_side(&tgt.bytes);
                let unified_diff = if kind == "text" {
                    build_unified_text_diff(&path, None, target_text.as_deref())
                } else {
                    None
                };
                files.push(TargetSkillDiffFileDto {
                    path,
                    status: "added".to_string(),
                    content_kind: kind.to_string(),
                    library_present: false,
                    target_present: true,
                    library_text: None,
                    target_text,
                    unified_diff,
                    executable_library: false,
                    executable_target: tgt.executable,
                });
            }
            (Some(lib), None) => {
                let (kind, library_text) = classify_diff_side(&lib.bytes);
                let unified_diff = if kind == "text" {
                    build_unified_text_diff(&path, library_text.as_deref(), None)
                } else {
                    None
                };
                files.push(TargetSkillDiffFileDto {
                    path,
                    status: "removed".to_string(),
                    content_kind: kind.to_string(),
                    library_present: true,
                    target_present: false,
                    library_text,
                    target_text: None,
                    unified_diff,
                    executable_library: lib.executable,
                    executable_target: false,
                });
            }
            (Some(lib), Some(tgt)) => {
                let same_content =
                    baseline::folded_sha256(&lib.bytes) == baseline::folded_sha256(&tgt.bytes);
                let exec_differs = cfg!(unix) && lib.executable != tgt.executable;
                if same_content {
                    if !exec_differs {
                        continue;
                    }
                    files.push(TargetSkillDiffFileDto {
                        path,
                        status: "modified".to_string(),
                        content_kind: "permission_only".to_string(),
                        library_present: true,
                        target_present: true,
                        library_text: None,
                        target_text: None,
                        unified_diff: None,
                        executable_library: lib.executable,
                        executable_target: tgt.executable,
                    });
                    continue;
                }

                let (l_kind, l_text) = classify_diff_side(&lib.bytes);
                let (t_kind, t_text) = classify_diff_side(&tgt.bytes);
                let (kind, library_text, target_text, unified_diff) =
                    if l_kind == "text" && t_kind == "text" {
                        let diff =
                            build_unified_text_diff(&path, l_text.as_deref(), t_text.as_deref());
                        ("text", l_text, t_text, diff)
                    } else if l_kind == "too_large" || t_kind == "too_large" {
                        ("too_large", None, None, None)
                    } else {
                        ("binary", None, None, None)
                    };
                files.push(TargetSkillDiffFileDto {
                    path,
                    status: "modified".to_string(),
                    content_kind: kind.to_string(),
                    library_present: true,
                    target_present: true,
                    library_text,
                    target_text,
                    unified_diff,
                    executable_library: lib.executable,
                    executable_target: tgt.executable,
                });
            }
            (None, None) => {}
        }
    }
    files
}

/// Compare the central library skill's managed files against either a tracked
/// deployment or an unmanaged matched inbox entry (read-only, non-waking for
/// stopped WSL distros, `CODEX-W3-5`).
pub fn get_target_entry_or_deployment_diff(
    store: &SkillStore,
    deployment_id: Option<&str>,
    inbox_entry_id: Option<&str>,
) -> Result<TargetSkillDiffDto> {
    hermes_profiles::with_wsl_probe_pass(|| {
        get_target_entry_or_deployment_diff_in_pass(store, deployment_id, inbox_entry_id)
    })
}

fn get_target_entry_or_deployment_diff_in_pass(
    store: &SkillStore,
    deployment_id: Option<&str>,
    inbox_entry_id: Option<&str>,
) -> Result<TargetSkillDiffDto> {
    match (deployment_id, inbox_entry_id) {
        (Some(dep_id), None) => {
            let (deployment, target, skill) = load_deployment_context(store, dep_id)?;
            ensure_target_wsl_running(&target, &deployment.target_path)?;
            let observed = observe_and_classify(&deployment, &target, &skill)?;
            let files = match (observed.center_obs.as_ref(), observed.target_obs.as_ref()) {
                (Some(center_obs), Some(target_obs)) => {
                    diff_observed_managed_trees(center_obs, target_obs)
                }
                (Some(center_obs), None) if observed.status.state == TargetSyncState::Missing => {
                    center_obs
                        .managed_tree_entries()
                        .into_iter()
                        .map(|lib| {
                            let (kind, library_text) = classify_diff_side(&lib.bytes);
                            let unified_diff = if kind == "text" {
                                build_unified_text_diff(&lib.path, library_text.as_deref(), None)
                            } else {
                                None
                            };
                            TargetSkillDiffFileDto {
                                path: lib.path,
                                status: "removed".to_string(),
                                content_kind: kind.to_string(),
                                library_present: true,
                                target_present: false,
                                library_text,
                                target_text: None,
                                unified_diff,
                                executable_library: lib.executable,
                                executable_target: false,
                            }
                        })
                        .collect()
                }
                _ => Vec::new(),
            };
            Ok(TargetSkillDiffDto {
                target_id: target.id,
                target_display_name: target.display_name,
                skill_id: skill.id,
                skill_name: skill.name,
                relative_path: deployment.relative_path,
                target_path: observed.target_dir.to_string_lossy().to_string(),
                deployment_id: Some(deployment.id),
                inbox_entry_id: None,
                state: Some(observed.status.state),
                files,
            })
        }
        (None, Some(entry_id)) => {
            let entry = store
                .get_target_entry(entry_id)?
                .with_context(|| format!("inbox entry not found: {entry_id}"))?;
            let target = store
                .get_deployment_target(&entry.target_id)?
                .with_context(|| format!("deployment target not found: {}", entry.target_id))?;
            // Non-waking lexical WSL guard BEFORE touching disk.
            ensure_target_wsl_running(&target, &entry.found_path)?;

            let skill_id = entry.matched_skill_id.as_deref().with_context(|| {
                format!(
                    "inbox entry '{}' is not matched to a central library skill",
                    entry.relative_path
                )
            })?;
            let skill = store
                .get_skill_by_id(skill_id)?
                .with_context(|| format!("matched library skill not found: {skill_id}"))?;

            let central_dir = validated_library_dir(&skill.name, &skill.central_path)?;
            let target_dir = validated_target_path(&target, &entry.relative_path, &entry.found_path)?;
            if sync_engine::classify_target(&target_dir, Some(&central_dir))?
                != sync_engine::TargetState::RealDir
            {
                bail!(
                    "cannot diff inbox entry '{}': {} is not a real directory",
                    entry.relative_path,
                    target_dir.display()
                );
            }

            let center_obs = ObservedSkillDir::capture(&central_dir, None)?;
            let target_obs = ObservedSkillDir::capture(&target_dir, None)?;
            let files = diff_observed_managed_trees(&center_obs, &target_obs);

            Ok(TargetSkillDiffDto {
                target_id: target.id,
                target_display_name: target.display_name,
                skill_id: skill.id,
                skill_name: skill.name,
                relative_path: entry.relative_path,
                target_path: target_dir.to_string_lossy().to_string(),
                deployment_id: None,
                inbox_entry_id: Some(entry.id),
                state: None,
                files,
            })
        }
        (Some(_), Some(_)) | (None, None) => {
            bail!("provide exactly one of deployment_id or inbox_entry_id")
        }
    }
}

/// Deterministic hex SHA-256 merge witness binding a merge preview to the exact
/// deployment identity, base tree OID, and immutable full inventories of both
/// central library and target directories (`CODEX-W3-6`).
fn compute_merge_witness(
    deployment_id: &str,
    base_tree_oid: Option<&str>,
    center_inv: &FullInventory,
    target_inv: &FullInventory,
) -> String {
    let mut hasher = Sha256::new();
    for part in [
        "skills-manager:target-merge-witness:v1",
        deployment_id,
        base_tree_oid.unwrap_or(""),
    ] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hasher.update(b"center");
    center_inv.update_hash(&mut hasher);
    hasher.update(b"target");
    target_inv.update_hash(&mut hasher);
    hex::encode(hasher.finalize())
}

fn publication_is_case_insensitive(central_dir: &Path, target_dir: &Path) -> bool {
    target_registry::dir_uses_case_insensitive_fs(&central_dir.to_string_lossy())
        || target_registry::dir_uses_case_insensitive_fs(&target_dir.to_string_lossy())
}

// ── pull_from_target ──

/// Pull changes from a copy-mode deployment target into the central library.
///
/// Allowed without `force` when the deployment is `TargetEdited` (fast-forward)
/// or `InSync` (no-op, healing `deployed_tree_oid` / ref when missing or drifted).
/// Requires `force == true` for `LibraryAhead`, `Diverged`, or `DivergedNoBase`.
pub fn pull_from_target(
    store: &SkillStore,
    deployment_id: &str,
    force: bool,
    dry_run: bool,
) -> Result<TargetSyncOutcome> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let _clear_cache = (!dry_run).then_some(skill_identity::ClearPhysicalPathCacheOnDrop);
        pull_from_target_in_pass(store, deployment_id, force, dry_run)
    })
}

fn pull_from_target_in_pass(
    store: &SkillStore,
    deployment_id: &str,
    force: bool,
    dry_run: bool,
) -> Result<TargetSyncOutcome> {
    let (pre_dep, pre_target, _) = load_deployment_context(store, deployment_id)?;
    ensure_target_wsl_running(&pre_target, &pre_dep.target_path)?;

    let _lock = if dry_run {
        None
    } else {
        let mut target_ids = vec![pre_target.id.clone()];
        for sib in store.list_deployments_for_skill(&pre_dep.skill_id)? {
            target_ids.push(sib.target_id);
        }
        Some(TargetMutationLock::acquire_many(
            target_ids,
            "pull skill from deployment target",
        )?)
    };

    let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
    ensure_target_wsl_running(&target, &deployment.target_path)?;
    ensure_copy_deployment(&deployment, "Pull from target")?;
    ensure_no_pending_sync_conflict(store, &skill, "Pull from target")?;

    let observed = observe_and_classify(&deployment, &target, &skill)?;
    let central_dir = observed.central_dir;
    let target_dir = observed.target_dir;
    let status = observed.status;

    match status.state {
        TargetSyncState::Missing => {
            bail!(
                "cannot pull {}: deployment copy is missing at {}",
                skill.name,
                target_dir.display()
            );
        }
        TargetSyncState::ForeignReplaced | TargetSyncState::LinkedInSync => {
            bail!(
                "cannot pull {}: deployment at {} is not a managed copy ({:?})",
                skill.name,
                target_dir.display(),
                status.state
            );
        }
        TargetSyncState::InSync => {
            let center_obs = observed.center_obs.as_ref().expect("InSync has center_obs");
            let tree_oid = if !dry_run && !status.has_base_tree {
                Some(heal_in_sync_deployment_tree(
                    store,
                    &deployment,
                    &central_dir,
                    center_obs,
                )?)
            } else {
                deployment.deployed_tree_oid.clone()
            };
            return Ok(TargetSyncOutcome {
                ok: true,
                dry_run,
                action: "pull".to_string(),
                deployment_id: deployment.id,
                skill_id: skill.id,
                skill_name: skill.name,
                target_id: target.id,
                target_display_name: target.display_name,
                state_before: TargetSyncState::InSync,
                state_after: TargetSyncState::InSync,
                changed: false,
                deployed_tree_oid: tree_oid,
                affected_files: Vec::new(),
                preserved_local_only: Vec::new(),
                refreshed_siblings: Vec::new(),
                skipped_siblings: Vec::new(),
                checkpoint_updated: false,
            });
        }
        TargetSyncState::TargetEdited => {}
        TargetSyncState::LibraryAhead => {
            if !force {
                bail!(
                    "cannot pull {} without --force: central library is ahead of {} ({} file(s)); run push instead or pass --force to overwrite library",
                    skill.name,
                    target.display_name,
                    status.library_changed_files.len()
                );
            }
        }
        TargetSyncState::Diverged => {
            if !force {
                bail!(
                    "cannot pull {} without --force: library and {} have both changed ({} differing file(s)); run 3-way merge or pass --force to overwrite library",
                    skill.name,
                    target.display_name,
                    status.differing_files.len()
                );
            }
        }
        TargetSyncState::DivergedNoBase => {
            if !force {
                bail!(
                    "cannot pull {} without --force: library and {} differ ({} file(s)) with no recorded base tree; inspect the diff and pass --force to take target",
                    skill.name,
                    target.display_name,
                    status.differing_files.len()
                );
            }
        }
    }

    let center_obs = observed
        .center_obs
        .context("central library observation missing")?;
    let target_obs = observed
        .target_obs
        .context("target copy observation missing")?;

    // Check BOTH source and destination for protected entries (`CODEX-W2-18`).
    center_obs.ensure_no_protected("Pull from target (library)", &central_dir)?;
    target_obs.ensure_no_protected("Pull from target (target)", &target_dir)?;

    #[cfg(test)]
    safety::invoke_after_authorization_hook(&central_dir, &target_dir);

    let base_tree = observed.base_tree;
    let base_ignore_files = base_tree.as_ref().map(ignore_files_from_tree);
    let base_content_manifest = base_tree.as_ref().map(|t| t.content_manifest.as_slice());

    let stage = if dry_run {
        StagedTargetSync::new_preview_temp()?
    } else {
        StagedTargetSync::new_sibling(&central_dir)?
    };
    let staged = stage.contents();

    // Stage ONLY managed files from the immutable target observation (never
    // pulling target-side gitignored local-only files into the library).
    target_obs.write_managed_to(&staged)?;

    // Snapshot managed tree BEFORE carrying over central's local-only files (`CODEX-W2-2`, `AGY-W2-4`).
    let pre_carryover_tree_oid = if dry_run {
        None
    } else {
        Some(baseline::write_deployment_tree_from_entries(
            &target_obs.managed_tree_entries(),
        )?)
    };

    let preserved_local_only =
        carry_over_local_only_files(&central_dir, &staged, &center_obs.local_only_files)?;
    preserve_shared_dir_modes(&central_dir, &staged)?;

    ensure_replacement_keeps_local_only(
        "Pull from target",
        &central_dir,
        &staged,
        base_ignore_files.as_deref(),
        base_content_manifest,
        CheckFiles::ReplacedOrDeleted,
    )?;

    let post_managed_manifest = &target_obs.managed_manifest;
    let sibling_plan = plan_sibling_copy_refreshes(
        store,
        &skill.id,
        &deployment.id,
        &central_dir,
        &staged,
        &center_obs.managed_manifest,
        post_managed_manifest,
        base_ignore_files.as_deref(),
        base_content_manifest,
    )?;

    if dry_run {
        return Ok(TargetSyncOutcome {
            ok: true,
            dry_run: true,
            action: "pull".to_string(),
            deployment_id: deployment.id,
            skill_id: skill.id,
            skill_name: skill.name,
            target_id: target.id,
            target_display_name: target.display_name,
            state_before: status.state,
            state_after: TargetSyncState::InSync,
            changed: true,
            deployed_tree_oid: None,
            affected_files: status.differing_files,
            preserved_local_only,
            refreshed_siblings: sibling_plan.planned_paths(),
            skipped_siblings: sibling_plan.skipped_paths,
            checkpoint_updated: is_checkpoint_source(&skill.source_type),
        });
    }

    #[cfg(test)]
    safety::invoke_before_publish_hook(&central_dir);

    // Abort cleanly if the source target changed externally while staging (`CODEX-W2-4`, `CODEX-W2-6`).
    if FullInventory::capture(&target_dir)? != target_obs.inventory {
        bail!(
            "Pull from target stopped: {} changed externally while staging; retry after external edits finish",
            target_dir.display()
        );
    }

    let _ = validated_library_dir(&skill.name, &skill.central_path)?;
    if center_obs.managed_manifest.ignores != target_obs.managed_manifest.ignores {
        baseline::remember_replaced_ignore_files(
            &skill.id,
            &center_obs.managed_manifest.ignores,
            &target_obs.managed_manifest.ignores,
        )?;
    }

    let tree_oid = pre_carryover_tree_oid.expect("non-dry-run computed pre_carryover_tree_oid");
    // Compute fallible post-stage hash BEFORE swapping directories or advancing
    // `refs/deployments/<id>` so no post-pin fallible work can bypass rollback (`R2-05`).
    let live_hash = content_hash::hash_directory(&staged)?;

    let committed = swap_dir_checked_deferred(
        &staged,
        &central_dir,
        &center_obs.inventory,
        "Pull from target",
    )?;
    drop(stage);

    let ref_pin = match CommittedRefPin::pin(&deployment.id, &tree_oid) {
        Ok(pin) => pin,
        Err(err) => {
            let disk_rb = committed.rollback();
            return Err(attach_rollback_error(err, disk_rb));
        }
    };

    let updated_dep = DeploymentRecord {
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        status: "ok".to_string(),
        last_error: None,
        source_hash: Some(live_hash.clone()),
        deployed_tree_oid: Some(tree_oid.clone()),
        ..deployment.clone()
    };

    let db_result = (|| -> Result<()> {
        #[cfg(test)]
        safety::invoke_before_db_commit_hook()?;
        store.update_existing_deployment_atomic(&updated_dep, Some("copy"), false, false)?;
        Ok(())
    })();
    if let Err(err) = db_result {
        let ref_rb = ref_pin.rollback();
        let disk_rb = committed.rollback();
        return Err(attach_rollback_errors(err, ref_rb, disk_rb));
    }
    ref_pin.finalize();
    committed.finalize();

    refresh_skill_content_hash(store, &skill, &live_hash)?;

    let checkpoint_updated = if is_checkpoint_source(&skill.source_type) {
        let note = truncate_note(&format!("pulled from {}", target.display_name));
        record_checkpoint_unlocked(&skill.id, &central_dir, Some(&note))?;
        true
    } else {
        false
    };

    let (refreshed_siblings, skipped_siblings) = apply_sibling_copy_refreshes(
        store,
        &skill.id,
        &target_obs,
        &tree_oid,
        &live_hash,
        sibling_plan,
        base_ignore_files.as_deref(),
        base_content_manifest,
    )?;

    store.log_audit(
        AuditDraft::new("target_pull")
            .skill(skill.id.clone(), skill.name.clone())
            .detail(format!(
                "pulled {} file(s) from {} ({})",
                status.differing_files.len(),
                target.display_name,
                deployment.id
            ))
            .ok(),
    );

    Ok(TargetSyncOutcome {
        ok: true,
        dry_run: false,
        action: "pull".to_string(),
        deployment_id: deployment.id,
        skill_id: skill.id,
        skill_name: skill.name,
        target_id: target.id,
        target_display_name: target.display_name,
        state_before: status.state,
        state_after: TargetSyncState::InSync,
        changed: true,
        deployed_tree_oid: Some(tree_oid),
        affected_files: status.differing_files,
        preserved_local_only,
        refreshed_siblings,
        skipped_siblings,
        checkpoint_updated,
    })
}

// ── push_to_target ──

/// Push changes from the central library out to a copy-mode deployment target.
///
/// Allowed without `force` when the deployment is `LibraryAhead`, `Missing`,
/// or `InSync` (no-op, healing `deployed_tree_oid` / ref when missing or drifted).
/// Requires `force == true` for `TargetEdited`, `Diverged`, or `DivergedNoBase`.
pub fn push_to_target(
    store: &SkillStore,
    deployment_id: &str,
    force: bool,
    dry_run: bool,
) -> Result<TargetSyncOutcome> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let _clear_cache = (!dry_run).then_some(skill_identity::ClearPhysicalPathCacheOnDrop);
        push_to_target_in_pass(store, deployment_id, force, dry_run)
    })
}

fn push_to_target_in_pass(
    store: &SkillStore,
    deployment_id: &str,
    force: bool,
    dry_run: bool,
) -> Result<TargetSyncOutcome> {
    let (pre_dep, pre_target, _) = load_deployment_context(store, deployment_id)?;
    ensure_target_wsl_running(&pre_target, &pre_dep.target_path)?;

    let _lock = if dry_run {
        None
    } else {
        Some(TargetMutationLock::acquire(
            &pre_target.id,
            "push skill to deployment target",
        )?)
    };

    let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
    ensure_target_wsl_running(&target, &deployment.target_path)?;
    ensure_copy_deployment(&deployment, "Push to target")?;

    let observed = observe_and_classify(&deployment, &target, &skill)?;
    let central_dir = observed.central_dir;
    let target_dir = observed.target_dir;
    let status = observed.status;

    match status.state {
        TargetSyncState::ForeignReplaced | TargetSyncState::LinkedInSync => {
            bail!(
                "cannot push {}: deployment at {} is not a replaceable copy ({:?})",
                skill.name,
                target_dir.display(),
                status.state
            );
        }
        TargetSyncState::InSync => {
            let center_obs = observed.center_obs.as_ref().expect("InSync has center_obs");
            let tree_oid = if !dry_run && !status.has_base_tree {
                Some(heal_in_sync_deployment_tree(
                    store,
                    &deployment,
                    &central_dir,
                    center_obs,
                )?)
            } else {
                deployment.deployed_tree_oid.clone()
            };
            return Ok(TargetSyncOutcome {
                ok: true,
                dry_run,
                action: "push".to_string(),
                deployment_id: deployment.id,
                skill_id: skill.id,
                skill_name: skill.name,
                target_id: target.id,
                target_display_name: target.display_name,
                state_before: TargetSyncState::InSync,
                state_after: TargetSyncState::InSync,
                changed: false,
                deployed_tree_oid: tree_oid,
                affected_files: Vec::new(),
                preserved_local_only: Vec::new(),
                refreshed_siblings: Vec::new(),
                skipped_siblings: Vec::new(),
                checkpoint_updated: false,
            });
        }
        TargetSyncState::LibraryAhead | TargetSyncState::Missing => {}
        TargetSyncState::TargetEdited => {
            if !force {
                bail!(
                    "cannot push {} without --force: {} has local edits ({} file(s)); pull or merge first, or pass --force to overwrite target",
                    skill.name,
                    target.display_name,
                    status.target_changed_files.len()
                );
            }
        }
        TargetSyncState::Diverged => {
            if !force {
                bail!(
                    "cannot push {} without --force: library and {} have both changed ({} differing file(s)); run 3-way merge or pass --force to overwrite target",
                    skill.name,
                    target.display_name,
                    status.differing_files.len()
                );
            }
        }
        TargetSyncState::DivergedNoBase => {
            if !force {
                bail!(
                    "cannot push {} without --force: library and {} differ ({} file(s)) with no recorded base tree; inspect the diff and pass --force to overwrite target",
                    skill.name,
                    target.display_name,
                    status.differing_files.len()
                );
            }
        }
    }

    sync_engine::ensure_dst_not_inside_src(&central_dir, &target_dir)?;

    let center_obs = observed
        .center_obs
        .context("central library observation missing")?;
    let target_obs = observed.target_obs;

    // Check BOTH source and destination for protected entries (`CODEX-W2-18`).
    center_obs.ensure_no_protected("Push to target (library)", &central_dir)?;
    if let Some(ref t_obs) = target_obs {
        t_obs.ensure_no_protected("Push to target (target)", &target_dir)?;
    }

    #[cfg(test)]
    safety::invoke_after_authorization_hook(&central_dir, &target_dir);

    let base_tree = observed.base_tree;
    let base_ignore_files = base_tree.as_ref().map(ignore_files_from_tree);
    let base_content_manifest = base_tree.as_ref().map(|t| t.content_manifest.as_slice());

    let stage = if dry_run {
        StagedTargetSync::new_preview_temp()?
    } else {
        let target_root = Path::new(&target.skills_dir);
        ensure_no_symlink_ancestors(target_root, &deployment.relative_path)?;
        if let Some(parent) = target_dir.parent() {
            file_watcher::mute_self_writes(parent);
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        StagedTargetSync::new_sibling(&target_dir)?
    };
    let staged = stage.contents();

    // Stage ONLY managed files from the immutable library observation (`CODEX-W2-2`).
    center_obs.write_managed_to(&staged)?;

    // Snapshot managed tree BEFORE carrying over target-side local-only files
    // so secrets are never written into `baselines.git` (`CODEX-W2-2`, `AGY-W2-4`).
    let pre_carryover_tree_oid = if dry_run {
        None
    } else {
        Some(baseline::write_deployment_tree_from_entries(
            &center_obs.managed_tree_entries(),
        )?)
    };

    let preserved_local_only = if let Some(ref t_obs) = target_obs {
        let kept = carry_over_local_only_files(&target_dir, &staged, &t_obs.local_only_files)?;
        preserve_shared_dir_modes(&target_dir, &staged)?;
        ensure_replacement_keeps_local_only(
            "Push to target",
            &target_dir,
            &staged,
            base_ignore_files.as_deref(),
            base_content_manifest,
            CheckFiles::ReplacedOrDeleted,
        )?;
        kept
    } else {
        Vec::new()
    };

    let affected_files = if status.state == TargetSyncState::Missing {
        center_obs
            .managed_manifest
            .content
            .iter()
            .map(|f| f.path.clone())
            .collect()
    } else {
        status.differing_files.clone()
    };

    if dry_run {
        return Ok(TargetSyncOutcome {
            ok: true,
            dry_run: true,
            action: "push".to_string(),
            deployment_id: deployment.id,
            skill_id: skill.id,
            skill_name: skill.name,
            target_id: target.id,
            target_display_name: target.display_name,
            state_before: status.state,
            state_after: TargetSyncState::InSync,
            changed: true,
            deployed_tree_oid: None,
            affected_files,
            preserved_local_only,
            refreshed_siblings: Vec::new(),
            skipped_siblings: Vec::new(),
            checkpoint_updated: false,
        });
    }

    #[cfg(test)]
    safety::invoke_before_publish_hook(&target_dir);

    // Abort cleanly if the source library changed externally while staging (`CODEX-W2-6`).
    if FullInventory::capture(&central_dir)? != center_obs.inventory {
        bail!(
            "Push to target stopped: library directory {} changed externally while staging; retry after external edits finish",
            central_dir.display()
        );
    }

    let _ = validated_target_path(&target, &deployment.relative_path, &deployment.target_path)?;
    let tree_oid = pre_carryover_tree_oid.expect("non-dry-run computed pre_carryover_tree_oid");
    // Compute fallible source hash BEFORE swapping directories or advancing
    // `refs/deployments/<id>` (`R2-05`).
    let source_hash = content_hash::hash_directory(&central_dir)?;

    let committed = match target_obs {
        Some(ref t_obs) => {
            swap_dir_checked_deferred(&staged, &target_dir, &t_obs.inventory, "Push to target")?
        }
        None => place_new_dir_checked_deferred(&staged, &target_dir, "Push to target")?,
    };
    drop(stage);

    let ref_pin = match CommittedRefPin::pin(&deployment.id, &tree_oid) {
        Ok(pin) => pin,
        Err(err) => {
            let disk_rb = committed.rollback();
            return Err(attach_rollback_error(err, disk_rb));
        }
    };

    let updated_dep = DeploymentRecord {
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        status: "ok".to_string(),
        last_error: None,
        source_hash: Some(source_hash),
        deployed_tree_oid: Some(tree_oid.clone()),
        ..deployment.clone()
    };
    let db_result = (|| -> Result<()> {
        #[cfg(test)]
        safety::invoke_before_db_commit_hook()?;
        store.update_existing_deployment_atomic(&updated_dep, Some("copy"), false, false)?;
        Ok(())
    })();
    if let Err(err) = db_result {
        let ref_rb = ref_pin.rollback();
        let disk_rb = committed.rollback();
        return Err(attach_rollback_errors(err, ref_rb, disk_rb));
    }
    ref_pin.finalize();
    committed.finalize();

    store.log_audit(
        AuditDraft::new("target_push")
            .skill(skill.id.clone(), skill.name.clone())
            .detail(format!(
                "pushed {} file(s) to {} ({})",
                affected_files.len(),
                target.display_name,
                deployment.id
            ))
            .ok(),
    );

    Ok(TargetSyncOutcome {
        ok: true,
        dry_run: false,
        action: "push".to_string(),
        deployment_id: deployment.id,
        skill_id: skill.id,
        skill_name: skill.name,
        target_id: target.id,
        target_display_name: target.display_name,
        state_before: status.state,
        state_after: TargetSyncState::InSync,
        changed: true,
        deployed_tree_oid: Some(tree_oid),
        affected_files,
        preserved_local_only,
        refreshed_siblings: Vec::new(),
        skipped_siblings: Vec::new(),
        checkpoint_updated: false,
    })
}

// ── merge_with_target ──

/// Symmetric 3-way merge between the central library and a copy-mode deployment
/// target using `deployed_tree_oid` as the common base.
///
/// Never writes conflict markers to disk. When unresolved conflicts remain,
/// returns `TargetMergeOutcome::Conflicts` with base, library, and target
/// contents so the caller can supply explicit `TargetFileResolution` choices.
pub fn merge_with_target(
    store: &SkillStore,
    deployment_id: &str,
    resolutions: Option<Vec<TargetFileResolution>>,
    expected_witness: Option<&str>,
    dry_run: bool,
) -> Result<TargetMergeOutcome> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let _clear_cache = (!dry_run).then_some(skill_identity::ClearPhysicalPathCacheOnDrop);
        merge_with_target_with_options(
            store,
            deployment_id,
            resolutions,
            expected_witness,
            dry_run,
            None,
            cfg!(unix),
        )
    })
}

#[cfg(test)]
pub(crate) fn merge_with_target_for_test(
    store: &SkillStore,
    deployment_id: &str,
    resolutions: Option<Vec<TargetFileResolution>>,
    dry_run: bool,
    force_case_insensitive: Option<bool>,
    compare_exec: bool,
) -> Result<TargetMergeOutcome> {
    merge_with_target_with_options(
        store,
        deployment_id,
        resolutions,
        None,
        dry_run,
        force_case_insensitive,
        compare_exec,
    )
}

fn merge_with_target_with_options(
    store: &SkillStore,
    deployment_id: &str,
    resolutions: Option<Vec<TargetFileResolution>>,
    expected_witness: Option<&str>,
    dry_run: bool,
    force_case_insensitive: Option<bool>,
    compare_exec: bool,
) -> Result<TargetMergeOutcome> {
    let (pre_dep, pre_target, _) = load_deployment_context(store, deployment_id)?;
    ensure_target_wsl_running(&pre_target, &pre_dep.target_path)?;

    let _lock = if dry_run {
        None
    } else {
        let mut target_ids = vec![pre_target.id.clone()];
        for sib in store.list_deployments_for_skill(&pre_dep.skill_id)? {
            target_ids.push(sib.target_id);
        }
        Some(TargetMutationLock::acquire_many(
            target_ids,
            "merge skill with deployment target",
        )?)
    };

    let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
    ensure_target_wsl_running(&target, &deployment.target_path)?;
    ensure_copy_deployment(&deployment, "Merge with target")?;
    ensure_no_pending_sync_conflict(store, &skill, "Merge with target")?;

    let observed = observe_and_classify(&deployment, &target, &skill)?;
    let central_dir = observed.central_dir;
    let target_dir = observed.target_dir;
    let status = observed.status;

    match status.state {
        TargetSyncState::Missing
        | TargetSyncState::ForeignReplaced
        | TargetSyncState::LinkedInSync => {
            bail!(
                "cannot merge {}: deployment at {} is in state {:?}",
                skill.name,
                target_dir.display(),
                status.state
            );
        }
        TargetSyncState::DivergedNoBase => {
            bail!(
                "cannot 3-way merge {} with {}: no recorded base tree exists for this legacy copy; use pull --force or push --force to establish a base",
                skill.name,
                target.display_name
            );
        }
        TargetSyncState::InSync => {
            let center_obs = observed.center_obs.as_ref().expect("InSync has center_obs");
            let target_obs = observed.target_obs.as_ref().expect("InSync has target_obs");
            let live_witness = compute_merge_witness(
                &deployment.id,
                deployment.deployed_tree_oid.as_deref(),
                &center_obs.inventory,
                &target_obs.inventory,
            );
            if expected_witness.is_some_and(|expected| expected != live_witness) {
                return Ok(TargetMergeOutcome::Conflicts {
                    deployment_id: deployment.id,
                    skill_id: skill.id,
                    skill_name: skill.name,
                    target_id: target.id,
                    dry_run,
                    merge_witness: live_witness,
                    witness_stale: true,
                    auto_merged_files: Vec::new(),
                    conflicts: Vec::new(),
                });
            }
            let tree_oid = if !dry_run && !status.has_base_tree {
                Some(heal_in_sync_deployment_tree(
                    store,
                    &deployment,
                    &central_dir,
                    center_obs,
                )?)
            } else {
                deployment.deployed_tree_oid.clone()
            };
            return Ok(TargetMergeOutcome::Merged {
                deployment_id: deployment.id,
                skill_id: skill.id,
                skill_name: skill.name,
                target_id: target.id,
                dry_run,
                merge_witness: Some(live_witness),
                state_before: TargetSyncState::InSync,
                deployed_tree_oid: tree_oid,
                auto_merged_files: Vec::new(),
                resolved_files: Vec::new(),
                kept_library_files: Vec::new(),
                took_target_files: Vec::new(),
                preserved_library_local_only: Vec::new(),
                preserved_target_local_only: Vec::new(),
                refreshed_siblings: Vec::new(),
                skipped_siblings: Vec::new(),
                checkpoint_updated: false,
            });
        }
        TargetSyncState::TargetEdited
        | TargetSyncState::LibraryAhead
        | TargetSyncState::Diverged => {}
    }

    let base_tree = observed.base_tree.with_context(|| {
        format!(
            "cannot 3-way merge {}: base tree {:?} is missing or unpinned in local base store",
            skill.name, deployment.deployed_tree_oid
        )
    })?;
    let center_obs = observed
        .center_obs
        .context("central library observation missing")?;
    let target_obs = observed
        .target_obs
        .context("target copy observation missing")?;

    // Check BOTH sides for protected entries (`CODEX-W2-18`).
    center_obs.ensure_no_protected("Merge with target (library)", &central_dir)?;
    target_obs.ensure_no_protected("Merge with target (target)", &target_dir)?;

    #[cfg(test)]
    safety::invoke_after_authorization_hook(&central_dir, &target_dir);

    let resolution_map = validate_resolutions(resolutions.as_deref())?;
    let case_insensitive = force_case_insensitive
        .unwrap_or_else(|| publication_is_case_insensitive(&central_dir, &target_dir));

    let base_manifest = manifest_from_tree_data(&base_tree);
    let mut plan = merge_plan::plan_target_merge(
        &base_tree,
        &base_manifest,
        &center_obs,
        &target_obs,
        case_insensitive,
        compare_exec,
    )?;

    let live_witness = compute_merge_witness(
        &deployment.id,
        deployment.deployed_tree_oid.as_deref(),
        &center_obs.inventory,
        &target_obs.inventory,
    );
    let all_conflict_dtos: Vec<TargetMergeConflictDto> = plan
        .conflicts
        .iter()
        .map(|conflict| {
            merge_plan::build_conflict_dto_from_observations(
                conflict,
                &base_tree,
                &center_obs,
                &target_obs,
            )
        })
        .collect();

    // Under `TargetMutationLock`, refuse to apply caller resolutions if either
    // side changed since the preview witness was issued — zero disk writes and
    // return the full refreshed conflict list (`CODEX-W3-6`).
    if expected_witness.is_some_and(|expected| expected != live_witness) {
        return Ok(TargetMergeOutcome::Conflicts {
            deployment_id: deployment.id,
            skill_id: skill.id,
            skill_name: skill.name,
            target_id: target.id,
            dry_run,
            merge_witness: live_witness,
            witness_stale: true,
            auto_merged_files: plan.auto_merged_files,
            conflicts: all_conflict_dtos,
        });
    }

    // Match caller-supplied resolutions against conflict paths (and colliding aliases).
    let mut matched_resolutions: HashMap<usize, (&String, &TargetResolutionChoice)> = HashMap::new();
    let mut used_resolution_keys: HashSet<&str> = HashSet::new();

    for (idx, conflict) in plan.conflicts.iter().enumerate() {
        for (supplied_path, choice) in &resolution_map {
            let matches = conflict.alias_paths.iter().any(|alias| {
                if case_insensitive {
                    merge_plan::fold_merge_path(alias, true)
                        == merge_plan::fold_merge_path(supplied_path, true)
                } else {
                    alias == supplied_path
                }
            });
            if matches {
                if matched_resolutions.insert(idx, (supplied_path, choice)).is_some() {
                    bail!(
                        "multiple resolutions supplied for the same conflicting path group {:?}",
                        conflict.path
                    );
                }
                used_resolution_keys.insert(supplied_path.as_str());
            }
        }
    }
    for supplied_path in resolution_map.keys() {
        if !used_resolution_keys.contains(supplied_path.as_str()) {
            bail!(
                "resolution path {supplied_path:?} is not a conflicting file in this merge"
            );
        }
    }

    if matched_resolutions.len() < plan.conflicts.len() {
        return Ok(TargetMergeOutcome::Conflicts {
            deployment_id: deployment.id,
            skill_id: skill.id,
            skill_name: skill.name,
            target_id: target.id,
            dry_run,
            merge_witness: live_witness,
            witness_stale: false,
            auto_merged_files: plan.auto_merged_files,
            conflicts: all_conflict_dtos,
        });
    }

    let mut resolved_files = Vec::new();
    for (idx, conflict) in plan.conflicts.iter().enumerate() {
        let (_, choice) = matched_resolutions
            .get(&idx)
            .expect("all conflicts matched above");
        merge_plan::apply_resolution_to_writes(
            conflict,
            choice,
            &center_obs,
            &target_obs,
            &mut plan.writes,
        )?;
        resolved_files.push(conflict.path.clone());
    }

    // Materialize merged managed tree into an empty staging dir and verify
    // exact file count, exact spellings, hashes, and modes BEFORE either swap (`CODEX-W2-3`).
    let merge_stage = if dry_run {
        StagedTargetSync::new_preview_temp()?
    } else {
        StagedTargetSync::new_private_outside()?
    };
    let merged_dir = merge_stage.contents();
    merge_plan::materialize_and_verify_merged_dir(&plan.writes, &merged_dir)?;

    // Build `merged_obs` and `pre_carryover_tree_oid` directly from the verified
    // merge plan's managed entries so previously-shipped files newly matched by
    // `.gitignore` stay in `deployed_tree_oid` and reach eligible siblings (`R2-10`).
    let merged_obs =
        merge_plan::observed_from_planned_writes(&plan.writes, FullInventory::capture(&merged_dir)?);
    let pre_carryover_tree_oid = if dry_run {
        None
    } else {
        Some(baseline::write_deployment_tree_from_entries(
            &merge_plan::managed_tree_entries_from_writes(&plan.writes),
        )?)
    };

    // Build AND verify each final destination stage directly on its destination
    // filesystem before carrying over local-only files or publishing either side
    // (`R2-03`, `R2-12`).
    let base_ignore_files = ignore_files_from_tree(&base_tree);
    let base_content_manifest = base_tree.content_manifest.as_slice();

    let central_stage = if dry_run {
        StagedTargetSync::new_preview_temp()?
    } else {
        StagedTargetSync::new_sibling(&central_dir)?
    };
    let central_staged = central_stage.contents();
    merge_plan::materialize_and_verify_merged_dir(&plan.writes, &central_staged)
        .context("Merge with target (library stage verification)")?;
    let preserved_library_local_only =
        carry_over_local_only_files(&central_dir, &central_staged, &center_obs.local_only_files)?;
    preserve_shared_dir_modes(&central_dir, &central_staged)?;
    ensure_update_keeps_local_only(
        &central_dir,
        &merged_dir,
        Written::Tree(&central_staged),
        Some(base_content_manifest),
    )
    .context("Merge with target (library)")?;

    let target_stage = if dry_run {
        StagedTargetSync::new_preview_temp()?
    } else {
        StagedTargetSync::new_sibling(&target_dir)?
    };
    let target_staged = target_stage.contents();
    merge_plan::materialize_and_verify_merged_dir(&plan.writes, &target_staged)
        .context("Merge with target (target stage verification)")?;
    let preserved_target_local_only =
        carry_over_local_only_files(&target_dir, &target_staged, &target_obs.local_only_files)?;
    preserve_shared_dir_modes(&target_dir, &target_staged)?;
    ensure_update_keeps_local_only(
        &target_dir,
        &merged_dir,
        Written::Tree(&target_staged),
        Some(base_content_manifest),
    )
    .context("Merge with target (target)")?;

    let sibling_plan = plan_sibling_copy_refreshes(
        store,
        &skill.id,
        &deployment.id,
        &central_dir,
        &central_staged,
        &center_obs.managed_manifest,
        &merged_obs.managed_manifest,
        Some(&base_ignore_files),
        Some(base_content_manifest),
    )?;

    if dry_run {
        return Ok(TargetMergeOutcome::Merged {
            deployment_id: deployment.id,
            skill_id: skill.id,
            skill_name: skill.name,
            target_id: target.id,
            dry_run: true,
            merge_witness: Some(live_witness),
            state_before: status.state,
            deployed_tree_oid: None,
            auto_merged_files: plan.auto_merged_files,
            resolved_files,
            kept_library_files: plan.kept_library_files,
            took_target_files: plan.took_target_files,
            preserved_library_local_only,
            preserved_target_local_only,
            refreshed_siblings: sibling_plan.planned_paths(),
            skipped_siblings: sibling_plan.skipped_paths,
            checkpoint_updated: is_checkpoint_source(&skill.source_type),
        });
    }

    #[cfg(test)]
    {
        safety::invoke_before_publish_hook(&central_dir);
        safety::invoke_before_publish_hook(&target_dir);
    }

    let _ = validated_library_dir(&skill.name, &skill.central_path)?;
    let _ = validated_target_path(&target, &deployment.relative_path, &deployment.target_path)?;
    if center_obs.managed_manifest.ignores != merged_obs.managed_manifest.ignores {
        baseline::remember_replaced_ignore_files(
            &skill.id,
            &center_obs.managed_manifest.ignores,
            &merged_obs.managed_manifest.ignores,
        )?;
    }

    let tree_oid = pre_carryover_tree_oid.expect("non-dry-run computed pre_carryover_tree_oid");
    // Compute fallible post-merge hash BEFORE swapping or pinning (`R2-05`).
    let live_hash = content_hash::hash_directory(&central_staged)?;

    let committed = two_phase_swap_dirs_deferred(
        &central_staged,
        &central_dir,
        &center_obs.inventory,
        &target_staged,
        &target_dir,
        &target_obs.inventory,
        "Merge with target",
    )?;
    drop(central_stage);
    drop(target_stage);
    drop(merge_stage);

    let ref_pin = match CommittedRefPin::pin(&deployment.id, &tree_oid) {
        Ok(pin) => pin,
        Err(err) => {
            let disk_rb = committed.rollback();
            return Err(attach_rollback_error(err, disk_rb));
        }
    };

    let updated_dep = DeploymentRecord {
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        status: "ok".to_string(),
        last_error: None,
        source_hash: Some(live_hash.clone()),
        deployed_tree_oid: Some(tree_oid.clone()),
        ..deployment.clone()
    };
    let db_result = (|| -> Result<()> {
        #[cfg(test)]
        safety::invoke_before_db_commit_hook()?;
        store.update_existing_deployment_atomic(&updated_dep, Some("copy"), false, false)?;
        Ok(())
    })();
    if let Err(err) = db_result {
        let ref_rb = ref_pin.rollback();
        let disk_rb = committed.rollback();
        return Err(attach_rollback_errors(err, ref_rb, disk_rb));
    }
    ref_pin.finalize();
    committed.finalize();

    refresh_skill_content_hash(store, &skill, &live_hash)?;

    let checkpoint_updated = if is_checkpoint_source(&skill.source_type) {
        let note = truncate_note(&format!("merged with {}", target.display_name));
        record_checkpoint_unlocked(&skill.id, &central_dir, Some(&note))?;
        true
    } else {
        false
    };

    let (refreshed_siblings, skipped_siblings) = apply_sibling_copy_refreshes(
        store,
        &skill.id,
        &merged_obs,
        &tree_oid,
        &live_hash,
        sibling_plan,
        Some(&base_ignore_files),
        Some(base_content_manifest),
    )?;

    store.log_audit(
        AuditDraft::new("target_merge")
            .skill(skill.id.clone(), skill.name.clone())
            .detail(format!(
                "merged with {} ({} auto-merged, {} resolved)",
                target.display_name,
                plan.auto_merged_files.len(),
                resolved_files.len()
            ))
            .ok(),
    );

    Ok(TargetMergeOutcome::Merged {
        deployment_id: deployment.id,
        skill_id: skill.id,
        skill_name: skill.name,
        target_id: target.id,
        dry_run: false,
        merge_witness: Some(live_witness),
        state_before: status.state,
        deployed_tree_oid: Some(tree_oid),
        auto_merged_files: plan.auto_merged_files,
        resolved_files,
        kept_library_files: plan.kept_library_files,
        took_target_files: plan.took_target_files,
        preserved_library_local_only,
        preserved_target_local_only,
        refreshed_siblings,
        skipped_siblings,
        checkpoint_updated,
    })
}

// ── symlink conversion & 1-click bulk link_identical (Owner Decision #2) ──

/// Opt-in conversion of a single `InSync` copy deployment into a directory
/// symlink pointing at `skill.central_path` (preserving nested `relative_path`).
///
/// Refuses WSL UNC targets, Antigravity project dirs (`#653`), Hermes bundled
/// skills (`.bundled_manifest`), Hermes Hub-installed skills (`.hub/lock.json`),
/// non-`InSync` copies, copies containing target-only local-only ignored files,
/// and copies containing protected `.git` / symlink / junction metadata.
pub fn convert_copy_to_symlink(
    store: &SkillStore,
    deployment_id: &str,
    dry_run: bool,
) -> Result<ConvertToSymlinkResult> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let _clear_cache = (!dry_run).then_some(skill_identity::ClearPhysicalPathCacheOnDrop);
        convert_copy_to_symlink_in_pass(store, deployment_id, dry_run)
    })
}

fn convert_copy_to_symlink_in_pass(
    store: &SkillStore,
    deployment_id: &str,
    dry_run: bool,
) -> Result<ConvertToSymlinkResult> {
    let (pre_dep, pre_target, pre_skill) = load_deployment_context(store, deployment_id)?;

    // Refuse unsupported/WSL targets purely lexically BEFORE any filesystem
    // syscall or lock acquisition (`AGY-W2-2`, `CODEX-W2-8`).
    if let Some(reason) = unsupported_symlink_target_reason(store, &pre_target) {
        bail!("cannot convert {} to symlink: {reason}", pre_skill.name);
    }
    ensure_target_wsl_running(&pre_target, &pre_dep.target_path)?;

    let _lock = if dry_run {
        None
    } else {
        Some(TargetMutationLock::acquire(
            &pre_target.id,
            "convert copy deployment to symlink",
        )?)
    };

    let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
    if let Some(reason) = unsupported_symlink_target_reason(store, &target) {
        bail!("cannot convert {} to symlink: {reason}", skill.name);
    }
    ensure_target_wsl_running(&target, &deployment.target_path)?;

    let observed = observe_and_classify(&deployment, &target, &skill)?;
    let central_dir = observed.central_dir;
    let target_dir = observed.target_dir;
    let status = observed.status;

    if matches!(deployment.mode.as_str(), "symlink" | "junction") {
        if status.state == TargetSyncState::LinkedInSync {
            return Ok(ConvertToSymlinkResult {
                ok: true,
                dry_run,
                changed: false,
                deployment_id: deployment.id,
                skill_id: skill.id,
                skill_name: skill.name,
                target_id: target.id,
                relative_path: deployment.relative_path,
                target_path: target_dir.to_string_lossy().to_string(),
                mode: deployment.mode,
            });
        }
        bail!(
            "cannot convert {}: deployment is already recorded as {} but is currently {:?}",
            skill.name,
            deployment.mode,
            status.state
        );
    }

    if status.state != TargetSyncState::InSync {
        bail!(
            "cannot convert {} to symlink: copy is {:?}, not in_sync; sync or merge first",
            skill.name,
            status.state
        );
    }

    let center_obs = observed
        .center_obs
        .context("central library observation missing")?;
    let target_obs = observed
        .target_obs
        .context("target copy observation missing")?;
    target_obs.ensure_no_protected("Convert to symlink", &target_dir)?;

    // Replacing `target_dir` with a symlink would destroy target-only ignored files (`CODEX-W2-2`).
    if target_obs.has_local_only_files() {
        bail!(
            "refusing to convert {} to symlink: {} contains target-only ignored files ({}) that replacing with a symlink would destroy",
            skill.name,
            target_dir.display(),
            target_obs.local_only_files.join(", ")
        );
    }

    let guard = TargetProtectionGuard::load(Path::new(&target.skills_dir))?;
    if let Some(reason) =
        guard.protected_reason(&deployment.relative_path, &target_dir, Some(&skill.name))
    {
        bail!(
            "refusing to convert {} to symlink: skill is protected ({reason})",
            skill.name
        );
    }

    sync_engine::ensure_dst_not_inside_src(&central_dir, &target_dir)?;

    if dry_run {
        return Ok(ConvertToSymlinkResult {
            ok: true,
            dry_run: true,
            changed: true,
            deployment_id: deployment.id,
            skill_id: skill.id,
            skill_name: skill.name,
            target_id: target.id,
            relative_path: deployment.relative_path,
            target_path: target_dir.to_string_lossy().to_string(),
            mode: "symlink".to_string(),
        });
    }

    #[cfg(test)]
    safety::invoke_after_authorization_hook(&central_dir, &target_dir);
    #[cfg(test)]
    safety::invoke_before_publish_hook(&target_dir);

    let _ = validated_target_path(&target, &deployment.relative_path, &deployment.target_path)?;
    let fallback = sync_engine::link_fallback_for_tool(&target.agent_key);
    let committed = swap_dir_with_symlink_deferred(
        &central_dir,
        &target_dir,
        &target_obs.inventory,
        fallback,
    )?;

    // Re-verify BOTH sides of exact-equality authorization (library inventory
    // AND live protection metadata) while the real target backup is retained (`R2-07`).
    if let Err(err) = revalidate_conversion_binding(
        Path::new(&target.skills_dir),
        &deployment.relative_path,
        &central_dir,
        &center_obs.inventory,
        &target_dir,
        &skill.name,
    ) {
        let rb = committed.rollback();
        return Err(attach_rollback_error(err, rb));
    }

    let updated = DeploymentRecord {
        mode: "symlink".to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        deployed_tree_oid: None,
        ..deployment.clone()
    };
    let db_result = (|| -> Result<()> {
        #[cfg(test)]
        safety::invoke_before_db_commit_hook()?;
        store.update_existing_deployment_atomic(&updated, Some("copy"), true, false)?;
        Ok(())
    })();
    if let Err(err) = db_result {
        let rb = committed.rollback();
        return Err(attach_rollback_error(err, rb));
    }

    committed.finalize();
    baseline::forget_deployment_tree(&deployment.id);

    store.log_audit(
        AuditDraft::new("convert_copy_to_symlink")
            .skill(skill.id.clone(), skill.name.clone())
            .detail(format!(
                "converted {} in {} to symlink",
                deployment.relative_path, target.display_name
            ))
            .ok(),
    );

    Ok(ConvertToSymlinkResult {
        ok: true,
        dry_run: false,
        changed: true,
        deployment_id: deployment.id,
        skill_id: skill.id,
        skill_name: skill.name,
        target_id: target.id,
        relative_path: deployment.relative_path,
        target_path: target_dir.to_string_lossy().to_string(),
        mode: "symlink".to_string(),
    })
}

/// 1-click bulk conversion of byte-identical copies and `LibraryMatch` inbox
/// entries into managed symlinks (Owner Decision #2).
pub fn link_identical_for_target(
    store: &SkillStore,
    target_id: Option<&str>,
    dry_run: bool,
) -> Result<LinkIdenticalReport> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let _clear_cache = (!dry_run).then_some(skill_identity::ClearPhysicalPathCacheOnDrop);
        link_identical_for_target_in_pass(store, target_id, dry_run)
    })
}

fn link_identical_for_target_in_pass(
    store: &SkillStore,
    target_id: Option<&str>,
    dry_run: bool,
) -> Result<LinkIdenticalReport> {
    let initial_targets: Vec<DeploymentTargetRecord> = match target_id {
        Some(id) => vec![store
            .get_deployment_target(id)?
            .with_context(|| format!("deployment target not found: {id}"))?],
        None => store
            .list_deployment_targets()?
            .into_iter()
            .filter(|t| t.enabled && t.auto_link_identical)
            .collect(),
    };

    let _lock = if dry_run {
        None
    } else {
        let lock_ids: Vec<String> = initial_targets
            .iter()
            .filter(|t| unsupported_symlink_target_reason(store, t).is_none())
            .map(|t| t.id.clone())
            .collect();
        if lock_ids.is_empty() {
            None
        } else {
            Some(TargetMutationLock::acquire_many(
                lock_ids,
                "link identical target skills",
            )?)
        }
    };

    // Re-read targets under lock when mutating so concurrent target changes are visible.
    let targets: Vec<DeploymentTargetRecord> = if dry_run {
        initial_targets
    } else {
        match target_id {
            Some(id) => vec![store
                .get_deployment_target(id)?
                .with_context(|| format!("deployment target not found: {id}"))?],
            None => store
                .list_deployment_targets()?
                .into_iter()
                .filter(|t| t.enabled && t.auto_link_identical)
                .collect(),
        }
    };

    let mut report = LinkIdenticalReport {
        ok: true,
        dry_run,
        linked: Vec::new(),
        skipped_bundled_or_hub: Vec::new(),
        skipped_diverged: Vec::new(),
        skipped_unsupported_target: Vec::new(),
        failed: Vec::new(),
    };

    for target in &targets {
        if let Some(reason) = unsupported_symlink_target_reason(store, target) {
            report.skipped_unsupported_target.push(LinkIdenticalItem {
                target_id: target.id.clone(),
                target_display_name: target.display_name.clone(),
                relative_path: String::new(),
                target_path: target.skills_dir.clone(),
                skill_id: None,
                skill_name: None,
                deployment_id: None,
                entry_id: None,
                reason: Some(reason),
            });
            continue;
        }
        if let Err(err) = hermes_profiles::ensure_wsl_path_running(&target.skills_dir) {
            report.skipped_unsupported_target.push(LinkIdenticalItem {
                target_id: target.id.clone(),
                target_display_name: target.display_name.clone(),
                relative_path: String::new(),
                target_path: target.skills_dir.clone(),
                skill_id: None,
                skill_name: None,
                deployment_id: None,
                entry_id: None,
                reason: Some(format!("{err:#}")),
            });
            continue;
        }

        let guard = match TargetProtectionGuard::load(Path::new(&target.skills_dir)) {
            Ok(guard) => guard,
            Err(err) => {
                report.failed.push(LinkIdenticalItem {
                    target_id: target.id.clone(),
                    target_display_name: target.display_name.clone(),
                    relative_path: String::new(),
                    target_path: target.skills_dir.clone(),
                    skill_id: None,
                    skill_name: None,
                    deployment_id: None,
                    entry_id: None,
                    reason: Some(format!("{err:#}")),
                });
                continue;
            }
        };

        // Gate relative-path folding on target filesystem semantics (`AGY-W2-10`, `R2-03`),
        // checking exact paths first and physical directory identity on folded collisions
        // so coexisting distinct NTFS/APFS directories never suppress each other.
        let skills_root = Path::new(&target.skills_dir);
        let case_insensitive =
            target_registry::dir_uses_case_insensitive_fs(&target.skills_dir);

        // Load protected `target_entries` dispositions (`ExternalOwned` / `Ignored`)
        // BEFORE Pass 1 so tracked copies with shadow dispositions are skipped (`CODEX-W2-23`).
        let entries = store.list_target_entries(Some(&target.id))?;
        let mut protected_exact: HashMap<String, UserDisposition> = HashMap::new();
        let mut protected_by_fold: HashMap<String, Vec<(String, UserDisposition)>> = HashMap::new();
        let mut exact_entry_paths: HashSet<String> = HashSet::new();
        for entry in &entries {
            let exact = target_registry::normalize_relative_path(&entry.relative_path);
            exact_entry_paths.insert(exact.clone());
            if matches!(
                entry.user_disposition,
                UserDisposition::ExternalOwned | UserDisposition::Ignored
            ) {
                protected_exact.insert(exact.clone(), entry.user_disposition);
                if case_insensitive {
                    let folded = target_registry::fold_relative_path_for_fs(&exact, true);
                    protected_by_fold
                        .entry(folded)
                        .or_default()
                        .push((exact, entry.user_disposition));
                }
            }
        }

        let lookup_protected_disposition = |rel: &str| -> Option<UserDisposition> {
            let exact = target_registry::normalize_relative_path(rel);
            if let Some(disp) = protected_exact.get(&exact).copied() {
                return Some(disp);
            }
            if !case_insensitive || exact_entry_paths.contains(&exact) {
                return None;
            }
            let folded = target_registry::fold_relative_path_for_fs(&exact, true);
            protected_by_fold
                .get(&folded)?
                .iter()
                .find_map(|(entry_rel, disp)| {
                    target_registry::exact_or_confirmed_physical_alias(
                        Some(skills_root),
                        entry_rel,
                        &exact,
                        true,
                    )
                    .then_some(*disp)
                })
        };

        let mut handled_exact: HashSet<String> = HashSet::new();
        let mut handled_by_fold: HashMap<String, Vec<String>> = HashMap::new();
        let fallback = sync_engine::link_fallback_for_tool(&target.agent_key);

        // Pass 1: tracked `copy` deployments.
        let deployments = store.list_deployments_for_target(&target.id)?;
        for dep in deployments {
            let exact_rel = target_registry::normalize_relative_path(&dep.relative_path);
            handled_exact.insert(exact_rel.clone());
            if case_insensitive {
                let folded = target_registry::fold_relative_path_for_fs(&exact_rel, true);
                handled_by_fold
                    .entry(folded)
                    .or_default()
                    .push(exact_rel.clone());
            }
            if dep.mode != "copy" || !dep.enabled {
                continue;
            }

            let skill = match store.get_skill_by_id(&dep.skill_id)? {
                Some(skill) => skill,
                None => {
                    report.failed.push(LinkIdenticalItem {
                        target_id: target.id.clone(),
                        target_display_name: target.display_name.clone(),
                        relative_path: dep.relative_path.clone(),
                        target_path: dep.target_path.clone(),
                        skill_id: Some(dep.skill_id.clone()),
                        skill_name: None,
                        deployment_id: Some(dep.id.clone()),
                        entry_id: None,
                        reason: Some(format!("skill {} not found", dep.skill_id)),
                    });
                    continue;
                }
            };

            let base_item_raw = |target_path: String, reason: Option<String>| LinkIdenticalItem {
                target_id: target.id.clone(),
                target_display_name: target.display_name.clone(),
                relative_path: dep.relative_path.clone(),
                target_path,
                skill_id: Some(skill.id.clone()),
                skill_name: Some(skill.name.clone()),
                deployment_id: Some(dep.id.clone()),
                entry_id: None,
                reason,
            };

            if let Some(disp) = lookup_protected_disposition(&dep.relative_path) {
                report.skipped_diverged.push(base_item_raw(
                    dep.target_path.clone(),
                    Some(format!(
                        "preserved target entry disposition is {}",
                        disp.as_str()
                    )),
                ));
                continue;
            }

            let observed = match observe_and_classify(&dep, target, &skill) {
                Ok(obs) => obs,
                Err(err) => {
                    report
                        .failed
                        .push(base_item_raw(dep.target_path.clone(), Some(format!("{err:#}"))));
                    continue;
                }
            };
            let central_dir = observed.central_dir;
            let target_dir = observed.target_dir;
            let target_path_str = target_dir.to_string_lossy().to_string();

            if let Some(reason) =
                guard.protected_reason(&dep.relative_path, &target_dir, Some(&skill.name))
            {
                report
                    .skipped_bundled_or_hub
                    .push(base_item_raw(target_path_str, Some(reason.to_string())));
                continue;
            }

            if observed.status.state != TargetSyncState::InSync {
                report.skipped_diverged.push(base_item_raw(
                    target_path_str,
                    Some(format!("state is {:?}", observed.status.state)),
                ));
                continue;
            }

            let (Some(center_obs), Some(target_obs)) = (observed.center_obs, observed.target_obs)
            else {
                report.failed.push(base_item_raw(
                    target_path_str,
                    Some("observation unavailable".to_string()),
                ));
                continue;
            };

            if !target_obs.protected_entries.is_empty() {
                report.skipped_diverged.push(base_item_raw(
                    target_path_str,
                    Some(format!(
                        "contains protected entries: {}",
                        target_obs.protected_entries.join(", ")
                    )),
                ));
                continue;
            }
            if target_obs.has_local_only_files() {
                report.skipped_diverged.push(base_item_raw(
                    target_path_str,
                    Some(format!(
                        "contains target-only ignored files: {}",
                        target_obs.local_only_files.join(", ")
                    )),
                ));
                continue;
            }

            if dry_run {
                if let Err(err) = sync_engine::ensure_dst_not_inside_src(&central_dir, &target_dir)
                {
                    report
                        .failed
                        .push(base_item_raw(target_path_str, Some(format!("{err:#}"))));
                } else {
                    report.linked.push(base_item_raw(target_path_str, None));
                }
                continue;
            }

            #[cfg(test)]
            safety::invoke_after_authorization_hook(&central_dir, &target_dir);

            let applied = (|| -> Result<()> {
                let committed = swap_dir_with_symlink_deferred(
                    &central_dir,
                    &target_dir,
                    &target_obs.inventory,
                    fallback,
                )?;
                if let Err(err) = revalidate_conversion_binding(
                    Path::new(&target.skills_dir),
                    &dep.relative_path,
                    &central_dir,
                    &center_obs.inventory,
                    &target_dir,
                    &skill.name,
                ) {
                    let rb = committed.rollback();
                    return Err(attach_rollback_error(err, rb));
                }
                let updated = DeploymentRecord {
                    mode: "symlink".to_string(),
                    status: "ok".to_string(),
                    last_error: None,
                    synced_at: Some(chrono::Utc::now().timestamp_millis()),
                    deployed_tree_oid: None,
                    ..dep.clone()
                };
                let db_res = (|| -> Result<()> {
                    #[cfg(test)]
                    safety::invoke_before_db_commit_hook()?;
                    store.update_existing_deployment_atomic(&updated, Some("copy"), true, true)?;
                    Ok(())
                })();
                if let Err(err) = db_res {
                    let rb = committed.rollback();
                    return Err(attach_rollback_error(err, rb));
                }
                committed.finalize();
                baseline::forget_deployment_tree(&dep.id);
                Ok(())
            })();

            match applied {
                Ok(()) => report.linked.push(base_item_raw(target_path_str, None)),
                Err(err) => report
                    .failed
                    .push(base_item_raw(target_path_str, Some(format!("{err:#}")))),
            }
        }

        // Pass 2: unmanaged `target_entries` classified as `LibraryMatch` + `Inbox`.
        for entry in entries {
            if entry.ownership_class != OwnershipClass::LibraryMatch
                || entry.user_disposition != UserDisposition::Inbox
            {
                continue;
            }
            let exact_rel = target_registry::normalize_relative_path(&entry.relative_path);
            let already_handled = handled_exact.contains(&exact_rel)
                || (case_insensitive
                    && handled_by_fold
                        .get(&target_registry::fold_relative_path_for_fs(&exact_rel, true))
                        .is_some_and(|dep_rels| {
                            dep_rels.iter().any(|dep_rel| {
                                target_registry::exact_or_confirmed_physical_alias(
                                    Some(skills_root),
                                    dep_rel,
                                    &exact_rel,
                                    true,
                                )
                            })
                        }));
            if already_handled {
                continue;
            }

            let Some(skill_id) = entry.matched_skill_id.as_deref() else {
                report.skipped_diverged.push(LinkIdenticalItem {
                    target_id: target.id.clone(),
                    target_display_name: target.display_name.clone(),
                    relative_path: entry.relative_path.clone(),
                    target_path: entry.found_path.clone(),
                    skill_id: None,
                    skill_name: None,
                    deployment_id: None,
                    entry_id: Some(entry.id.clone()),
                    reason: Some("library_match entry has no matched_skill_id".to_string()),
                });
                continue;
            };

            let skill = match store.get_skill_by_id(skill_id)? {
                Some(skill) => skill,
                None => {
                    report.failed.push(LinkIdenticalItem {
                        target_id: target.id.clone(),
                        target_display_name: target.display_name.clone(),
                        relative_path: entry.relative_path.clone(),
                        target_path: entry.found_path.clone(),
                        skill_id: Some(skill_id.to_string()),
                        skill_name: None,
                        deployment_id: None,
                        entry_id: Some(entry.id.clone()),
                        reason: Some(format!("matched skill {skill_id} not found")),
                    });
                    continue;
                }
            };

            let (central_dir, target_dir) = match (
                validated_library_dir(&skill.name, &skill.central_path),
                validated_target_path(target, &entry.relative_path, &entry.found_path),
            ) {
                (Ok(c), Ok(t)) => (c, t),
                (Err(err), _) | (_, Err(err)) => {
                    report.failed.push(LinkIdenticalItem {
                        target_id: target.id.clone(),
                        target_display_name: target.display_name.clone(),
                        relative_path: entry.relative_path.clone(),
                        target_path: entry.found_path.clone(),
                        skill_id: Some(skill.id.clone()),
                        skill_name: Some(skill.name.clone()),
                        deployment_id: None,
                        entry_id: Some(entry.id.clone()),
                        reason: Some(format!("{err:#}")),
                    });
                    continue;
                }
            };

            let base_item = |deployment_id: Option<String>, reason: Option<String>| LinkIdenticalItem {
                target_id: target.id.clone(),
                target_display_name: target.display_name.clone(),
                relative_path: entry.relative_path.clone(),
                target_path: target_dir.to_string_lossy().to_string(),
                skill_id: Some(skill.id.clone()),
                skill_name: Some(skill.name.clone()),
                deployment_id,
                entry_id: Some(entry.id.clone()),
                reason,
            };

            if let Some(reason) =
                guard.protected_reason(&entry.relative_path, &target_dir, Some(&skill.name))
            {
                report
                    .skipped_bundled_or_hub
                    .push(base_item(None, Some(reason.to_string())));
                continue;
            }

            let disk_state = match sync_engine::classify_target(&target_dir, Some(&central_dir)) {
                Ok(state) => state,
                Err(err) => {
                    report.failed.push(base_item(None, Some(format!("{err:#}"))));
                    continue;
                }
            };
            if disk_state != sync_engine::TargetState::RealDir {
                report.skipped_diverged.push(base_item(
                    None,
                    Some(format!("entry is no longer a real directory ({disk_state:?})")),
                ));
                continue;
            }

            let (center_obs, target_obs) = match (
                ObservedSkillDir::capture(&central_dir, None),
                ObservedSkillDir::capture(&target_dir, None),
            ) {
                (Ok(c), Ok(t)) => (c, t),
                (Err(err), _) | (_, Err(err)) => {
                    report.failed.push(base_item(None, Some(format!("{err:#}"))));
                    continue;
                }
            };

            if !target_obs.protected_entries.is_empty() {
                report.skipped_diverged.push(base_item(
                    None,
                    Some(format!(
                        "contains protected entries: {}",
                        target_obs.protected_entries.join(", ")
                    )),
                ));
                continue;
            }
            if target_obs.has_local_only_files() {
                report.skipped_diverged.push(base_item(
                    None,
                    Some(format!(
                        "contains target-only ignored files: {}",
                        target_obs.local_only_files.join(", ")
                    )),
                ));
                continue;
            }
            if !manifests_equal(&center_obs.managed_manifest, &target_obs.managed_manifest) {
                report.skipped_diverged.push(base_item(
                    None,
                    Some("live directory differs from central library".to_string()),
                ));
                continue;
            }

            if dry_run {
                if let Err(err) = sync_engine::ensure_dst_not_inside_src(&central_dir, &target_dir)
                {
                    report.failed.push(base_item(None, Some(format!("{err:#}"))));
                } else {
                    report.linked.push(base_item(None, None));
                }
                continue;
            }

            #[cfg(test)]
            safety::invoke_after_authorization_hook(&central_dir, &target_dir);

            let applied = (|| -> Result<String> {
                let committed = swap_dir_with_symlink_deferred(
                    &central_dir,
                    &target_dir,
                    &target_obs.inventory,
                    fallback,
                )?;
                if let Err(err) = revalidate_conversion_binding(
                    Path::new(&target.skills_dir),
                    &entry.relative_path,
                    &central_dir,
                    &center_obs.inventory,
                    &target_dir,
                    &skill.name,
                ) {
                    let rb = committed.rollback();
                    return Err(attach_rollback_error(err, rb));
                }
                let now = chrono::Utc::now().timestamp_millis();
                let source_hash = content_hash::hash_directory(&central_dir).ok();
                let new_dep = DeploymentRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    skill_id: skill.id.clone(),
                    target_id: target.id.clone(),
                    relative_path: entry.relative_path.clone(),
                    target_path: target_dir.to_string_lossy().to_string(),
                    mode: "symlink".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(now),
                    last_error: None,
                    source_hash,
                    deployed_tree_oid: None,
                };
                let saved = (|| -> Result<DeploymentRecord> {
                    #[cfg(test)]
                    safety::invoke_before_db_commit_hook()?;
                    store.commit_linked_inbox_entry_atomic(&entry, &new_dep)
                })();
                match saved {
                    Ok(saved) => {
                        committed.finalize();
                        Ok(saved.id)
                    }
                    Err(err) => {
                        let rb = committed.rollback();
                        Err(attach_rollback_error(err, rb))
                    }
                }
            })();

            match applied {
                Ok(dep_id) => report.linked.push(base_item(Some(dep_id), None)),
                Err(err) => report.failed.push(base_item(None, Some(format!("{err:#}")))),
            }
        }
    }

    report.ok = report.failed.is_empty();
    if !dry_run && !report.linked.is_empty() {
        store.log_audit(
            AuditDraft::new("link_identical")
                .detail(format!(
                    "linked {} identical copy(s), skipped {} bundled/hub, {} diverged, {} unsupported",
                    report.linked.len(),
                    report.skipped_bundled_or_hub.len(),
                    report.skipped_diverged.len(),
                    report.skipped_unsupported_target.len()
                ))
                .ok(),
        );
    }
    Ok(report)
}

// ── internal helpers: sibling refresh, metadata & rollback ──

struct PlannedSiblingRefresh {
    dep: DeploymentRecord,
    target_dir: PathBuf,
    obs: ObservedSkillDir,
}

struct SiblingCopyPlan {
    clean_to_refresh: Vec<PlannedSiblingRefresh>,
    skipped_paths: Vec<String>,
}

impl SiblingCopyPlan {
    fn planned_paths(&self) -> Vec<String> {
        self.clean_to_refresh
            .iter()
            .map(|item| item.dep.target_path.clone())
            .collect()
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_sibling_copy_refreshes(
    store: &SkillStore,
    skill_id: &str,
    origin_deployment_id: &str,
    central_dir: &Path,
    candidate_library: &Path,
    pre_lib_managed: &DirManifest,
    post_lib_managed: &DirManifest,
    base_ignore_files: Option<&[IgnoreFile]>,
    base_content_manifest: Option<&[BaselineFile]>,
) -> Result<SiblingCopyPlan> {
    hermes_profiles::with_wsl_probe_pass(|| {
        plan_sibling_copy_refreshes_in_pass(
            store,
            skill_id,
            origin_deployment_id,
            central_dir,
            candidate_library,
            pre_lib_managed,
            post_lib_managed,
            base_ignore_files,
            base_content_manifest,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn plan_sibling_copy_refreshes_in_pass(
    store: &SkillStore,
    skill_id: &str,
    origin_deployment_id: &str,
    central_dir: &Path,
    candidate_library: &Path,
    pre_lib_managed: &DirManifest,
    post_lib_managed: &DirManifest,
    base_ignore_files: Option<&[IgnoreFile]>,
    base_content_manifest: Option<&[BaselineFile]>,
) -> Result<SiblingCopyPlan> {
    let deployments = store.list_deployments_for_skill(skill_id)?;
    let disabled_tools = tool_service::get_disabled_tools(store);
    let mut clean_to_refresh = Vec::new();
    let mut skipped_paths = Vec::new();

    for dep in deployments {
        if dep.id == origin_deployment_id || dep.mode != "copy" {
            continue;
        }
        let Some(target) = store.get_deployment_target(&dep.target_id)? else {
            skipped_paths.push(dep.target_path.clone());
            continue;
        };

        // Disabled parent target, disabled deployment, or disabled global tool
        // MUST be skipped BEFORE touching the filesystem (`CODEX-W2-7`).
        if !is_deployment_effectively_enabled(&dep, &target, &disabled_tools) {
            skipped_paths.push(dep.target_path.clone());
            continue;
        }

        // Stopped WSL sibling MUST be skipped purely lexically with zero FS
        // syscalls (`AGY-W2-2`, `CODEX-W2-8`).
        if hermes_profiles::is_stopped_wsl_path(&target.skills_dir).is_some()
            || hermes_profiles::is_stopped_wsl_path(&dep.target_path).is_some()
        {
            skipped_paths.push(dep.target_path.clone());
            continue;
        }

        let Ok(target_dir) = validated_target_path(&target, &dep.relative_path, &dep.target_path)
        else {
            skipped_paths.push(dep.target_path.clone());
            continue;
        };

        let disk_state = match sync_engine::classify_target(&target_dir, Some(central_dir)) {
            Ok(state) => state,
            Err(_) => {
                skipped_paths.push(dep.target_path.clone());
                continue;
            }
        };
        if disk_state != sync_engine::TargetState::RealDir {
            skipped_paths.push(dep.target_path.clone());
            continue;
        }

        let sibling_base = dep
            .deployed_tree_oid
            .as_deref()
            .and_then(|oid| baseline::read_verified_deployment_tree(&dep.id, oid).ok().flatten());
        let sibling_base_content = sibling_base
            .as_ref()
            .map(|t| t.content_manifest.as_slice())
            .or(base_content_manifest);

        let Ok(sibling_obs) = ObservedSkillDir::capture(&target_dir, sibling_base_content) else {
            skipped_paths.push(dep.target_path.clone());
            continue;
        };
        if !sibling_obs.protected_entries.is_empty() {
            skipped_paths.push(dep.target_path.clone());
            continue;
        }

        if manifests_equal(&sibling_obs.managed_manifest, post_lib_managed) {
            continue;
        }

        let matches_pre_lib = manifests_equal(&sibling_obs.managed_manifest, pre_lib_managed);
        let matches_own_base = sibling_base
            .as_ref()
            .map(manifest_from_tree_data)
            .is_some_and(|bm| manifests_equal(&sibling_obs.managed_manifest, &bm));
        if !matches_pre_lib && !matches_own_base {
            skipped_paths.push(dep.target_path.clone());
            continue;
        }

        let exposure_ok = ensure_replacement_keeps_local_only(
            "Refresh sibling copy",
            &target_dir,
            candidate_library,
            base_ignore_files,
            sibling_base_content,
            CheckFiles::ReplacedOrDeleted,
        )
        .is_ok();
        if !exposure_ok {
            skipped_paths.push(dep.target_path.clone());
            continue;
        }

        clean_to_refresh.push(PlannedSiblingRefresh {
            dep,
            target_dir,
            obs: sibling_obs,
        });
    }

    skipped_paths.sort();
    Ok(SiblingCopyPlan {
        clean_to_refresh,
        skipped_paths,
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_sibling_copy_refreshes(
    store: &SkillStore,
    skill_id: &str,
    published_managed_obs: &ObservedSkillDir,
    managed_tree_oid: &str,
    live_hash: &str,
    plan: SiblingCopyPlan,
    base_ignore_files: Option<&[IgnoreFile]>,
    base_content_manifest: Option<&[BaselineFile]>,
) -> Result<(Vec<String>, Vec<String>)> {
    let disabled_tools = tool_service::get_disabled_tools(store);
    let mut refreshed = Vec::new();
    let mut skipped = plan.skipped_paths;

    for item in plan.clean_to_refresh {
        let dep_id = item.dep.id.clone();
        let target_path_label = item.dep.target_path.clone();

        // Re-verify deployment and parent target enabled state & WSL non-wake
        // right before applying (`CODEX-W2-7`, `CODEX-W2-8`).
        let fresh_dep = match store.get_deployment(&dep_id)? {
            Some(d) => d,
            None => {
                skipped.push(target_path_label);
                continue;
            }
        };
        let Some(fresh_target) = store.get_deployment_target(&fresh_dep.target_id)? else {
            skipped.push(target_path_label);
            continue;
        };
        if fresh_dep.mode != "copy"
            || !is_deployment_effectively_enabled(&fresh_dep, &fresh_target, &disabled_tools)
            || hermes_profiles::is_stopped_wsl_path(&fresh_target.skills_dir).is_some()
            || hermes_profiles::is_stopped_wsl_path(&fresh_dep.target_path).is_some()
        {
            skipped.push(target_path_label);
            continue;
        }

        let applied = (|| -> Result<()> {
            let stage = StagedTargetSync::new_sibling(&item.target_dir)?;
            let staged = stage.contents();
            // Write ONLY managed files, then carry over sibling's local-only files (`CODEX-W2-2`).
            published_managed_obs.write_managed_to(&staged)?;
            let _ = carry_over_local_only_files(
                &item.target_dir,
                &staged,
                &item.obs.local_only_files,
            )?;
            preserve_shared_dir_modes(&item.target_dir, &staged)?;
            ensure_replacement_keeps_local_only(
                "Refresh sibling copy",
                &item.target_dir,
                &staged,
                base_ignore_files,
                base_content_manifest,
                CheckFiles::ReplacedOrDeleted,
            )?;

            let committed = swap_dir_checked_deferred(
                &staged,
                &item.target_dir,
                &item.obs.inventory,
                "Refresh sibling copy",
            )?;
            drop(stage);

            let ref_pin = match CommittedRefPin::pin(&fresh_dep.id, managed_tree_oid) {
                Ok(pin) => pin,
                Err(err) => {
                    let disk_rb = committed.rollback();
                    return Err(attach_rollback_error(err, disk_rb));
                }
            };

            let updated = DeploymentRecord {
                synced_at: Some(chrono::Utc::now().timestamp_millis()),
                status: "ok".to_string(),
                last_error: None,
                source_hash: Some(live_hash.to_string()),
                deployed_tree_oid: Some(managed_tree_oid.to_string()),
                ..fresh_dep.clone()
            };
            if let Err(err) =
                store.update_existing_deployment_atomic(&updated, Some("copy"), false, false)
            {
                let ref_rb = ref_pin.rollback();
                let disk_rb = committed.rollback();
                return Err(attach_rollback_errors(err, ref_rb, disk_rb));
            }
            ref_pin.finalize();
            committed.finalize();
            Ok(())
        })();

        match applied {
            Ok(()) => refreshed.push(target_path_label),
            Err(err) => {
                log::warn!(
                    "skipped sibling copy refresh for {}: {err:#}",
                    target_path_label
                );
                skipped.push(target_path_label);
            }
        }
    }

    refreshed.sort();
    skipped.sort();
    skipped.dedup();
    if skipped.is_empty() {
        let _ = baseline::forget_replaced_ignore_files(skill_id);
    }
    Ok((refreshed, skipped))
}

fn revalidate_conversion_binding(
    skills_dir: &Path,
    relative_path: &str,
    central_dir: &Path,
    expected_central_inv: &FullInventory,
    target_dir: &Path,
    skill_name: &str,
) -> Result<()> {
    let live_central_inv = FullInventory::capture(central_dir).with_context(|| {
        format!(
            "Convert to symlink stopped: failed to re-verify library directory {}",
            central_dir.display()
        )
    })?;
    if live_central_inv != *expected_central_inv {
        bail!(
            "Convert to symlink stopped: library directory {} changed externally after authorization; original target copy restored",
            central_dir.display()
        );
    }
    let live_guard = TargetProtectionGuard::load(skills_dir)?;
    if let Some(reason) = live_guard.protected_reason(relative_path, target_dir, Some(skill_name)) {
        bail!(
            "Convert to symlink stopped: skill {skill_name} is now protected ({reason}); original target copy restored"
        );
    }
    Ok(())
}

fn attach_rollback_error(primary: anyhow::Error, rollback: Result<()>) -> anyhow::Error {
    match rollback {
        Ok(()) => primary,
        Err(rb_err) => primary.context(format!("rollback warning: {rb_err:#}")),
    }
}

fn attach_rollback_errors(
    primary: anyhow::Error,
    ref_rollback: Result<()>,
    disk_rollback: Result<()>,
) -> anyhow::Error {
    let mut warnings = Vec::new();
    if let Err(err) = ref_rollback {
        warnings.push(format!("deployment ref rollback failed: {err:#}"));
    }
    if let Err(err) = disk_rollback {
        warnings.push(format!("disk rollback warning: {err:#}"));
    }
    if warnings.is_empty() {
        primary
    } else {
        primary.context(warnings.join("; "))
    }
}

fn validate_resolutions(
    resolutions: Option<&[TargetFileResolution]>,
) -> Result<BTreeMap<String, TargetResolutionChoice>> {
    let mut map = BTreeMap::new();
    let Some(items) = resolutions else {
        return Ok(map);
    };
    for item in items {
        let normalized = item.path.replace('\\', "/");
        validate_manifest_rel_path(&normalized)?;
        if let TargetResolutionChoice::CustomContent { content } = &item.choice {
            if skill_update_merge::has_conflict_markers(content.as_bytes()) {
                bail!(
                    "custom resolution for {normalized:?} still contains conflict markers; resolve them first"
                );
            }
        }
        if map.insert(normalized.clone(), item.choice.clone()).is_some() {
            bail!("duplicate resolution supplied for {normalized:?}");
        }
    }
    Ok(map)
}

fn load_deployment_context(
    store: &SkillStore,
    deployment_id: &str,
) -> Result<(DeploymentRecord, DeploymentTargetRecord, SkillRecord)> {
    let deployment = store
        .get_deployment(deployment_id)?
        .with_context(|| format!("deployment not found: {deployment_id}"))?;
    let target = store
        .get_deployment_target(&deployment.target_id)?
        .with_context(|| {
            format!(
                "deployment target {} not found for deployment {}",
                deployment.target_id, deployment.id
            )
        })?;
    let skill = store
        .get_skill_by_id(&deployment.skill_id)?
        .with_context(|| {
            format!(
                "skill {} not found for deployment {}",
                deployment.skill_id, deployment.id
            )
        })?;
    Ok((deployment, target, skill))
}

fn ensure_copy_deployment(deployment: &DeploymentRecord, action: &str) -> Result<()> {
    if deployment.mode != "copy" {
        bail!(
            "{action} only applies to copy-mode deployments (deployment {} uses mode {:?})",
            deployment.id,
            deployment.mode
        );
    }
    Ok(())
}

fn ensure_no_pending_sync_conflict(
    store: &SkillStore,
    skill: &SkillRecord,
    action: &str,
) -> Result<()> {
    let has_pending = store
        .list_pending_conflicts()?
        .into_iter()
        .any(|row| row.skill_id == skill.id);
    if has_pending {
        bail!(
            "{action} stopped: a library sync conflict on {} is pending; resolve it first",
            skill.name
        );
    }
    Ok(())
}

fn heal_in_sync_deployment_tree(
    store: &SkillStore,
    deployment: &DeploymentRecord,
    central_dir: &Path,
    obs: &ObservedSkillDir,
) -> Result<String> {
    let tree_oid = baseline::write_deployment_tree_from_entries(&obs.managed_tree_entries())?;
    let source_hash = content_hash::hash_directory(central_dir).ok();
    let ref_pin = CommittedRefPin::pin(&deployment.id, &tree_oid)?;

    let updated = DeploymentRecord {
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        status: "ok".to_string(),
        last_error: None,
        source_hash: source_hash.or_else(|| deployment.source_hash.clone()),
        deployed_tree_oid: Some(tree_oid.clone()),
        ..deployment.clone()
    };
    if let Err(err) = store.update_existing_deployment_atomic(&updated, Some("copy"), false, false) {
        let ref_rb = ref_pin.rollback();
        return Err(attach_rollback_error(err, ref_rb));
    }
    ref_pin.finalize();
    Ok(tree_oid)
}

fn refresh_skill_content_hash(
    store: &SkillStore,
    skill: &SkillRecord,
    live_hash: &str,
) -> Result<()> {
    if skill.content_hash.as_deref() == Some(live_hash) {
        return Ok(());
    }
    let mut updated = skill.clone();
    updated.content_hash = Some(live_hash.to_string());
    updated.updated_at = chrono::Utc::now().timestamp_millis();
    store.upsert_skill(&updated)
}

pub(crate) fn ignore_files_from_tree(tree: &DeploymentTreeData) -> Vec<IgnoreFile> {
    tree.ignore_manifest
        .iter()
        .map(|entry| {
            let text = tree
                .blobs
                .get(&entry.path)
                .and_then(|blob| String::from_utf8(blob.bytes.clone()).ok());
            IgnoreFile {
                path: entry.path.clone(),
                sha256: entry.sha256.clone(),
                text,
            }
        })
        .collect()
}

fn truncate_note(note: &str) -> String {
    let collapsed = note.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_NOTE_CHARS).collect()
}

#[cfg(test)]
mod tests;
