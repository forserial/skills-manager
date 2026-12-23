//! Unified multi-instance target deploy & undeploy engine (`B-6`).
//!
//! Operates uniformly across all `deployment_targets.id` kinds (`GlobalAgent`,
//! `AgentInstance`, `SharedDir`, `ProjectDir`, and `LinkedWorkspace`) under one
//! canonical `RepoLock -> sorted TargetLockLease` lock boundary:
//! - Lexical non-waking WSL guards and central-library destination exclusion.
//! - Hermes `.bundled_manifest` / `.hub/lock.json` and `ExternalOwned` protection
//!   on both deploy and undeploy.
//! - Full on-disk copy observation preserving target-only `.gitignore` files on
//!   copy refreshes and refusing lossy copy-to-symlink conversions or nested `.git`.
//! - Cross-target physical reader survivor checks and sibling pin synchronization.
//! - Two-phase disk staging/backup with rollback if `baselines.git` pinning or
//!   the single atomic SQLite commit transaction fails.

use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::core::baseline::{self, CommittedRefPin, DeploymentTreeData};
use crate::core::error::{AppError, ErrorKind, TargetConflictDetail};
use crate::core::skill_identity::{
    self, IdentityCollisionWarningDto, NonWakingPathStatus, ProjectedBatchEntry,
    SafeEntryResolution,
};
use crate::core::skill_placement;
use crate::core::skill_store::{SkillRecord, SkillStore, SkillTargetRecord};
use crate::core::skill_update_merge::exposure::{
    ensure_replacement_keeps_local_only, CheckFiles,
};
use crate::core::target_registry::hermes_profiles;
use crate::core::target_registry::{
    self, DeploymentRecord, DeploymentTargetRecord, OwnershipClass, TargetKind, UserDisposition,
};
use crate::core::target_sync::safety::{
    self, CommittedDirSwap, CommittedSymlinkSwap, FullInventory, ObservedSkillDir,
    StagedTargetSync, TargetMutationLock, TargetProtectionGuard,
};
use crate::core::target_sync::{self, TargetSyncState};
use crate::core::{
    content_hash, deployment_diagnostics, file_watcher, skill_metadata,
    sync_engine, tool_adapters,
};

const MAX_LOCK_RELOAD_ATTEMPTS: usize = 4;

/// Options controlling a single or batch target deployment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetDeployOptions {
    /// Optional POSIX category subdirectory beneath `target.skills_dir`
    /// (for recursive targets such as Hermes profiles, e.g. `"mlops/evaluation"`).
    pub category_rel_dir: Option<String>,
    /// Explicit mode override (`"copy"` or `"symlink"`). Refused if `"symlink"`
    /// is requested on a copy-only target (such as WSL UNC or Antigravity project dirs).
    pub mode_override: Option<String>,
    /// When `true`, performs full validation, protection, conflict, and identity
    /// checks with zero disk, `baselines.git`, or SQLite mutations.
    pub dry_run: bool,
    /// When `true`, allows overwriting an already-owned copy deployment that has
    /// unpushed target edits (`TargetEdited`, `Diverged`, or `DivergedNoBase`).
    pub force_overwrite_diverged: bool,
}

/// Options controlling a target undeploy operation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetUndeployOptions {
    /// When `true`, validates removal eligibility with zero disk, `baselines.git`,
    /// or SQLite mutations.
    pub dry_run: bool,
    /// Must be `true` to delete a managed copy deployment that holds unpushed
    /// target edits, local-only ignored files, or protected entries.
    pub allow_discard_unpushed_copy_edits: bool,
}

/// Result of deploying one skill into one `deployment_targets.id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDeployOutcome {
    pub ok: bool,
    pub dry_run: bool,
    pub changed: bool,
    pub skill_id: String,
    pub skill_name: String,
    pub target_id: String,
    pub target_display_name: String,
    pub target_kind: TargetKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    pub relative_path: String,
    pub target_path: String,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployed_tree_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identity_warnings: Vec<IdentityCollisionWarningDto>,
}

/// Result of undeploying one skill from one `deployment_targets.id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetUndeployOutcome {
    pub ok: bool,
    pub dry_run: bool,
    pub changed: bool,
    pub removed_from_disk: bool,
    pub removed_db_record: bool,
    pub skill_id: String,
    pub skill_name: String,
    pub target_id: String,
    pub target_display_name: String,
    pub target_kind: TargetKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
}

/// One failed skill inside `batch_deploy_to_target`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTargetDeployFailure {
    pub skill_id: String,
    pub error_kind: String,
    pub message: String,
}

/// Aggregate outcome of `batch_deploy_to_target`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTargetDeployOutcome {
    pub ok: bool,
    pub dry_run: bool,
    pub target_id: String,
    pub deployed: Vec<TargetDeployOutcome>,
    pub failed: Vec<BatchTargetDeployFailure>,
}

/// Authoritative effective deploy mode & non-waking reachability descriptor for
/// one registered deployment target (`CODEX-W8-W3-15`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDeployDescriptorDto {
    pub target_id: String,
    /// `"symlink"` | `"copy"`.
    pub effective_sync_mode: String,
    /// `"override"` | `"wsl_copy_only"` | `"hermes_default_copy"` | `"global_setting"`.
    pub mode_source: String,
    pub is_wsl: bool,
    /// `"online"` | `"offline"` | `"unknown"`.
    pub reachability: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reachability_reason: Option<String>,
}

fn error_kind_label(kind: &ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Database => "database",
        ErrorKind::Io => "io",
        ErrorKind::Network => "network",
        ErrorKind::Git => "git",
        ErrorKind::NotFound => "not_found",
        ErrorKind::InvalidInput | ErrorKind::SkillPinned => "invalid_input",
        ErrorKind::Cancelled => "cancelled",
        ErrorKind::Internal => "internal",
        ErrorKind::TargetConflict => "target_conflict",
        ErrorKind::Agent => "agent",
    }
}

fn can_use_base_store() -> bool {
    #[cfg(test)]
    {
        crate::core::central_repo::base_dir_override_active()
    }
    #[cfg(not(test))]
    {
        true
    }
}

/// Fail-closed preflight for a target root directory (`skills_dir` or
/// `disabled_dir`) before any containment probe or ordinary filesystem call
/// (`R2-05`).
///
/// Requires an established accessible directory or a validated missing tail
/// (for a root not yet created on disk, such as `~/.agents/skills`). Refuses
/// stopped WSL / offline roots, exhausted link budgets or symlink loops,
/// broken/non-directory ancestors, non-directory roots, and I/O errors.
fn ensure_target_root_preflight(path: &str) -> Result<(), AppError> {
    skill_identity::ensure_path_not_offline(path)
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;
    match skill_identity::resolve_path_non_waking(Path::new(path), true, true) {
        NonWakingPathStatus::Resolved { is_dir: true, .. }
        | NonWakingPathStatus::MissingTail { .. } => Ok(()),
        NonWakingPathStatus::Resolved { is_dir: false, .. } => Err(AppError::invalid_input(
            format!("Target root '{path}' is not a directory"),
        )),
        NonWakingPathStatus::UnavailableOffline { reason } => Err(AppError::invalid_input(reason)),
        NonWakingPathStatus::HopLimitOrLoop { .. } => Err(AppError::invalid_input(format!(
            "Target root '{path}' exceeds symlink traversal limit or contains a symlink loop"
        ))),
        NonWakingPathStatus::Broken { .. } => Err(AppError::invalid_input(format!(
            "Target root '{path}' traverses a broken link or non-directory ancestor"
        ))),
        NonWakingPathStatus::IoError(msg) => Err(AppError::io(format!(
            "Target root '{path}' could not be inspected: {msg}"
        ))),
    }
}

/// Strict fail-closed preflight for a `GlobalAgent` adapter's candidate
/// install-detection and `skills_dir` paths BEFORE selecting a candidate or
/// calling `is_installed()` (`R2-05`).
fn preflight_global_adapter_paths(
    adapter: &tool_adapters::ToolAdapter,
    check_detect_dirs: bool,
    check_skills_candidates: bool,
) -> Result<(), AppError> {
    if check_detect_dirs {
        for detect_path in adapter.detect_dir_candidates() {
            let raw = detect_path.to_string_lossy();
            ensure_target_root_preflight(&raw)?;
        }
    }
    if check_skills_candidates {
        for candidate in adapter.skills_dir_candidates() {
            let raw = candidate.to_string_lossy();
            ensure_target_root_preflight(&raw)?;
        }
    }
    Ok(())
}

/// Preflight every candidate directory for `target` and return its effective
/// `skills_dir` strictly from the captured [`tool_adapters::GlobalToolSettingsSnapshot`]
/// (`R2-05`, `R2-09`).
fn preflight_and_resolve_target_skills_dir(
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    target: &DeploymentTargetRecord,
    check_detect_dirs: bool,
) -> Result<String, AppError> {
    let uses_global_placeholder = target.kind == TargetKind::GlobalAgent
        && target.instance_key.is_none()
        && target.skills_dir.trim().starts_with("global://");

    if uses_global_placeholder {
        if let Some(adapter) = tool_settings.find_adapter(&target.agent_key) {
            preflight_global_adapter_paths(&adapter, check_detect_dirs, true)?;
            let effective = adapter.skills_dir().to_string_lossy().to_string();
            ensure_target_root_preflight(&effective)?;
            return Ok(effective);
        }
    } else if target.kind == TargetKind::GlobalAgent
        && target.instance_key.is_none()
        && check_detect_dirs
    {
        if let Some(adapter) = tool_settings.find_adapter(&target.agent_key) {
            preflight_global_adapter_paths(&adapter, true, false)?;
        }
    }

    ensure_target_root_preflight(&target.skills_dir)?;
    Ok(target.skills_dir.clone())
}

/// Fail-closed ancestor preflight for a concrete target slot path (`dest_path`
/// or `disabled_dest`) before containment checks (`R2-05`).
///
/// Walks every ancestor without following the leaf entry itself, so an existing
/// foreign/broken leaf symlink still reaches ownership classification while any
/// offline, over-budget, cyclic, or broken ancestor fails before containment.
fn ensure_target_entry_ancestors_preflight(path: &Path) -> Result<(), AppError> {
    let raw = path.to_string_lossy();
    skill_identity::ensure_path_not_offline(&raw)
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;
    match skill_identity::resolve_path_non_waking(path, false, true) {
        NonWakingPathStatus::Resolved { .. } | NonWakingPathStatus::MissingTail { .. } => Ok(()),
        NonWakingPathStatus::UnavailableOffline { reason } => Err(AppError::invalid_input(reason)),
        NonWakingPathStatus::HopLimitOrLoop { .. } => Err(AppError::invalid_input(format!(
            "Target path '{}' exceeds symlink traversal limit or contains a symlink loop",
            path.display()
        ))),
        NonWakingPathStatus::Broken { .. } => Err(AppError::invalid_input(format!(
            "Target path '{}' traverses a broken link or non-directory ancestor",
            path.display()
        ))),
        NonWakingPathStatus::IoError(msg) => Err(AppError::io(format!(
            "Target path '{}' could not be inspected: {msg}",
            path.display()
        ))),
    }
}

/// Non-waking replacement for `sync_engine::classify_target` (`R2-05`, `R2-AGY-2`).
///
/// Walks ancestors component-by-component first:
/// - If any ancestor points into a stopped WSL distro or offline root, refuses
///   with `InvalidInput` before issuing any OS syscall on it.
/// - If the leaf itself is a local symlink/junction pointing into a stopped WSL
///   distro or offline root (or a broken/over-budget chain), returns
///   `TargetState::ForeignLink` without calling `canonicalize()` or waking WSL.
fn classify_target_non_waking(
    path: &Path,
    source: Option<&Path>,
) -> Result<sync_engine::TargetState, AppError> {
    match skill_identity::resolve_path_non_waking(path, false, true) {
        NonWakingPathStatus::UnavailableOffline { reason } => Err(AppError::invalid_input(reason)),
        NonWakingPathStatus::MissingTail { .. } => Ok(sync_engine::TargetState::Absent),
        NonWakingPathStatus::Broken { .. } | NonWakingPathStatus::HopLimitOrLoop { .. } => {
            Err(AppError::io(format!(
                "Target path '{}' traverses a broken or cyclic ancestor link",
                path.display()
            )))
        }
        NonWakingPathStatus::IoError(msg) => Err(AppError::io(msg)),
        NonWakingPathStatus::Resolved {
            resolved_path,
            entry_kind,
            is_dir,
            ..
        } => {
            if matches!(
                entry_kind,
                sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction
            ) {
                match skill_identity::resolve_path_non_waking(&resolved_path, true, false) {
                    NonWakingPathStatus::Resolved {
                        resolved_path: target_resolved,
                        ..
                    } => {
                        let points_to_source = source.is_some_and(|src| {
                            skill_identity::same_physical_dir_root_non_waking(&target_resolved, src)
                        });
                        if points_to_source {
                            Ok(sync_engine::TargetState::LinkToSource)
                        } else {
                            Ok(sync_engine::TargetState::ForeignLink)
                        }
                    }
                    NonWakingPathStatus::UnavailableOffline { .. }
                    | NonWakingPathStatus::Broken { .. }
                    | NonWakingPathStatus::HopLimitOrLoop { .. }
                    | NonWakingPathStatus::MissingTail { .. }
                    | NonWakingPathStatus::IoError(_) => Ok(sync_engine::TargetState::ForeignLink),
                }
            } else if is_dir {
                Ok(sync_engine::TargetState::RealDir)
            } else {
                Ok(sync_engine::TargetState::RealFile)
            }
        }
    }
}

fn attach_rollback_notes(mut err: AppError, notes: Vec<String>) -> AppError {
    if !notes.is_empty() {
        err.message = format!("{} (rollback: {})", err.message, notes.join("; "));
    }
    err
}

/// Atomic SQLite read snapshot of the primary target, every registered target's
/// `(DeploymentTargetRecord, target_mutation_epoch)`, and global `ToolAdapter`
/// settings captured at locked reload (or dry-run entry) and reused throughout
/// planning and CAS fence construction (`R2-09`).
#[derive(Debug, Clone)]
struct TargetPlanningSnapshot {
    target: DeploymentTargetRecord,
    is_unseeded_shared: bool,
    observed_epoch: u64,
    all_targets_with_epochs: Vec<(DeploymentTargetRecord, u64)>,
    tool_settings: tool_adapters::GlobalToolSettingsSnapshot,
}

impl TargetPlanningSnapshot {
    fn all_targets(&self) -> Vec<DeploymentTargetRecord> {
        self.all_targets_with_epochs
            .iter()
            .map(|(rec, _)| rec.clone())
            .collect()
    }
}

/// Snapshot of the `settings`-backed adapter configuration governing a primary
/// `GlobalAgent` target's effective root and enabled state (`R2-09`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct GlobalAdapterFence {
    agent_key: String,
    uses_global_placeholder: bool,
    adapter_present: bool,
    is_custom: bool,
    override_skills_dir: Option<String>,
    custom_tool_def: Option<tool_adapters::CustomToolDef>,
    effective_skills_dir: String,
    tool_disabled: bool,
}

impl GlobalAdapterFence {
    fn from_snapshot(
        tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
        target: &DeploymentTargetRecord,
    ) -> Option<Self> {
        if target.kind != TargetKind::GlobalAgent || target.instance_key.is_some() {
            return None;
        }
        let adapter = tool_settings.find_adapter(&target.agent_key);
        let uses_global_placeholder = target.skills_dir.trim().starts_with("global://");
        let effective_skills_dir = effective_target_skills_dir_from_settings(tool_settings, target);
        Some(Self {
            agent_key: target.agent_key.clone(),
            uses_global_placeholder,
            adapter_present: adapter.is_some(),
            is_custom: adapter.as_ref().is_some_and(|a| a.is_custom),
            override_skills_dir: adapter.and_then(|a| a.override_skills_dir),
            custom_tool_def: tool_settings.custom_tool_def(&target.agent_key).cloned(),
            effective_skills_dir,
            tool_disabled: tool_settings.is_tool_disabled(&target.agent_key),
        })
    }
}

/// Snapshot of a target's configuration, `target_mutation_epoch`, and any
/// `GlobalAgent` adapter settings captured atomically with the target records
/// used to build the plan and verified via CAS before disk mutation and inside
/// `in_write_transaction` (`R2-09`).
#[derive(Debug, Clone)]
struct PlannedTargetFence {
    target_id: String,
    was_unseeded_shared: bool,
    require_enabled: bool,
    skills_dir: String,
    disabled_dir: Option<String>,
    observed_epoch: u64,
    global_adapter: Option<GlobalAdapterFence>,
}

fn build_target_fences_from_snapshot(
    snapshot: &TargetPlanningSnapshot,
    require_primary_enabled: bool,
    extra_target_ids: &[String],
) -> Result<Vec<PlannedTargetFence>, AppError> {
    let mut ids: BTreeSet<&str> = BTreeSet::new();
    ids.insert(snapshot.target.id.as_str());
    for id in extra_target_ids {
        ids.insert(id.as_str());
    }

    let by_id: HashMap<&str, (&DeploymentTargetRecord, u64)> = snapshot
        .all_targets_with_epochs
        .iter()
        .map(|(rec, epoch)| (rec.id.as_str(), (rec, *epoch)))
        .collect();

    let mut fences = Vec::with_capacity(ids.len());
    for id in ids {
        if id == snapshot.target.id {
            fences.push(PlannedTargetFence {
                target_id: snapshot.target.id.clone(),
                was_unseeded_shared: snapshot.is_unseeded_shared,
                require_enabled: !snapshot.is_unseeded_shared && require_primary_enabled,
                skills_dir: snapshot.target.skills_dir.clone(),
                disabled_dir: snapshot.target.disabled_dir.clone(),
                observed_epoch: snapshot.observed_epoch,
                global_adapter: GlobalAdapterFence::from_snapshot(
                    &snapshot.tool_settings,
                    &snapshot.target,
                ),
            });
            continue;
        }

        let Some((rec, epoch)) = by_id.get(id) else {
            return Err(AppError::target_conflict(
                format!("Deployment target '{id}' changed concurrently after snapshot; retry"),
                vec![TargetConflictDetail {
                    path: snapshot.target.skills_dir.clone(),
                    reason: format!("target '{id}' was absent from the locked planning snapshot"),
                }],
            ));
        };
        fences.push(PlannedTargetFence {
            target_id: rec.id.clone(),
            was_unseeded_shared: false,
            require_enabled: false,
            skills_dir: rec.skills_dir.clone(),
            disabled_dir: rec.disabled_dir.clone(),
            observed_epoch: *epoch,
            global_adapter: GlobalAdapterFence::from_snapshot(&snapshot.tool_settings, rec),
        });
    }
    Ok(fences)
}

fn verify_target_fences_read_only(
    store: &SkillStore,
    fences: &[PlannedTargetFence],
) -> Result<Option<String>, AppError> {
    match store
        .in_read_transaction(|conn| verify_target_fences_in_conn(conn, fences))
        .map_err(AppError::db)?
    {
        Ok(()) => Ok(None),
        Err(msg) => Ok(Some(msg)),
    }
}

fn verify_target_fences_in_conn(
    conn: &rusqlite::Connection,
    fences: &[PlannedTargetFence],
) -> rusqlite::Result<Result<(), String>> {
    let current_tool_settings = if fences.iter().any(|f| f.global_adapter.is_some()) {
        Some(tool_adapters::GlobalToolSettingsSnapshot::read_in_conn(conn)?)
    } else {
        None
    };

    for fence in fences {
        let current = target_registry::get_deployment_target_in_conn(conn, &fence.target_id)?;
        let current_epoch =
            target_registry::read_target_mutation_epoch_in_conn(conn, &fence.target_id)?;
        if current_epoch != fence.observed_epoch {
            return Ok(Err(format!(
                "Target '{}' settings changed concurrently (mutation epoch {} != planned {}); retry",
                fence.target_id, current_epoch, fence.observed_epoch
            )));
        }
        if fence.was_unseeded_shared {
            if current.is_some() {
                return Ok(Err(format!(
                    "Target '{}' was created concurrently after planning; retry",
                    fence.target_id
                )));
            }
            continue;
        }
        let Some(cur) = current else {
            return Ok(Err(format!(
                "Target '{}' was removed concurrently after planning; retry",
                fence.target_id
            )));
        };
        if cur.skills_dir != fence.skills_dir || cur.disabled_dir != fence.disabled_dir {
            return Ok(Err(format!(
                "Target '{}' root directory changed concurrently after planning; retry",
                fence.target_id
            )));
        }
        if fence.require_enabled && !cur.enabled {
            return Ok(Err(format!(
                "Target '{}' was disabled concurrently after planning; retry",
                fence.target_id
            )));
        }

        if let (Some(expected_global), Some(tool_settings)) =
            (&fence.global_adapter, &current_tool_settings)
        {
            let current_adapter = tool_settings.find_adapter(&expected_global.agent_key);
            let current_adapter_present = current_adapter.is_some();
            let current_is_custom = current_adapter.as_ref().is_some_and(|a| a.is_custom);
            let current_override = current_adapter.and_then(|a| a.override_skills_dir);
            let current_custom_def = tool_settings.custom_tool_def(&expected_global.agent_key);
            let current_tool_disabled = tool_settings.is_tool_disabled(&expected_global.agent_key);

            if current_adapter_present != expected_global.adapter_present
                || current_is_custom != expected_global.is_custom
                || current_override != expected_global.override_skills_dir
                || current_custom_def != expected_global.custom_tool_def.as_ref()
            {
                return Ok(Err(format!(
                    "Target '{}' global adapter configuration changed concurrently after planning; retry",
                    fence.target_id
                )));
            }
            if current_tool_disabled != expected_global.tool_disabled {
                return Ok(Err(format!(
                    "Target '{}' global tool enabled status changed concurrently after planning; retry",
                    fence.target_id
                )));
            }
            if expected_global.uses_global_placeholder {
                if let Some(ref cur_override) = current_override {
                    if cur_override != &expected_global.effective_skills_dir {
                        return Ok(Err(format!(
                            "Target '{}' effective global root changed concurrently after planning; retry",
                            fence.target_id
                        )));
                    }
                }
            }
        }
    }
    Ok(Ok(()))
}

fn conflict_single(path: &Path, reason: impl Into<String>, message: impl Into<String>) -> AppError {
    AppError::target_conflict(
        message,
        vec![TargetConflictDetail {
            path: path.to_string_lossy().to_string(),
            reason: reason.into(),
        }],
    )
}

fn conflict_single_discardable_copy_edits(
    path: &Path,
    reason: impl Into<String>,
    message: impl Into<String>,
) -> AppError {
    AppError::discardable_copy_edit_conflict(
        message,
        vec![TargetConflictDetail {
            path: path.to_string_lossy().to_string(),
            reason: reason.into(),
        }],
    )
}

fn parse_explicit_mode(raw: &str) -> Result<sync_engine::SyncMode, AppError> {
    match raw.trim() {
        "copy" => Ok(sync_engine::SyncMode::Copy),
        "symlink" => Ok(sync_engine::SyncMode::Symlink),
        other => Err(AppError::invalid_input(format!(
            "Invalid deploy mode '{other}' (expected 'copy' or 'symlink')"
        ))),
    }
}

/// Validate explicit deploy mode overrides lexically before any OS filesystem
/// probe (`ensure_target_root_preflight`), after enforcing lexical offline /
/// stopped-WSL guards.
///
/// On Windows runners without a running WSL2 UNC redirector (such as GitHub
/// `windows-latest`), probing `\\wsl.localhost\<distro>\...` via
/// `symlink_metadata` fails with `ERROR_BAD_NETPATH` (`ErrorKind::Io`) before
/// `resolve_target_sync_mode` can reject invalid modes or `"symlink"` on a WSL
/// UNC target with `ErrorKind::InvalidInput`.
fn preflight_mode_override_lexically(
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    target: &DeploymentTargetRecord,
    opts: &TargetDeployOptions,
) -> Result<(), AppError> {
    let uses_global_placeholder = target.kind == TargetKind::GlobalAgent
        && target.instance_key.is_none()
        && target.skills_dir.trim().starts_with("global://");

    let lexical_skills_dir: Option<String> = if uses_global_placeholder {
        tool_settings
            .find_adapter(&target.agent_key)
            .and_then(|adapter| adapter.override_skills_dir.clone())
    } else {
        Some(target.skills_dir.clone())
    };

    if let Some(ref raw_dir) = lexical_skills_dir {
        skill_identity::ensure_path_not_offline(raw_dir)
            .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;
    }

    let Some(raw_mode) = opts.mode_override.as_deref() else {
        return Ok(());
    };
    let explicit_override = parse_explicit_mode(raw_mode)?;
    if explicit_override == sync_engine::SyncMode::Symlink
        && lexical_skills_dir
            .as_deref()
            .is_some_and(target_registry::is_wsl_unc_path)
    {
        return Err(AppError::invalid_input(
            "WSL UNC targets cannot use Windows directory symlinks into the central library",
        ));
    }
    Ok(())
}

fn anyhow_to_rusqlite(err: anyhow::Error) -> rusqlite::Error {
    match err.downcast::<rusqlite::Error>() {
        Ok(sql_err) => sql_err,
        Err(other) => {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(other.to_string())))
        }
    }
}

/// Look up `target_id` and every registered target with its
/// `target_mutation_epoch` in one consistent SQLite read snapshot, falling back
/// to an in-memory preview for `shared:user_agents` so dry-run, validation, and
/// refused live deploys never mutate SQLite (`AGY-W8-W1-8`, `R2-09`).
fn resolve_deploy_target_snapshot(
    store: &SkillStore,
    target_id: &str,
) -> Result<TargetPlanningSnapshot, AppError> {
    let raw = store
        .snapshot_deployment_targets_with_epochs(target_id)
        .map_err(AppError::db)?;

    if let Some((target, observed_epoch)) = raw.primary {
        return Ok(TargetPlanningSnapshot {
            target,
            is_unseeded_shared: false,
            observed_epoch,
            all_targets_with_epochs: raw.all_targets_with_epochs,
            tool_settings: raw.tool_settings,
        });
    }

    if target_id == target_registry::SHARED_USER_AGENTS_TARGET_ID {
        let preview = target_registry::preview_shared_user_agents_target()
            .map_err(|e| AppError::io(format!("{e:#}")))?;
        return Ok(TargetPlanningSnapshot {
            target: preview,
            is_unseeded_shared: true,
            observed_epoch: raw.primary_epoch,
            all_targets_with_epochs: raw.all_targets_with_epochs,
            tool_settings: raw.tool_settings,
        });
    }

    Err(AppError::not_found(format!(
        "Deployment target not found: {target_id}"
    )))
}

fn effective_target_skills_dir_from_settings(
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    target: &DeploymentTargetRecord,
) -> String {
    skill_identity::effective_target_skills_dir_from_settings(tool_settings, target)
}

/// Collect `target.id` plus every registered target sharing the same physical
/// `skills_dir` or `disabled_dir` root so `TargetMutationLock::acquire_many`
/// serializes all physical readers under `RepoLock -> sorted TargetLockLease`
/// (`AGY-W8-W1-1`, `CODEX-W8-W1-3`, `CODEX-W8-W1-6`, `R2-07`).
fn collect_sharing_target_ids(
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    target: &DeploymentTargetRecord,
    all_targets: &[(DeploymentTargetRecord, u64)],
) -> Vec<String> {
    let active_dir = effective_target_skills_dir_from_settings(tool_settings, target);
    let mut target_root_paths: Vec<PathBuf> = Vec::new();
    if !active_dir.trim().is_empty() {
        target_root_paths.push(PathBuf::from(&active_dir));
    }
    if let Some(ref disabled_dir) = target.disabled_dir {
        if !disabled_dir.trim().is_empty() {
            target_root_paths.push(PathBuf::from(disabled_dir));
        }
    }

    let mut ids = vec![target.id.clone()];
    for (other, _) in all_targets {
        if other.id == target.id {
            continue;
        }
        let other_active = effective_target_skills_dir_from_settings(tool_settings, other);
        let shares_active = !other_active.trim().is_empty()
            && target_root_paths.iter().any(|root| {
                skill_identity::same_physical_dir_root_non_waking(Path::new(&other_active), root)
            });
        let shares_disabled = other.disabled_dir.as_deref().is_some_and(|d| {
            !d.trim().is_empty()
                && target_root_paths.iter().any(|root| {
                    skill_identity::same_physical_dir_root_non_waking(Path::new(d), root)
                })
        });
        if shares_active || shares_disabled {
            ids.push(other.id.clone());
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

#[cfg(test)]
std::thread_local! {
    static TEST_BEFORE_LOCK_ACQUIRE_HOOK: std::cell::RefCell<
        Option<Box<dyn FnMut(usize, &[String])>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct BeforeLockAcquireHookGuard {
    prev: Option<Box<dyn FnMut(usize, &[String])>>,
}

#[cfg(test)]
impl BeforeLockAcquireHookGuard {
    fn set<F: FnMut(usize, &[String]) + 'static>(f: F) -> Self {
        let prev = TEST_BEFORE_LOCK_ACQUIRE_HOOK
            .with(|slot| std::mem::replace(&mut *slot.borrow_mut(), Some(Box::new(f))));
        Self { prev }
    }
}

#[cfg(test)]
impl Drop for BeforeLockAcquireHookGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        TEST_BEFORE_LOCK_ACQUIRE_HOOK.with(|slot| *slot.borrow_mut() = prev);
    }
}

/// Acquire `TargetMutationLock` (`RepoLock` -> sorted `TargetLockLease`s across
/// all physical-root-sharing targets) and reload an atomic target + epoch
/// snapshot and `skill` strictly INSIDE the lock boundary (`CODEX-W8-W1-6`,
/// `R2-09`, `CODEX-SMD1J-1`).
fn acquire_target_lock_and_reload(
    store: &SkillStore,
    target_id: &str,
    skill_id: &str,
    reason: &str,
) -> Result<(TargetMutationLock, TargetPlanningSnapshot, SkillRecord), AppError> {
    let held_repo_lock_before = crate::core::repo_lock::RepoLock::is_held_by_current_thread();

    for attempt in 0..MAX_LOCK_RELOAD_ATTEMPTS {
        let preview_snapshot = resolve_deploy_target_snapshot(store, target_id)?;
        let _preview_skills_dir = preflight_and_resolve_target_skills_dir(
            &preview_snapshot.tool_settings,
            &preview_snapshot.target,
            true,
        )?;
        if let Some(ref disabled_dir) = preview_snapshot.target.disabled_dir {
            if !disabled_dir.trim().is_empty() {
                ensure_target_root_preflight(disabled_dir)?;
            }
        }

        let lock_ids = collect_sharing_target_ids(
            &preview_snapshot.tool_settings,
            &preview_snapshot.target,
            &preview_snapshot.all_targets_with_epochs,
        );
        #[cfg(test)]
        TEST_BEFORE_LOCK_ACQUIRE_HOOK.with(|slot| {
            if let Some(ref mut hook) = *slot.borrow_mut() {
                hook(attempt, &lock_ids);
            }
        });
        let lock = TargetMutationLock::acquire_many(lock_ids.clone(), reason)
            .map_err(|e| AppError::io(format!("{e:#}")))?;

        // Discard any pre-lock or pre-retry physical-path observations before
        // post-lock sharing verification (`CODEX-SMD1J-1`). When the caller
        // already held `RepoLock` continuously across a locked batch and this
        // is attempt 0, the existing post-lock cache remains valid.
        if !held_repo_lock_before || attempt > 0 {
            skill_identity::clear_active_physical_path_cache();
        }

        let reloaded_snapshot = resolve_deploy_target_snapshot(store, target_id)?;
        let _reloaded_skills_dir = preflight_and_resolve_target_skills_dir(
            &reloaded_snapshot.tool_settings,
            &reloaded_snapshot.target,
            true,
        )?;
        if let Some(ref disabled_dir) = reloaded_snapshot.target.disabled_dir {
            if !disabled_dir.trim().is_empty() {
                ensure_target_root_preflight(disabled_dir)?;
            }
        }

        let reloaded_lock_ids = collect_sharing_target_ids(
            &reloaded_snapshot.tool_settings,
            &reloaded_snapshot.target,
            &reloaded_snapshot.all_targets_with_epochs,
        );
        let held: HashSet<&str> = lock_ids.iter().map(String::as_str).collect();
        if reloaded_lock_ids.iter().all(|id| held.contains(id.as_str())) {
            let skill = store
                .get_skill_by_id(skill_id)
                .map_err(AppError::db)?
                .ok_or_else(|| AppError::not_found(format!("Skill not found: {skill_id}")))?;
            return Ok((lock, reloaded_snapshot, skill));
        }
        // Target root changed while waiting on the lock; drop and re-acquire with the updated set.
        drop(lock);
        skill_identity::clear_active_physical_path_cache();
    }

    Err(AppError::io(format!(
        "Target '{target_id}' changed concurrently too many times while acquiring mutation lock; retry"
    )))
}

/// A slot whose removal passed dry-run preflight, passed into batch dry-run
/// deploy planning so simultaneous exclude-and-replace plans match live
/// execution (`AGY-W9-W1-5`, `CODEX-W9-W1-7`).
///
/// Separates DB-row release (`deployment_id`) from physical disk removal
/// (`physical_removed`):
/// - Always skips `deployment_id` in DB slot/ownership checks (so an excluded
///   stale row whose directory is already absent on disk does not block a
///   replacement).
/// - Treats on-disk occupancy and frontmatter collisions at `target_path` as
///   vacated ONLY when `physical_removed == true` (so a genuine surviving
///   sibling reader keeping the directory on disk is still respected).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedSlotRelease {
    pub deployment_id: String,
    pub target_path: String,
    pub physical_removed: bool,
}

/// Deploy a managed library skill to any registered `deployment_targets.id`.
pub fn deploy_skill_to_target(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    opts: TargetDeployOptions,
) -> Result<TargetDeployOutcome, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        deploy_skill_to_target_with_projected(store, skill_id, target_id, opts, &[], &[])
    })
}

fn deploy_skill_to_target_with_projected(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    opts: TargetDeployOptions,
    projected_additions: &[ProjectedBatchEntry],
    projected_releases: &[ProjectedSlotRelease],
) -> Result<TargetDeployOutcome, AppError> {
    if opts.dry_run {
        return skill_identity::with_physical_path_cache(|| {
            let snapshot = resolve_deploy_target_snapshot(store, target_id)?;
            let skill = store
                .get_skill_by_id(skill_id)
                .map_err(AppError::db)?
                .ok_or_else(|| AppError::not_found(format!("Skill not found: {skill_id}")))?;
            let plan = plan_target_deploy_with_releases(
                store,
                &skill,
                &snapshot,
                &opts,
                projected_additions,
                projected_releases,
            )?;
            Ok(TargetDeployOutcome {
                ok: true,
                dry_run: true,
                changed: !plan.already_current,
                skill_id: skill.id,
                skill_name: skill.name,
                target_id: snapshot.target.id,
                target_display_name: snapshot.target.display_name,
                target_kind: snapshot.target.kind,
                deployment_id: plan.owned_dep.as_ref().map(|d| d.id.clone()),
                relative_path: plan.relative_path,
                target_path: plan.dest_path.to_string_lossy().to_string(),
                mode: plan.desired_mode.as_str().to_string(),
                deployed_tree_oid: plan
                    .owned_dep
                    .as_ref()
                    .and_then(|d| d.deployed_tree_oid.clone()),
                identity_warnings: plan.identity_warnings,
            })
        });
    }

    if !opts.dry_run {
        let precheck_snapshot = resolve_deploy_target_snapshot(store, target_id)?;
        if precheck_snapshot.target.enabled {
            preflight_mode_override_lexically(
                &precheck_snapshot.tool_settings,
                &precheck_snapshot.target,
                &opts,
            )?;
        }
    }

    let held_repo_lock_before = crate::core::repo_lock::RepoLock::is_held_by_current_thread();
    let (_lock, snapshot, skill) =
        acquire_target_lock_and_reload(store, target_id, skill_id, "deploy skill to target")?;

    let run_locked = || {
        let plan = plan_target_deploy(store, &skill, &snapshot, &opts, projected_additions)?;
        execute_deploy_plan(
            store,
            &skill,
            &snapshot.target,
            snapshot.is_unseeded_shared,
            &opts,
            plan,
        )
    };
    if held_repo_lock_before {
        skill_identity::with_physical_path_cache(run_locked)
    } else {
        skill_identity::with_fresh_physical_path_cache(run_locked)
    }
}

/// Undeploy a managed library skill from any registered `deployment_targets.id`.
pub fn undeploy_skill_from_target(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    opts: TargetUndeployOptions,
) -> Result<TargetUndeployOutcome, AppError> {
    undeploy_skill_from_target_filtered(store, skill_id, target_id, None, opts)
}

/// Undeploy ONLY the specified `deployment_ids` for `(skill_id, target_id)`
/// without touching disabled siblings (`enabled == 0`), foreign slots, or
/// unrequested placements (`CODEX-W9-W1-4`).
pub fn undeploy_deployments_from_target(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    deployment_ids: &[String],
    opts: TargetUndeployOptions,
) -> Result<TargetUndeployOutcome, AppError> {
    undeploy_skill_from_target_filtered(store, skill_id, target_id, Some(deployment_ids), opts)
}

/// Run a multi-skill unified-target undeploy batch inside a pass-scoped
/// physical-path cache: read-only shared cache for `dry_run`, or a continuous
/// `RepoLock` + fresh post-lock cache for live execution (`CODEX-SMD1J-1`,
/// `CODEX-SMD1J-4`).
///
/// Mirrors [`batch_deploy_to_target_with_projected_releases`]: per-skill
/// `TargetMutationLock` acquisitions still execute inside `f` (re-entering
/// `RepoLock` and clearing the cache on any lock-expansion retry), and both
/// the cache and `RepoLock` drop as soon as `f` returns.
pub fn with_target_undeploy_batch_scope<T>(
    dry_run: bool,
    operation: &str,
    f: impl FnOnce() -> T,
) -> Result<T, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if dry_run {
            return Ok(skill_identity::with_physical_path_cache(f));
        }
        let held_repo_lock_before = crate::core::repo_lock::RepoLock::is_held_by_current_thread();
        let _repo_lock = crate::core::repo_lock::RepoLock::acquire_foreground(operation)
            .map_err(|err| AppError::io(format!("{err:#}")))?;
        if held_repo_lock_before {
            Ok(skill_identity::with_physical_path_cache(f))
        } else {
            Ok(skill_identity::with_fresh_physical_path_cache(f))
        }
    })
}

fn undeploy_skill_from_target_filtered(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    only_deployment_ids: Option<&[String]>,
    opts: TargetUndeployOptions,
) -> Result<TargetUndeployOutcome, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        undeploy_skill_from_target_filtered_in_pass(
            store,
            skill_id,
            target_id,
            only_deployment_ids,
            opts,
        )
    })
}

fn undeploy_skill_from_target_filtered_in_pass(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    only_deployment_ids: Option<&[String]>,
    opts: TargetUndeployOptions,
) -> Result<TargetUndeployOutcome, AppError> {
    if opts.dry_run {
        return skill_identity::with_physical_path_cache(|| {
            let snapshot = resolve_deploy_target_snapshot(store, target_id)?;
            let skill = store
                .get_skill_by_id(skill_id)
                .map_err(AppError::db)?
                .ok_or_else(|| AppError::not_found(format!("Skill not found: {skill_id}")))?;
            let _skills_dir = preflight_and_resolve_target_skills_dir(
                &snapshot.tool_settings,
                &snapshot.target,
                true,
            )?;
            if only_deployment_ids.is_none() {
                if let Some(ref disabled_dir) = snapshot.target.disabled_dir {
                    if !disabled_dir.trim().is_empty() {
                        ensure_target_root_preflight(disabled_dir)?;
                    }
                }
            }

            let Some(plan) =
                plan_target_undeploy_filtered(store, &skill, &snapshot, only_deployment_ids, &opts)?
            else {
                return Ok(noop_undeploy_outcome(&skill, &snapshot.target, true));
            };
            let first = &plan.items[0];
            let any_disk = plan.items.iter().any(|item| {
                !item.has_surviving_reader && item.disk_state != sync_engine::TargetState::Absent
            });
            Ok(TargetUndeployOutcome {
                ok: true,
                dry_run: true,
                changed: true,
                removed_from_disk: any_disk,
                removed_db_record: true,
                skill_id: skill.id,
                skill_name: skill.name,
                target_id: snapshot.target.id,
                target_display_name: snapshot.target.display_name,
                target_kind: snapshot.target.kind,
                deployment_id: Some(first.dep_id.clone()),
                relative_path: Some(first.relative_path.clone()),
                target_path: Some(first.dest_path.to_string_lossy().to_string()),
            })
        });
    }

    let held_repo_lock_before = crate::core::repo_lock::RepoLock::is_held_by_current_thread();
    let (_lock, snapshot, skill) =
        acquire_target_lock_and_reload(store, target_id, skill_id, "undeploy skill from target")?;

    let run_locked = || {
        let Some(plan) =
            plan_target_undeploy_filtered(store, &skill, &snapshot, only_deployment_ids, &opts)?
        else {
            return Ok(noop_undeploy_outcome(&skill, &snapshot.target, false));
        };

        execute_undeploy_plan(store, &skill, &snapshot.target, plan)
    };
    if held_repo_lock_before {
        skill_identity::with_physical_path_cache(run_locked)
    } else {
        skill_identity::with_fresh_physical_path_cache(run_locked)
    }
}

/// Deploy multiple skills sequentially into one `deployment_targets.id`,
/// preserving per-skill atomicity and returning all successes and failures.
///
/// In `dry_run` mode, tracks projected successful additions in memory so later
/// batch members see earlier members' slot occupancy and frontmatter `name:`
/// collisions identically to live execution (`CODEX-W8-W1-13`).
pub fn batch_deploy_to_target(
    store: &SkillStore,
    skill_ids: &[String],
    target_id: &str,
    opts: TargetDeployOptions,
) -> Result<BatchTargetDeployOutcome, AppError> {
    batch_deploy_to_target_with_projected_releases(store, skill_ids, target_id, opts, &[])
}

/// Variant of [`batch_deploy_to_target`] accepting `projected_releases` (slots
/// whose Phase 1 dry-run removal confirmed `removed_from_disk == true`) so
/// dry-run reconcile and impact preview match live undeploy-before-deploy
/// execution (`AGY-W9-W1-5`, `CODEX-W9-W1-7`).
pub fn batch_deploy_to_target_with_projected_releases(
    store: &SkillStore,
    skill_ids: &[String],
    target_id: &str,
    opts: TargetDeployOptions,
    projected_releases: &[ProjectedSlotRelease],
) -> Result<BatchTargetDeployOutcome, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if opts.dry_run {
            return skill_identity::with_physical_path_cache(|| {
                batch_deploy_to_target_with_projected_releases_in_pass(
                    store,
                    skill_ids,
                    target_id,
                    opts,
                    projected_releases,
                )
            });
        }
        let held_repo_lock_before = crate::core::repo_lock::RepoLock::is_held_by_current_thread();
        let _repo_lock =
            crate::core::repo_lock::RepoLock::acquire_foreground("batch deploy to target")
                .map_err(|err| AppError::io(format!("{err:#}")))?;
        let run_locked = || {
            batch_deploy_to_target_with_projected_releases_in_pass(
                store,
                skill_ids,
                target_id,
                opts,
                projected_releases,
            )
        };
        if held_repo_lock_before {
            skill_identity::with_physical_path_cache(run_locked)
        } else {
            skill_identity::with_fresh_physical_path_cache(run_locked)
        }
    })
}

fn batch_deploy_to_target_with_projected_releases_in_pass(
    store: &SkillStore,
    skill_ids: &[String],
    target_id: &str,
    opts: TargetDeployOptions,
    projected_releases: &[ProjectedSlotRelease],
) -> Result<BatchTargetDeployOutcome, AppError> {
    let snapshot = resolve_deploy_target_snapshot(store, target_id)?;
    if snapshot.target.enabled {
        preflight_mode_override_lexically(&snapshot.tool_settings, &snapshot.target, &opts)?;
    }
    let _skills_dir = preflight_and_resolve_target_skills_dir(
        &snapshot.tool_settings,
        &snapshot.target,
        true,
    )?;
    let target = snapshot.target;

    let mut seen = HashSet::new();
    let mut deployed = Vec::new();
    let mut failed = Vec::new();
    let mut projected: Vec<ProjectedBatchEntry> = Vec::new();

    for skill_id in skill_ids {
        if !seen.insert(skill_id.as_str()) {
            continue;
        }
        let batch_slice = if opts.dry_run {
            projected.as_slice()
        } else {
            &[]
        };
        let release_slice = if opts.dry_run {
            projected_releases
        } else {
            &[]
        };
        match deploy_skill_to_target_with_projected(
            store,
            skill_id,
            target_id,
            opts.clone(),
            batch_slice,
            release_slice,
        ) {
            Ok(outcome) => {
                if opts.dry_run {
                    if let Ok(Some(skill)) = store.get_skill_by_id(skill_id) {
                        let slug =
                            skill_identity::folder_slug_from_path(&skill.central_path, &skill.name);
                        let fallback = if slug.is_empty() {
                            skill.name.as_str()
                        } else {
                            slug.as_str()
                        };
                        let (fm_name, _) = skill_identity::resolve_dir_frontmatter_name(
                            Path::new(&skill.central_path),
                            fallback,
                        );
                        let norm_key = skill_identity::normalize_identity_key(&fm_name);
                        if !norm_key.is_empty() {
                            projected.push(ProjectedBatchEntry {
                                skill_id: skill.id,
                                frontmatter_name: fm_name,
                                normalized_key: norm_key,
                                relative_path: outcome.relative_path.clone(),
                                target_path: outcome.target_path.clone(),
                            });
                        }
                    }
                }
                deployed.push(outcome);
            }
            Err(err) => failed.push(BatchTargetDeployFailure {
                skill_id: skill_id.clone(),
                error_kind: error_kind_label(&err.kind).to_string(),
                message: err.message,
            }),
        }
    }

    Ok(BatchTargetDeployOutcome {
        ok: failed.is_empty(),
        dry_run: opts.dry_run,
        target_id: target.id,
        deployed,
        failed,
    })
}

/// Compute effective sync mode, mode source, and strictly non-waking
/// reachability for every registered `deployment_targets` row (`CODEX-W8-W3-15`).
pub fn list_target_deploy_descriptors(
    store: &SkillStore,
) -> Result<Vec<TargetDeployDescriptorDto>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| list_target_deploy_descriptors_in_pass(store))
}

fn list_target_deploy_descriptors_in_pass(
    store: &SkillStore,
) -> Result<Vec<TargetDeployDescriptorDto>, AppError> {
    let targets = store.list_deployment_targets().map_err(AppError::db)?;
    let tool_settings = store
        .in_read_transaction(tool_adapters::GlobalToolSettingsSnapshot::read_in_conn)
        .map_err(AppError::db)?;
    let configured_mode = store.get_setting("sync_mode").map_err(AppError::db)?;

    let mut out = Vec::with_capacity(targets.len());
    for target in &targets {
        let effective_skills_dir =
            effective_target_skills_dir_from_settings(&tool_settings, target);
        let is_wsl = target_registry::is_wsl_unc_path(&effective_skills_dir);
        let symlink_unsupported = safety::unsupported_symlink_target_reason(store, target);

        let (effective_sync_mode, mode_source) = if is_wsl {
            ("copy", "wsl_copy_only")
        } else if symlink_unsupported.is_some() {
            ("copy", "override")
        } else if target.kind == TargetKind::GlobalAgent {
            let mode =
                sync_engine::sync_mode_for_tool(&target.agent_key, configured_mode.as_deref());
            (mode.as_str(), "global_setting")
        } else if let Some(raw_override) = target
            .sync_mode_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mode = parse_explicit_mode(raw_override).unwrap_or(sync_engine::SyncMode::Copy);
            (mode.as_str(), "override")
        } else if target.agent_key == "hermes" && target.kind == TargetKind::AgentInstance {
            ("copy", "hermes_default_copy")
        } else {
            let mode = sync_engine::configured_sync_mode(configured_mode.as_deref());
            (mode.as_str(), "global_setting")
        };

        let (reachability, reachability_reason) = if effective_skills_dir.trim().is_empty() {
            (
                "offline".to_string(),
                Some("Target skills directory is empty".to_string()),
            )
        } else if is_wsl {
            let distro = target_registry::wsl_distro_from_unc_path(&effective_skills_dir)
                .unwrap_or_else(|| "wsl".to_string());
            let running_status = hermes_profiles::probe_running_wsl_distros();
            match running_status {
                hermes_profiles::WslRunningProbeResult::TimedOut(timeout) => (
                    "unknown".to_string(),
                    Some(format!(
                        "WSL status probe timed out after {}ms",
                        timeout.as_millis()
                    )),
                ),
                hermes_profiles::WslRunningProbeResult::Unavailable(_) => (
                    "unknown".to_string(),
                    Some("Could not query running WSL distributions".to_string()),
                ),
                hermes_profiles::WslRunningProbeResult::Confirmed(running)
                    if !running
                        .iter()
                        .any(|item| item.eq_ignore_ascii_case(&distro)) =>
                {
                    (
                        "offline".to_string(),
                        Some(format!("WSL distribution '{distro}' is stopped")),
                    )
                }
                hermes_profiles::WslRunningProbeResult::Confirmed(_) => {
                    if let Some(reason) =
                        skill_identity::is_offline_or_stopped_wsl_path(&effective_skills_dir)
                    {
                        ("offline".to_string(), Some(reason))
                    } else {
                        match skill_identity::resolve_path_non_waking(
                            Path::new(&effective_skills_dir),
                            true,
                            false,
                        ) {
                            NonWakingPathStatus::Resolved { is_dir: true, .. }
                            | NonWakingPathStatus::MissingTail { .. } => {
                                ("online".to_string(), None)
                            }
                            NonWakingPathStatus::UnavailableOffline { reason } => {
                                ("offline".to_string(), Some(reason))
                            }
                            NonWakingPathStatus::Resolved { is_dir: false, .. } => (
                                "offline".to_string(),
                                Some("Target skills path is not a directory".to_string()),
                            ),
                            NonWakingPathStatus::Broken { .. } => (
                                "offline".to_string(),
                                Some("Target skills path is a broken symlink".to_string()),
                            ),
                            NonWakingPathStatus::HopLimitOrLoop { .. } => (
                                "offline".to_string(),
                                Some("Target skills path exceeded symlink hop limit".to_string()),
                            ),
                            NonWakingPathStatus::IoError(msg) => ("offline".to_string(), Some(msg)),
                        }
                    }
                }
            }
        } else if let Some(reason) =
            skill_identity::is_offline_or_stopped_wsl_path(&effective_skills_dir)
        {
            ("offline".to_string(), Some(reason))
        } else {
            match skill_identity::resolve_path_non_waking(
                Path::new(&effective_skills_dir),
                true,
                false,
            ) {
                NonWakingPathStatus::Resolved { is_dir: true, .. } => ("online".to_string(), None),
                NonWakingPathStatus::MissingTail {
                    existing_ancestor,
                    tail,
                } => {
                    let parent_exists = tail.components().count() <= 1
                        || (matches!(
                            target.kind,
                            TargetKind::SharedDir | TargetKind::GlobalAgent
                        ) && existing_ancestor.parent().is_some());
                    if parent_exists {
                        ("online".to_string(), None)
                    } else {
                        (
                            "offline".to_string(),
                            Some(format!(
                                "Target directory '{}' is missing on disk",
                                effective_skills_dir
                            )),
                        )
                    }
                }
                NonWakingPathStatus::UnavailableOffline { reason } => {
                    ("offline".to_string(), Some(reason))
                }
                NonWakingPathStatus::Resolved { is_dir: false, .. } => (
                    "offline".to_string(),
                    Some("Target skills path is not a directory".to_string()),
                ),
                NonWakingPathStatus::Broken { .. } => (
                    "offline".to_string(),
                    Some("Target skills path is a broken symlink".to_string()),
                ),
                NonWakingPathStatus::HopLimitOrLoop { .. } => (
                    "offline".to_string(),
                    Some("Target skills path exceeded symlink hop limit".to_string()),
                ),
                NonWakingPathStatus::IoError(msg) => ("offline".to_string(), Some(msg)),
            }
        };

        out.push(TargetDeployDescriptorDto {
            target_id: target.id.clone(),
            effective_sync_mode: effective_sync_mode.to_string(),
            mode_source: mode_source.to_string(),
            is_wsl,
            reachability,
            reachability_reason,
        });
    }

    Ok(out)
}

fn normalize_witness_path_exact(raw: &str, is_windows: bool) -> String {
    let trimmed = raw.trim();
    if is_windows {
        let cleaned =
            crate::core::ownership_classifier::clean_link_target_display(Path::new(trimmed));
        let slashed = cleaned.replace('\\', "/");
        let is_unc = slashed.starts_with("//");
        let stripped = slashed.trim_end_matches('/');
        if stripped.is_empty() {
            return if is_unc { "//".to_string() } else { "/".to_string() };
        }
        let bytes = stripped.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return format!("{stripped}/");
        }
        stripped.to_string()
    } else {
        let stripped = trimmed.trim_end_matches('/');
        if stripped.is_empty() && trimmed.starts_with('/') {
            "/".to_string()
        } else {
            stripped.to_string()
        }
    }
}

fn link_target_matches_witness(expected: &str, raw_link: &str, clean_link: &str) -> bool {
    let expected_norm = normalize_witness_path_exact(expected, cfg!(windows));
    let raw_norm = normalize_witness_path_exact(raw_link, cfg!(windows));
    let clean_norm = normalize_witness_path_exact(clean_link, cfg!(windows));
    expected_norm == raw_norm || expected_norm == clean_norm
}

/// Safely repair a tracked deployment whose on-disk slot is currently a
/// foreign-replaced or dangling symlink/junction (`CODEX-W8-W3-7`, `AGY-W8-W3-5`).
///
/// Refuses real directories, regular files, missing slots, protected entries,
/// and changed link witnesses under `TargetMutationLock` (`RepoLock` -> sorted
/// target locks). Atomically swaps ONLY the symlink/junction so the foreign
/// destination directory that the old link pointed to is 100% preserved.
pub fn relink_tracked_deployment(
    store: &SkillStore,
    deployment_id: &str,
    expected_link_target: Option<&str>,
    expect_broken_link: Option<bool>,
) -> Result<TargetDeployOutcome, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        relink_tracked_deployment_in_pass(
            store,
            deployment_id,
            expected_link_target,
            expect_broken_link,
        )
    })
}

fn relink_tracked_deployment_in_pass(
    store: &SkillStore,
    deployment_id: &str,
    expected_link_target: Option<&str>,
    expect_broken_link: Option<bool>,
) -> Result<TargetDeployOutcome, AppError> {
    let dep_preview = store
        .get_deployment(deployment_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment not found: {deployment_id}")))?;

    let (_lock, snapshot, skill) = acquire_target_lock_and_reload(
        store,
        &dep_preview.target_id,
        &dep_preview.skill_id,
        "re-link tracked deployment",
    )?;
    skill_identity::with_fresh_physical_path_cache(|| {
        relink_tracked_deployment_locked(
            store,
            deployment_id,
            expected_link_target,
            expect_broken_link,
            snapshot,
            skill,
        )
    })
}

fn relink_tracked_deployment_locked(
    store: &SkillStore,
    deployment_id: &str,
    expected_link_target: Option<&str>,
    expect_broken_link: Option<bool>,
    snapshot: TargetPlanningSnapshot,
    skill: SkillRecord,
) -> Result<TargetDeployOutcome, AppError> {

    let dep = store
        .get_deployment(deployment_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment not found: {deployment_id}")))?;
    if dep.target_id != snapshot.target.id || dep.skill_id != skill.id {
        return Err(conflict_single(
            Path::new(&dep.target_path),
            "deployment changed concurrently",
            "Deployment record changed concurrently; refresh first",
        ));
    }

    let target = &snapshot.target;
    if !target.enabled {
        return Err(conflict_single(
            Path::new(&dep.target_path),
            "target is paused",
            "Target is paused; enable it before re-linking",
        ));
    }

    let expected_link_target = expected_link_target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            conflict_single(
                Path::new(&dep.target_path),
                "missing observed link target witness",
                "Re-link requires observed link target and broken-state witnesses; refresh first",
            )
        })?;
    let expect_broken_link = expect_broken_link.ok_or_else(|| {
        conflict_single(
            Path::new(&dep.target_path),
            "missing broken-state witness",
            "Re-link requires observed link target and broken-state witnesses; refresh first",
        )
    })?;

    let effective_skills_dir =
        preflight_and_resolve_target_skills_dir(&snapshot.tool_settings, target, false)?;
    let skills_root = Path::new(&effective_skills_dir);
    let relative_path = safety::validate_relative_path(&dep.relative_path)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    let central_dir = safety::validated_library_dir(&skill.name, &skill.central_path)
        .map_err(|err| AppError::io(format!("{err:#}")))?;

    let recorded_raw = dep.target_path.trim();
    if recorded_raw.is_empty() || recorded_raw.starts_with("global://") {
        return Err(conflict_single(
            Path::new(&dep.target_path),
            "recorded deployment path is missing or unresolved",
            "Recorded deployment path differs from current target root; refresh first",
        ));
    }
    if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(recorded_raw) {
        return Err(conflict_single(
            Path::new(recorded_raw),
            "recorded path offline",
            reason,
        ));
    }

    let current_slot = safety::join_rel_segments(skills_root, &relative_path);
    let recorded_slot = Path::new(recorded_raw);
    let slot = safety::validated_target_path_under_root(
        &target.id,
        "skills_dir",
        &effective_skills_dir,
        &relative_path,
        recorded_raw,
    )
    .map_err(|err| {
        conflict_single(
            recorded_slot,
            "recorded deployment path differs from current target root",
            format!("Recorded deployment path differs from current target root; refresh first ({err:#})"),
        )
    })?;

    deployment_diagnostics::ensure_deploy_destination_outside_central_library(
        &slot,
        skills_root,
        None,
    )
    .map_err(|err| {
        conflict_single(
            &slot,
            "overlaps central library storage",
            format!("{err:#}"),
        )
    })?;
    deployment_diagnostics::ensure_removal_preserves_central_library(&slot, None).map_err(
        |err| {
            conflict_single(
                &slot,
                "overlaps central library storage",
                format!("{err:#}"),
            )
        },
    )?;

    // Non-waking leaf check: BOTH current target slot and recorded deployment
    // path MUST currently resolve to the exact same symlink/junction on disk.
    let resolve_link_slot = |path: &Path| -> Result<PathBuf, AppError> {
        match skill_identity::resolve_path_non_waking(path, false, true) {
            NonWakingPathStatus::Resolved {
                resolved_path,
                entry_kind: sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction,
                ..
            } => Ok(resolved_path),
            NonWakingPathStatus::Resolved { .. } | NonWakingPathStatus::MissingTail { .. } => {
                Err(conflict_single(
                    path,
                    "slot is not a symlink or junction",
                    "Slot is not a symlink or junction on disk; move any real directory aside or Forget Record",
                ))
            }
            NonWakingPathStatus::UnavailableOffline { reason } => {
                Err(conflict_single(path, "target offline", reason))
            }
            NonWakingPathStatus::Broken { .. }
            | NonWakingPathStatus::HopLimitOrLoop { .. }
            | NonWakingPathStatus::IoError(_) => Err(conflict_single(
                path,
                "slot path inaccessible",
                format!("Cannot re-link '{}': slot path is inaccessible", path.display()),
            )),
        }
    };

    let resolved_link_path = resolve_link_slot(&current_slot)?;
    let resolved_recorded_path = resolve_link_slot(recorded_slot)?;
    // Fail closed (`CODEX-W8-W3-7`): require affirmative no-follow OS
    // `PhysicalEntryId` equality for the occupied link slot itself (zero
    // case-folded path-string fallback).
    let same_slot = matches!(
        (
            skill_identity::physical_entry_id_no_follow(&resolved_recorded_path),
            skill_identity::physical_entry_id_no_follow(&resolved_link_path),
        ),
        (Some(rec_link_id), Some(cur_link_id)) if rec_link_id == cur_link_id
    );
    if !same_slot {
        return Err(conflict_single(
            recorded_slot,
            "recorded deployment path differs from current target root",
            "Recorded deployment path differs from current target root; refresh first",
        ));
    }

    // Enforce protection guard on this target and any physically sharing roots.
    check_target_protection_guard(
        &effective_skills_dir,
        &target.display_name,
        &relative_path,
        &slot,
        &central_dir,
        &skill,
        "re-link",
    )?;
    let all_targets: Vec<DeploymentTargetRecord> = snapshot
        .all_targets_with_epochs
        .iter()
        .map(|(t, _)| t.clone())
        .collect();
    for other in &all_targets {
        if other.id == target.id {
            continue;
        }
        let other_root = effective_target_skills_dir_from_settings(&snapshot.tool_settings, other);
        if !other_root.trim().is_empty()
            && other_root != effective_skills_dir
            && skill_identity::same_physical_dir_root_non_waking(
                Path::new(&other_root),
                skills_root,
            )
        {
            check_target_protection_guard(
                &other_root,
                &other.display_name,
                &relative_path,
                &slot,
                &central_dir,
                &skill,
                "re-link",
            )?;
        }
    }

    // Verify mandatory observed link destination witness under lock.
    let raw_link_target = std::fs::read_link(&resolved_link_path)
        .map_err(|err| AppError::io(format!("Failed to read link '{}': {err}", slot.display())))?;
    let raw_link_str = raw_link_target.to_string_lossy().to_string();
    let clean_link_str =
        crate::core::ownership_classifier::clean_link_target_display(&raw_link_target);

    if !link_target_matches_witness(expected_link_target, &raw_link_str, &clean_link_str) {
        return Err(conflict_single(
            &slot,
            "observed link target changed",
            "Observed link target changed since inspection; refresh first",
        ));
    }

    let follow_status = skill_identity::resolve_path_non_waking(&resolved_link_path, true, false);
    if expect_broken_link {
        match follow_status {
            NonWakingPathStatus::Broken { .. } => {}
            NonWakingPathStatus::Resolved { .. } => {
                return Err(conflict_single(
                    &slot,
                    "link is no longer broken",
                    "Link is no longer broken; refresh first",
                ));
            }
            NonWakingPathStatus::UnavailableOffline { reason } => {
                return Err(conflict_single(&slot, "link target offline", reason));
            }
            NonWakingPathStatus::MissingTail { .. }
            | NonWakingPathStatus::HopLimitOrLoop { .. }
            | NonWakingPathStatus::IoError(_) => {
                return Err(conflict_single(
                    &slot,
                    "link status changed",
                    "Could not verify broken link state; refresh first",
                ));
            }
        }
    } else {
        match follow_status {
            NonWakingPathStatus::Resolved {
                resolved_path: target_dest,
                ..
            } => {
                let expected_dest_path = skill_identity::resolve_link_target_lexical(
                    &resolved_link_path,
                    Path::new(expected_link_target),
                );
                if let NonWakingPathStatus::Resolved {
                    resolved_path: expected_resolved,
                    ..
                } = skill_identity::resolve_path_non_waking(&expected_dest_path, true, false)
                {
                    let live_target_matches = matches!(
                        (
                            skill_identity::physical_entry_id_no_follow(&target_dest),
                            skill_identity::physical_entry_id_no_follow(&expected_resolved),
                        ),
                        (Some(live_id), Some(exp_id)) if live_id == exp_id
                    );
                    if !live_target_matches {
                        return Err(conflict_single(
                            &slot,
                            "observed link target changed",
                            "Observed link target changed since inspection; refresh first",
                        ));
                    }
                }
                if skill_identity::same_physical_entry_non_waking(&target_dest, &central_dir) {
                    return Err(conflict_single(
                        &slot,
                        "already pointing to central skill directory",
                        "Deployment link already points to the central skill directory; refresh first",
                    ));
                }
            }
            NonWakingPathStatus::Broken { .. } | NonWakingPathStatus::MissingTail { .. } => {
                return Err(conflict_single(
                    &slot,
                    "foreign link destination is no longer present",
                    "Foreign link destination is no longer present; refresh first",
                ));
            }
            NonWakingPathStatus::UnavailableOffline { reason } => {
                return Err(conflict_single(&slot, "link target offline", reason));
            }
            NonWakingPathStatus::HopLimitOrLoop { .. } | NonWakingPathStatus::IoError(_) => {
                return Err(conflict_single(
                    &slot,
                    "foreign link destination could not be verified",
                    "Foreign link destination could not be verified; refresh first",
                ));
            }
        }
    }

    // Preserve the recorded mode when supported; enforce copy-only targets.
    let is_wsl = target_registry::is_wsl_unc_path(&effective_skills_dir);
    let symlink_unsupported = safety::unsupported_symlink_target_reason(store, target).is_some();
    let desired_mode = if is_wsl || symlink_unsupported || dep.mode.eq_ignore_ascii_case("copy") {
        sync_engine::SyncMode::Copy
    } else {
        sync_engine::SyncMode::Symlink
    };
    let fallback = link_fallback_for_shared_root(
        &all_targets,
        &snapshot.tool_settings,
        target,
        &effective_skills_dir,
    );

    let case_insensitive = target_registry::dir_uses_case_insensitive_fs(&effective_skills_dir);
    let all_deployments = skill_identity::list_all_deployments_from_store(store)?;
    let mut sibling_deps: Vec<DeploymentRecord> = Vec::new();
    for other_dep in &all_deployments {
        if other_dep.id == dep.id || other_dep.target_id == target.id {
            continue;
        }
        if other_dep.skill_id == skill.id
            && skill_identity::same_physical_entry_non_waking(
                Path::new(&other_dep.target_path),
                &slot,
            )
        {
            sibling_deps.push(other_dep.clone());
        }
    }

    let sibling_target_ids: Vec<String> =
        sibling_deps.iter().map(|s| s.target_id.clone()).collect();
    let fences = build_target_fences_from_snapshot(&snapshot, true, &sibling_target_ids)?;

    // Phase 1: stage & atomically swap ONLY the link at `slot`.
    // Passing `TargetState::ForeignLink` guarantees finalization deletes only
    // the backed-up link and never touches the foreign destination directory.
    let _cache_invalidation = skill_identity::PhysicalPathMutationInvalidator::new(&slot);
    file_watcher::mute_self_writes(skills_root);
    file_watcher::mute_self_writes(&slot);
    let (publication, actual_mode, tree_oid) = publish_fresh_entry(
        &central_dir,
        &slot,
        skills_root,
        &relative_path,
        desired_mode,
        fallback,
        sync_engine::TargetState::ForeignLink,
    )?;

    let now = chrono::Utc::now().timestamp_millis();
    let source_hash = content_hash::hash_directory(&central_dir)
        .ok()
        .or_else(|| skill.content_hash.clone());

    // Phase 2: pin `baselines.git` refs if copy mode.
    let mut ref_pins: Vec<(String, CommittedRefPin)> = Vec::new();
    if actual_mode == sync_engine::SyncMode::Copy {
        if let Some(oid) = tree_oid.as_deref() {
            let mut pin_ids: Vec<String> = vec![dep.id.clone()];
            for sib in &sibling_deps {
                if !pin_ids.contains(&sib.id) {
                    pin_ids.push(sib.id.clone());
                }
            }
            for pid in pin_ids {
                match CommittedRefPin::pin(&pid, oid) {
                    Ok(pin) => ref_pins.push((pid, pin)),
                    Err(err) => {
                        let mut rb_notes = Vec::new();
                        for (prev_id, prev_pin) in ref_pins {
                            if let Err(rb_err) = prev_pin.rollback() {
                                rb_notes.push(format!("pin '{prev_id}': {rb_err:#}"));
                            }
                        }
                        if let Err(rb_err) = publication.rollback() {
                            rb_notes.push(format!("{rb_err:#}"));
                        }
                        return Err(attach_rollback_notes(
                            AppError::io(format!("{err:#}")),
                            rb_notes,
                        ));
                    }
                }
            }
        }
    }

    let updated_record = DeploymentRecord {
        id: dep.id.clone(),
        skill_id: skill.id.clone(),
        target_id: target.id.clone(),
        relative_path: relative_path.clone(),
        target_path: slot.to_string_lossy().to_string(),
        mode: actual_mode.as_str().to_string(),
        enabled: true,
        status: "ok".to_string(),
        synced_at: Some(now),
        last_error: None,
        source_hash: source_hash.clone(),
        deployed_tree_oid: if actual_mode == sync_engine::SyncMode::Copy {
            tree_oid.clone()
        } else {
            None
        },
    };

    // Phase 3: atomic SQLite commit transaction.
    let mut fence_conflict: Option<String> = None;
    let db_result = store.in_write_transaction(|conn| {
        if let Err(msg) = verify_target_fences_in_conn(conn, &fences)? {
            fence_conflict = Some(msg.clone());
            return Err(anyhow_to_rusqlite(anyhow::anyhow!(msg)));
        }

        let saved = target_registry::upsert_deployment_in_conn(conn, &updated_record, true)
            .map_err(anyhow_to_rusqlite)?;

        if target.kind == TargetKind::GlobalAgent && target.instance_key.is_none() {
            conn.execute(
                "INSERT OR REPLACE INTO skill_targets (
                    id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    saved.id,
                    saved.skill_id,
                    target.agent_key,
                    saved.target_path,
                    saved.mode,
                    saved.status,
                    saved.synced_at,
                    saved.last_error,
                    saved.source_hash,
                ],
            )?;
        }

        for sib in &sibling_deps {
            let updated_sib = DeploymentRecord {
                mode: saved.mode.clone(),
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: source_hash.clone(),
                deployed_tree_oid: saved.deployed_tree_oid.clone(),
                ..sib.clone()
            };
            let saved_sib = target_registry::upsert_deployment_in_conn(conn, &updated_sib, true)
                .map_err(anyhow_to_rusqlite)?;

            if let Some(sib_target) =
                target_registry::get_deployment_target_in_conn(conn, &saved_sib.target_id)?
            {
                if sib_target.kind == TargetKind::GlobalAgent && sib_target.instance_key.is_none() {
                    conn.execute(
                        "UPDATE skill_targets
                         SET mode = ?1, status = 'ok', synced_at = ?2, last_error = NULL, source_hash = ?3
                         WHERE skill_id = ?4 AND tool = ?5 AND target_path = ?6",
                        params![
                            saved_sib.mode,
                            now,
                            source_hash,
                            saved_sib.skill_id,
                            sib_target.agent_key,
                            saved_sib.target_path,
                        ],
                    )?;
                }
            }
        }

        retire_stale_target_entries_in_conn(
            conn,
            target,
            skills_root,
            &relative_path,
            case_insensitive,
        )?;

        Ok(saved)
    });

    let saved = match db_result {
        Ok(saved) => saved,
        Err(err) => {
            let mut rb_notes = Vec::new();
            for (pid, pin) in ref_pins {
                if let Err(rb_err) = pin.rollback() {
                    rb_notes.push(format!("pin '{pid}': {rb_err:#}"));
                }
            }
            if let Err(rb_err) = publication.rollback() {
                rb_notes.push(format!("{rb_err:#}"));
            }
            let base_err = if let Some(msg) = fence_conflict {
                conflict_single(&slot, "target changed concurrently", msg)
            } else {
                AppError::db(err)
            };
            return Err(attach_rollback_notes(base_err, rb_notes));
        }
    };

    // Phase 4: finalize pins and remove ONLY the backed-up link.
    if actual_mode == sync_engine::SyncMode::Copy {
        for (_, pin) in ref_pins {
            pin.finalize();
        }
    } else if can_use_base_store() {
        baseline::forget_deployment_tree(&saved.id);
        for sib in &sibling_deps {
            baseline::forget_deployment_tree(&sib.id);
        }
    }

    publication.finalize();

    Ok(TargetDeployOutcome {
        ok: true,
        dry_run: false,
        changed: true,
        skill_id: skill.id,
        skill_name: skill.name,
        target_id: target.id.clone(),
        target_display_name: target.display_name.clone(),
        target_kind: target.kind,
        deployment_id: Some(saved.id),
        relative_path: saved.relative_path,
        target_path: saved.target_path,
        mode: saved.mode,
        deployed_tree_oid: saved.deployed_tree_oid,
        identity_warnings: Vec::new(),
    })
}

// ── path, mode & protection helpers ──

fn validate_category_rel_dir(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(AppError::invalid_input(format!(
            "Invalid category_rel_dir {raw:?}: use POSIX '/' separators without NUL bytes"
        )));
    }
    if trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || Path::new(trimmed).is_absolute()
        || target_registry::is_windows_prefix(trimmed)
    {
        return Err(AppError::invalid_input(format!(
            "Invalid category_rel_dir {raw:?}: must be a relative path"
        )));
    }

    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('.') {
            return Err(AppError::invalid_input(format!(
                "Invalid category_rel_dir {raw:?}: forbidden segment {seg:?}"
            )));
        }
        if !skill_metadata::is_portable_dir_name(seg) {
            return Err(AppError::invalid_input(format!(
                "Invalid category_rel_dir {raw:?}: segment {seg:?} is not a portable directory name"
            )));
        }
        segments.push(seg);
    }

    Ok(segments.join("/"))
}

fn build_dest_relative_path(
    target: &DeploymentTargetRecord,
    central_dir: &Path,
    skill: &SkillRecord,
    existing_for_skill: Option<&DeploymentRecord>,
    category_rel_dir: Option<&str>,
) -> Result<String, AppError> {
    let raw_cat = category_rel_dir.map(str::trim).filter(|s| !s.is_empty());
    if let Some(cat) = raw_cat {
        if target.kind == TargetKind::GlobalAgent {
            return Err(AppError::invalid_input(
                "category_rel_dir is not supported when deploying via a GlobalAgent target",
            ));
        }
        if !target.recursive_scan {
            return Err(AppError::invalid_input(format!(
                "Target '{}' does not support nested category directories ({cat:?})",
                target.display_name
            )));
        }
        let validated_cat = validate_category_rel_dir(cat)?;
        let leaf = validated_skill_leaf_slug(central_dir, &skill.name)?;
        let combined = format!("{validated_cat}/{leaf}");
        safety::validate_relative_path(&combined)
            .map_err(|e| AppError::invalid_input(e.to_string()))?;
        return Ok(combined);
    }

    if let Some(existing) = existing_for_skill {
        let normalized = target_registry::normalize_relative_path(&existing.relative_path);
        if !normalized.is_empty()
            && !normalized.split('/').any(|seg| seg.starts_with('.'))
            && safety::validate_relative_path(&normalized).is_ok()
        {
            return Ok(normalized);
        }
    }

    let leaf = validated_skill_leaf_slug(central_dir, &skill.name)?;
    safety::validate_relative_path(&leaf).map_err(|e| AppError::invalid_input(e.to_string()))?;
    Ok(leaf)
}

fn validated_skill_leaf_slug(central_dir: &Path, skill_name: &str) -> Result<String, AppError> {
    let leaf = sync_engine::target_dir_name(central_dir, skill_name);
    if leaf.is_empty() || leaf.starts_with('.') || !skill_metadata::is_portable_dir_name(&leaf) {
        return Err(AppError::invalid_input(format!(
            "Skill directory name {leaf:?} cannot be deployed safely"
        )));
    }
    Ok(leaf)
}

fn link_fallback_for_shared_root(
    all_targets: &[DeploymentTargetRecord],
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    target: &DeploymentTargetRecord,
    effective_skills_dir: &str,
) -> sync_engine::LinkFallback {
    if target.agent_key == sync_engine::ANTIGRAVITY
        || target.agent_key == target_registry::SHARED_USER_AGENTS_KEY
    {
        return sync_engine::LinkFallback::Copy;
    }

    let root_key = skill_identity::canonical_wsl_or_local_dir_key(effective_skills_dir);
    if !root_key.is_empty() {
        for other in all_targets {
            let other_dir = effective_target_skills_dir_from_settings(tool_settings, other);
            if skill_identity::canonical_wsl_or_local_dir_key(&other_dir) == root_key
                && (other.agent_key == sync_engine::ANTIGRAVITY
                    || other.agent_key == target_registry::SHARED_USER_AGENTS_KEY)
            {
                return sync_engine::LinkFallback::Copy;
            }
        }
    }

    sync_engine::link_fallback_for_tool(&target.agent_key)
}

fn resolve_target_sync_mode(
    store: &SkillStore,
    all_targets: &[DeploymentTargetRecord],
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    target: &DeploymentTargetRecord,
    effective_skills_dir: &str,
    opts: &TargetDeployOptions,
) -> Result<(sync_engine::SyncMode, sync_engine::LinkFallback), AppError> {
    let is_wsl = target_registry::is_wsl_unc_path(effective_skills_dir);
    let symlink_unsupported = safety::unsupported_symlink_target_reason(store, target);
    let explicit_override = match opts.mode_override.as_deref() {
        Some(raw) => Some(parse_explicit_mode(raw)?),
        None => None,
    };

    if is_wsl || symlink_unsupported.is_some() {
        if explicit_override == Some(sync_engine::SyncMode::Symlink) {
            let reason = symlink_unsupported.unwrap_or_else(|| {
                "WSL UNC targets require copy mode and do not support symlinks".to_string()
            });
            return Err(AppError::invalid_input(reason));
        }
        return Ok((sync_engine::SyncMode::Copy, sync_engine::LinkFallback::Copy));
    }

    if target.kind == TargetKind::GlobalAgent {
        let configured_mode = store.get_setting("sync_mode").map_err(AppError::db)?;
        let global_mode =
            sync_engine::sync_mode_for_tool(&target.agent_key, configured_mode.as_deref());
        if let Some(requested) = explicit_override {
            if requested != global_mode {
                return Err(AppError::invalid_input(format!(
                    "GlobalAgent target '{}' uses the global sync_mode ('{}'); change sync_mode setting rather than passing mode_override='{}'",
                    target.display_name,
                    global_mode.as_str(),
                    requested.as_str()
                )));
            }
        }
        let fallback = link_fallback_for_shared_root(
            all_targets,
            tool_settings,
            target,
            effective_skills_dir,
        );
        return Ok((global_mode, fallback));
    }

    let desired = if let Some(mode) = explicit_override {
        mode
    } else if let Some(target_override) = target.sync_mode_override.as_deref() {
        parse_explicit_mode(target_override)?
    } else if target.agent_key == "hermes" && target.kind == TargetKind::AgentInstance {
        // Track 3 Owner Decision #2: Hermes instances default to copy unless explicitly symlink.
        sync_engine::SyncMode::Copy
    } else {
        let configured = store.get_setting("sync_mode").map_err(AppError::db)?;
        sync_engine::configured_sync_mode(configured.as_deref())
    };

    let fallback =
        link_fallback_for_shared_root(all_targets, tool_settings, target, effective_skills_dir);
    Ok((desired, fallback))
}

fn check_target_protection_guard(
    root_dir: &str,
    target_display_name: &str,
    relative_path: &str,
    dest_path: &Path,
    central_dir: &Path,
    skill: &SkillRecord,
    verb: &str,
) -> Result<(), AppError> {
    ensure_target_root_preflight(root_dir)?;
    let guard = TargetProtectionGuard::load(Path::new(root_dir)).map_err(|err| {
        conflict_single(
            dest_path,
            format!("{err:#}"),
            format!(
                "Refusing to {verb} '{}' on '{}': target protection metadata could not be verified ({err:#})",
                skill.name, target_display_name
            ),
        )
    })?;

    if let Some(reason) = guard.protected_reason(relative_path, dest_path, Some(&skill.name)) {
        return Err(conflict_single(
            dest_path,
            reason,
            format!(
                "Refusing to {verb} '{}' on protected entry '{}' ({reason})",
                skill.name, relative_path
            ),
        ));
    }

    if let Some(ref fm) = skill_metadata::parse_skill_md(central_dir).name {
        if let Some(reason) = guard.protected_reason(relative_path, dest_path, Some(fm)) {
            return Err(conflict_single(
                dest_path,
                reason,
                format!(
                    "Refusing to {verb} '{}' (frontmatter name '{fm}') on protected entry '{}' ({reason})",
                    skill.name, relative_path
                ),
            ));
        }
    }

    // Non-waking directory inspection (`R2-05`, `R2-AGY-2`): never call
    // `dest_path.is_dir()` directly because that dereferences symlinks into
    // stopped WSL distros or offline roots.
    let inspect_dir = match skill_identity::inspect_dir_entry_non_waking(dest_path) {
        SafeEntryResolution::RealDir => Some(dest_path.to_path_buf()),
        SafeEntryResolution::SafeLinkToDir { resolved } => Some(resolved),
        SafeEntryResolution::Skip => None,
    };
    if let Some(dir_to_read) = inspect_dir {
        if let Some(ref fm) = skill_metadata::parse_skill_md(&dir_to_read).name {
            if let Some(reason) = guard.protected_reason(relative_path, dest_path, Some(fm)) {
                return Err(conflict_single(
                    dest_path,
                    reason,
                    format!(
                        "Refusing to {verb} '{}' (on-disk frontmatter name '{fm}') on protected entry '{}' ({reason})",
                        skill.name, relative_path
                    ),
                ));
            }
        }
    }

    Ok(())
}

/// Enforce `ExternalOwned` and `VendorBundled` observations across EVERY
/// registered target physically mapping to `dest_path` (even when a managed
/// `deployments` row exists on the selected or sibling target, `R2-11`).
fn check_cross_reader_external_or_vendor_entries(
    store: &SkillStore,
    all_targets: &[DeploymentTargetRecord],
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    dest_path: &Path,
    skill: &SkillRecord,
    selected_target: &DeploymentTargetRecord,
    verb: &str,
) -> Result<(), AppError> {
    let target_by_id: HashMap<&str, &DeploymentTargetRecord> = all_targets
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();
    let entries = store.list_target_entries(None).map_err(AppError::db)?;
    for entry in entries {
        if entry.user_disposition != UserDisposition::ExternalOwned
            && entry.ownership_class != OwnershipClass::VendorBundled
        {
            continue;
        }
        let Some(entry_target) = target_by_id.get(entry.target_id.as_str()) else {
            continue;
        };
        let entry_root = effective_target_skills_dir_from_settings(tool_settings, entry_target);
        if entry_root.trim().is_empty() {
            continue;
        }
        let entry_full_path =
            safety::join_rel_segments(Path::new(&entry_root), &entry.relative_path);
        let mut matches = skill_identity::same_physical_entry_non_waking(&entry_full_path, dest_path);
        if !matches {
            if let Some(ref disabled_dir) = entry_target.disabled_dir {
                if !disabled_dir.trim().is_empty() {
                    let disabled_entry_path =
                        safety::join_rel_segments(Path::new(disabled_dir), &entry.relative_path);
                    matches = skill_identity::same_physical_entry_non_waking(
                        &disabled_entry_path,
                        dest_path,
                    );
                }
            }
        }
        if matches {
            return Err(conflict_single(
                dest_path,
                format!(
                    "slot is recorded as {} ({}) on target '{}'",
                    entry.user_disposition.as_str(),
                    entry.ownership_class.as_str(),
                    entry.target_id
                ),
                format!(
                    "Refusing to {verb} '{}' on '{}': physical slot '{}' is marked '{}' ({}) on target '{}'; change its disposition explicitly before mutating",
                    skill.name,
                    selected_target.display_name,
                    dest_path.display(),
                    entry.user_disposition.as_str(),
                    entry.ownership_class.as_str(),
                    entry.target_id
                ),
            ));
        }
    }
    Ok(())
}

// ── unified deploy planning & execution ──

enum DeployDiskAction {
    NoOp,
    AdoptExistingLink,
    AdoptExistingCopy {
        existing_tree_oid: Option<String>,
    },
    ReplaceCopy {
        center_obs: ObservedSkillDir,
        target_obs: Option<ObservedSkillDir>,
        base_tree: Option<DeploymentTreeData>,
    },
    ConvertCopyToSymlink {
        center_obs: ObservedSkillDir,
        target_obs: Option<ObservedSkillDir>,
        base_tree: Option<DeploymentTreeData>,
    },
    FreshWrite {
        prev_state: sync_engine::TargetState,
    },
}

struct UnifiedDeployPlan {
    effective_skills_dir: String,
    central_dir: PathBuf,
    relative_path: String,
    dest_path: PathBuf,
    desired_mode: sync_engine::SyncMode,
    fallback: sync_engine::LinkFallback,
    owned_dep: Option<DeploymentRecord>,
    sibling_deps: Vec<DeploymentRecord>,
    fences: Vec<PlannedTargetFence>,
    affected_project_ids: BTreeSet<String>,
    already_current: bool,
    disk_action: DeployDiskAction,
    identity_warnings: Vec<IdentityCollisionWarningDto>,
}

fn plan_target_deploy(
    store: &SkillStore,
    skill: &SkillRecord,
    snapshot: &TargetPlanningSnapshot,
    opts: &TargetDeployOptions,
    projected_additions: &[ProjectedBatchEntry],
) -> Result<UnifiedDeployPlan, AppError> {
    plan_target_deploy_with_releases(store, skill, snapshot, opts, projected_additions, &[])
}

fn plan_target_deploy_with_releases(
    store: &SkillStore,
    skill: &SkillRecord,
    snapshot: &TargetPlanningSnapshot,
    opts: &TargetDeployOptions,
    projected_additions: &[ProjectedBatchEntry],
    projected_releases: &[ProjectedSlotRelease],
) -> Result<UnifiedDeployPlan, AppError> {
    let target = &snapshot.target;
    if !target.enabled {
        return Err(AppError::invalid_input(format!(
            "Deployment target '{}' is disabled",
            target.display_name
        )));
    }

    // GlobalAgent preconditions (`CODEX-W8-W1-4`, `CODEX-W8-W1-18`).
    if target.kind == TargetKind::GlobalAgent {
        if opts
            .category_rel_dir
            .as_deref()
            .is_some_and(|c| !c.trim().is_empty())
        {
            return Err(AppError::invalid_input(
                "category_rel_dir is not supported when deploying via a GlobalAgent target",
            ));
        }
        if target.instance_key.is_some() {
            return Err(AppError::invalid_input(format!(
                "Secondary legacy global target '{}' cannot accept new deployments; deploy to the primary target '{}' instead",
                target.id,
                target_registry::global_target_id(&target.agent_key)
            )));
        }
        let tool = target.agent_key.as_str();
        let adapter = snapshot
            .tool_settings
            .find_adapter(tool)
            .ok_or_else(|| AppError::not_found(format!("Unknown tool: {tool}")))?;
        let uses_global_placeholder = target.skills_dir.trim().starts_with("global://");
        preflight_global_adapter_paths(&adapter, true, uses_global_placeholder)?;
        if !adapter.is_installed() {
            return Err(AppError::not_found(format!(
                "{} is not installed",
                adapter.display_name
            )));
        }
        if snapshot.tool_settings.is_tool_disabled(tool) {
            return Err(AppError::invalid_input(format!(
                "{} is disabled",
                adapter.display_name
            )));
        }
    }

    preflight_mode_override_lexically(&snapshot.tool_settings, target, opts)?;

    let effective_skills_dir =
        preflight_and_resolve_target_skills_dir(&snapshot.tool_settings, target, true)?;
    let all_targets = snapshot.all_targets();

    let central_dir = safety::validated_library_dir(&skill.name, &skill.central_path)
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;

    let (desired_mode, fallback) = resolve_target_sync_mode(
        store,
        &all_targets,
        &snapshot.tool_settings,
        target,
        &effective_skills_dir,
        opts,
    )?;

    let target_deployments = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?;
    let skill_deps: Vec<&DeploymentRecord> = target_deployments
        .iter()
        .filter(|d| d.skill_id == skill.id)
        .collect();

    // Disabled deployment guard (`AGY-W8-W1-2`, `CODEX-W8-W1-7`).
    if target.disabled_dir.is_some() {
        if let Some(disabled_dep) = skill_deps.iter().find(|d| !d.enabled) {
            return Err(conflict_single(
                Path::new(&disabled_dep.target_path),
                "skill has a disabled deployment in disabled_dir",
                format!(
                    "Refusing to deploy '{}' to '{}': a disabled deployment already exists at '{}'; re-enable or undeploy it first",
                    skill.name, target.display_name, disabled_dep.target_path
                ),
            ));
        }
    }

    let existing_for_skill = skill_deps
        .iter()
        .copied()
        .find(|d| d.enabled)
        .or_else(|| skill_deps.first().copied());

    let relative_path = build_dest_relative_path(
        target,
        &central_dir,
        skill,
        existing_for_skill,
        opts.category_rel_dir.as_deref(),
    )?;

    let case_insensitive = target_registry::dir_uses_case_insensitive_fs(&effective_skills_dir);
    let skills_root = Path::new(&effective_skills_dir);

    // Deterministic single-placement invariant per `(target_id, skill_id)` (`CODEX-W8-W1-21`).
    for dep in &skill_deps {
        if !target_registry::same_target_relative_path(
            Some(skills_root),
            &dep.relative_path,
            &relative_path,
            case_insensitive,
        ) {
            return Err(conflict_single(
                Path::new(&dep.target_path),
                format!(
                    "skill is already deployed on this target at '{}'",
                    dep.relative_path
                ),
                format!(
                    "Refusing to deploy '{}' to '{}' at '{}': skill is already deployed on this target at '{}'; undeploy it before changing category",
                    skill.name, target.display_name, relative_path, dep.relative_path
                ),
            ));
        }
    }

    let raw_dest_path = safety::join_rel_segments(skills_root, &relative_path);
    ensure_target_entry_ancestors_preflight(&raw_dest_path)?;
    let raw_dest_str = raw_dest_path.to_string_lossy().to_string();
    let dest_path = safety::validated_target_path_under_root(
        &target.id,
        "skills_dir",
        &effective_skills_dir,
        &relative_path,
        &raw_dest_str,
    )
    .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;

    // Central library destination exclusion (`CODEX-W8-W1-1`).
    deployment_diagnostics::ensure_deploy_destination_outside_central_library(
        &dest_path,
        skills_root,
        Some(&central_dir),
    )
    .map_err(|e| {
        conflict_single(
            &dest_path,
            "overlaps central library storage",
            format!("{e:#}"),
        )
    })?;

    // Disabled directory foreign/disabled occupant check (`AGY-W8-W1-2`, `CODEX-W8-W1-7`).
    if let Some(ref disabled_dir) = target.disabled_dir {
        if !disabled_dir.trim().is_empty() {
            ensure_target_root_preflight(disabled_dir)?;
            let raw_disabled = safety::join_rel_segments(Path::new(disabled_dir), &relative_path);
            ensure_target_entry_ancestors_preflight(&raw_disabled)?;
            let raw_disabled_str = raw_disabled.to_string_lossy().to_string();
            let disabled_dest = safety::validated_target_path_under_root(
                &target.id,
                "disabled_dir",
                disabled_dir,
                &relative_path,
                &raw_disabled_str,
            )
            .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;
            let disabled_state = classify_target_non_waking(&disabled_dest, Some(&central_dir))?;
            if disabled_state != sync_engine::TargetState::Absent {
                return Err(conflict_single(
                    &disabled_dest,
                    "slot is occupied in disabled_dir",
                    format!(
                        "Refusing to deploy '{}' to '{}': disabled entry already exists at '{}'; resolve or remove it first",
                        skill.name,
                        target.display_name,
                        disabled_dest.display()
                    ),
                ));
            }
        }
    }

    // Hermes `.bundled_manifest` & `.hub/lock.json` protection across ALL target kinds (`CODEX-W8-W1-8`, `R2-05`).
    check_target_protection_guard(
        &effective_skills_dir,
        &target.display_name,
        &relative_path,
        &dest_path,
        &central_dir,
        skill,
        "deploy",
    )?;

    let released_dep_ids: HashSet<&str> = if opts.dry_run {
        projected_releases
            .iter()
            .map(|r| r.deployment_id.as_str())
            .collect()
    } else {
        HashSet::new()
    };

    // Check same-target slot collision + intra-batch dry-run slot collision (`CODEX-W8-W1-13`).
    let mut owned_dep: Option<DeploymentRecord> = None;
    for dep in &target_deployments {
        if released_dep_ids.contains(dep.id.as_str()) {
            continue;
        }
        let same_slot = target_registry::same_target_relative_path(
            Some(skills_root),
            &dep.relative_path,
            &relative_path,
            case_insensitive,
        );
        if !same_slot {
            continue;
        }
        if dep.skill_id != skill.id {
            return Err(conflict_single(
                &dest_path,
                format!("slot is already deployed for skill '{}'", dep.skill_id),
                format!(
                    "Refusing to deploy '{}' to '{}': slot '{}' is already occupied by skill '{}'",
                    skill.name, target.display_name, relative_path, dep.skill_id
                ),
            ));
        }
        owned_dep = Some(dep.clone());
    }

    for proj in projected_additions {
        if proj.skill_id == skill.id {
            continue;
        }
        if target_registry::same_target_relative_path(
            Some(skills_root),
            &proj.relative_path,
            &relative_path,
            case_insensitive,
        ) {
            return Err(conflict_single(
                &dest_path,
                format!("slot is already planned for skill '{}'", proj.skill_id),
                format!(
                    "Refusing to deploy '{}' to '{}': slot '{}' is already occupied by skill '{}' in this batch",
                    skill.name, target.display_name, relative_path, proj.skill_id
                ),
            ));
        }
    }

    // Cross-reader `ExternalOwned` / `VendorBundled` enforcement across EVERY
    // target physically mapping to `dest_path`, even when a managed row exists
    // (`CODEX-W8-W1-8`, `R2-11`).
    check_cross_reader_external_or_vendor_entries(
        store,
        &all_targets,
        &snapshot.tool_settings,
        &dest_path,
        skill,
        target,
        "deploy",
    )?;

    // Also enforce manifest/Hub protection on any physically sharing target root
    // whose configured path differs lexically (e.g. a symlinked alias root).
    for other_target in &all_targets {
        if other_target.id == target.id {
            continue;
        }
        let other_root =
            effective_target_skills_dir_from_settings(&snapshot.tool_settings, other_target);
        if !other_root.trim().is_empty()
            && other_root != effective_skills_dir
            && skill_identity::same_physical_dir_root_non_waking(
                Path::new(&other_root),
                skills_root,
            )
        {
            check_target_protection_guard(
                &other_root,
                &other_target.display_name,
                &relative_path,
                &dest_path,
                &central_dir,
                skill,
                "deploy",
            )?;
        }
    }

    // Cross-target physical sibling resolution (`AGY-W8-W1-1`, `CODEX-W8-W1-3`,
    // `CODEX-W8-W1-18`, `R2-07`).
    let all_deployments = skill_identity::list_all_deployments_from_store(store)?;
    let all_legacy_targets = store.get_all_targets().map_err(AppError::db)?;
    let target_by_id: HashMap<&str, &DeploymentTargetRecord> = all_targets
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();

    let mut sibling_deps: Vec<DeploymentRecord> = Vec::new();
    let mut sibling_modes: HashSet<String> = HashSet::new();
    for dep in &all_deployments {
        if dep.target_id == target.id || released_dep_ids.contains(dep.id.as_str()) {
            continue;
        }
        if !skill_identity::same_physical_entry_non_waking(Path::new(&dep.target_path), &dest_path)
        {
            continue;
        }
        if dep.skill_id != skill.id {
            return Err(conflict_single(
                &dest_path,
                format!(
                    "physical slot is already owned by skill '{}' on target '{}'",
                    dep.skill_id, dep.target_id
                ),
                format!(
                    "Refusing to deploy '{}' to '{}': shared physical directory '{}' is already owned by skill '{}' on target '{}'",
                    skill.name,
                    target.display_name,
                    dest_path.display(),
                    dep.skill_id,
                    dep.target_id
                ),
            ));
        }
        let normalized_mode = if dep.mode == "copy" { "copy" } else { "symlink" };
        sibling_modes.insert(normalized_mode.to_string());
        sibling_deps.push(dep.clone());
    }

    for leg in &all_legacy_targets {
        if target.kind == TargetKind::GlobalAgent && leg.tool == target.agent_key {
            continue;
        }
        if !skill_identity::same_physical_entry_non_waking(Path::new(&leg.target_path), &dest_path)
        {
            continue;
        }
        if leg.skill_id != skill.id {
            return Err(conflict_single(
                &dest_path,
                format!(
                    "physical slot is already owned by skill '{}' on tool '{}'",
                    leg.skill_id, leg.tool
                ),
                format!(
                    "Refusing to deploy '{}' to '{}': shared physical directory '{}' is already owned by skill '{}' on tool '{}'",
                    skill.name,
                    target.display_name,
                    dest_path.display(),
                    leg.skill_id,
                    leg.tool
                ),
            ));
        }
        let normalized_mode = if leg.mode == "copy" { "copy" } else { "symlink" };
        sibling_modes.insert(normalized_mode.to_string());
    }

    if sibling_modes.len() > 1 {
        return Err(conflict_single(
            &dest_path,
            "sibling readers disagree on recorded mode for shared physical slot",
            format!(
                "Refusing to deploy '{}' to '{}': sharing readers record conflicting modes for '{}'",
                skill.name,
                target.display_name,
                dest_path.display()
            ),
        ));
    }

    let existing_legacy_row = if target.kind == TargetKind::GlobalAgent {
        all_legacy_targets
            .iter()
            .find(|row| row.skill_id == skill.id && row.tool == target.agent_key)
    } else {
        None
    };

    // Protect occupied secondary global root's legacy `skill_targets` projection
    // (`CODEX-W8-W1-4`, `R2-08`): refuse primary deploy if another global root
    // owns `(skill.id, tool)` in `skill_targets` or `deployments`.
    if target.kind == TargetKind::GlobalAgent {
        if let Some(leg) = existing_legacy_row {
            let leg_path = Path::new(&leg.target_path);
            let same_entry = skill_identity::same_physical_entry_non_waking(leg_path, &dest_path);
            let same_parent_root = leg_path
                .parent()
                .is_some_and(|p| skill_identity::same_physical_dir_root_non_waking(p, skills_root));
            if !same_entry && !same_parent_root {
                return Err(conflict_single(
                    &dest_path,
                    format!(
                        "legacy global projection for tool '{}' is owned by '{}'",
                        target.agent_key, leg.target_path
                    ),
                    format!(
                        "Refusing to deploy '{}' to '{}': legacy global placement at '{}' already owns tool '{}'; undeploy it first",
                        skill.name, target.display_name, leg.target_path, target.agent_key
                    ),
                ));
            }
        }
        for dep in &all_deployments {
            if dep.skill_id != skill.id || dep.target_id == target.id {
                continue;
            }
            let Some(other_target) = target_by_id.get(dep.target_id.as_str()) else {
                continue;
            };
            if other_target.kind == TargetKind::GlobalAgent
                && other_target.agent_key == target.agent_key
                && !skill_identity::same_physical_entry_non_waking(
                    Path::new(&dep.target_path),
                    &dest_path,
                )
            {
                return Err(conflict_single(
                    &dest_path,
                    format!(
                        "secondary global target '{}' already owns skill '{}' at '{}'",
                        other_target.id, skill.id, dep.target_path
                    ),
                    format!(
                        "Refusing to deploy '{}' to '{}': secondary global target '{}' already owns this skill at '{}'; undeploy it first",
                        skill.name, target.display_name, other_target.id, dep.target_path
                    ),
                ));
            }
        }
    }

    // Resolve `global://<tool>` placeholder before collision checking (`R2-13`).
    let mut effective_target = target.clone();
    effective_target.skills_dir = effective_skills_dir.clone();
    let dest_path_str = dest_path.to_string_lossy().to_string();
    let path_is_projected_released = |candidate: &str| -> bool {
        opts.dry_run
            && projected_releases.iter().any(|r| {
                r.physical_removed
                    && (target_registry::same_platform_path(&r.target_path, candidate)
                        || skill_identity::same_physical_entry_non_waking(
                            Path::new(&r.target_path),
                            Path::new(candidate),
                        ))
            })
    };
    let mut identity_warnings = skill_identity::check_target_deploy_collisions_with_projected(
        store,
        skill,
        &effective_target,
        &relative_path,
        projected_additions,
    )?;
    if opts.dry_run && !projected_releases.is_empty() {
        identity_warnings.retain(|w| !path_is_projected_released(&w.colliding_path));
    }

    let disk_state = if path_is_projected_released(&dest_path_str) {
        sync_engine::TargetState::Absent
    } else {
        classify_target_non_waking(&dest_path, Some(&central_dir))?
    };

    let effective_owner: Option<&DeploymentRecord> =
        owned_dep.as_ref().or_else(|| sibling_deps.first());

    let (already_current, disk_action) = match effective_owner {
        None => {
            if !matches!(
                disk_state,
                sync_engine::TargetState::Absent | sync_engine::TargetState::LinkToSource
            ) {
                return Err(conflict_single(
                    &dest_path,
                    "is not managed by Skills Manager",
                    sync_engine::refusal_message(&dest_path, "is not managed by Skills Manager"),
                ));
            }
            let skipped_junction = disk_state == sync_engine::TargetState::LinkToSource
                && fallback == sync_engine::LinkFallback::Copy
                && sync_engine::entry_kind(&dest_path)
                    .map_err(|e| AppError::io(format!("{e:#}")))?
                    == sync_engine::EntryKind::Junction;
            if disk_state == sync_engine::TargetState::LinkToSource
                && desired_mode == sync_engine::SyncMode::Symlink
                && !skipped_junction
            {
                (false, DeployDiskAction::AdoptExistingLink)
            } else {
                (false, DeployDiskAction::FreshWrite { prev_state: disk_state })
            }
        }
        Some(owner_dep) => plan_existing_owner_action(
            &snapshot.tool_settings,
            owner_dep,
            owned_dep.is_some(),
            existing_legacy_row,
            target,
            &target_by_id,
            &effective_skills_dir,
            skill,
            &dest_path,
            disk_state,
            desired_mode,
            fallback,
            opts.force_overwrite_diverged,
        )?,
    };

    // Collect every project ID whose view shares this physical root (`R2-12`)
    // and every participating target ID for CAS fencing (`R2-09`).
    let mut affected_project_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(ref pid) = target.project_id {
        affected_project_ids.insert(pid.clone());
    }
    let mut fence_extra_ids: Vec<String> = sibling_deps.iter().map(|s| s.target_id.clone()).collect();
    for other in &all_targets {
        if other.id == target.id {
            continue;
        }
        let other_root = effective_target_skills_dir_from_settings(&snapshot.tool_settings, other);
        let shares_root = (!other_root.trim().is_empty()
            && skill_identity::same_physical_dir_root_non_waking(
                Path::new(&other_root),
                skills_root,
            ))
            || other.disabled_dir.as_deref().is_some_and(|d| {
                !d.trim().is_empty()
                    && skill_identity::same_physical_dir_root_non_waking(Path::new(d), skills_root)
            });
        if shares_root {
            fence_extra_ids.push(other.id.clone());
            if let Some(ref pid) = other.project_id {
                affected_project_ids.insert(pid.clone());
            }
        }
    }
    for sib in &sibling_deps {
        if let Some(sib_target) = target_by_id.get(sib.target_id.as_str()) {
            if let Some(ref pid) = sib_target.project_id {
                affected_project_ids.insert(pid.clone());
            }
        }
    }
    let fences = build_target_fences_from_snapshot(snapshot, true, &fence_extra_ids)?;

    Ok(UnifiedDeployPlan {
        effective_skills_dir,
        central_dir,
        relative_path,
        dest_path,
        desired_mode,
        fallback,
        owned_dep,
        sibling_deps,
        fences,
        affected_project_ids,
        already_current,
        disk_action,
        identity_warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn plan_existing_owner_action(
    tool_settings: &tool_adapters::GlobalToolSettingsSnapshot,
    owner_dep: &DeploymentRecord,
    target_owns_row: bool,
    existing_legacy_row: Option<&SkillTargetRecord>,
    target: &DeploymentTargetRecord,
    target_by_id: &HashMap<&str, &DeploymentTargetRecord>,
    effective_skills_dir: &str,
    skill: &SkillRecord,
    dest_path: &Path,
    disk_state: sync_engine::TargetState,
    desired_mode: sync_engine::SyncMode,
    fallback: sync_engine::LinkFallback,
    force_overwrite_diverged: bool,
) -> Result<(bool, DeployDiskAction), AppError> {
    let legacy_matches_current = |expected_mode: &str| -> bool {
        if target.kind != TargetKind::GlobalAgent {
            return true;
        }
        existing_legacy_row.is_some_and(|row| {
            row.mode == expected_mode
                && row.status == "ok"
                && target_registry::same_platform_path(
                    &row.target_path,
                    &dest_path.to_string_lossy(),
                )
        })
    };

    if owner_dep.mode == "copy" {
        let owner_target = if owner_dep.target_id == target.id {
            let mut adjusted = target.clone();
            adjusted.skills_dir = effective_skills_dir.to_string();
            adjusted
        } else {
            target_by_id
                .get(owner_dep.target_id.as_str())
                .map(|rec| (*rec).clone())
                .unwrap_or_else(|| target.clone())
        };
        let owner_root = effective_target_skills_dir_from_settings(tool_settings, &owner_target);
        let observed = target_sync::observe_deployment_for_deploy(
            owner_dep,
            &owner_target,
            skill,
            Some(("skills_dir", &owner_root)),
        )
        .map_err(|e| AppError::io(format!("{e:#}")))?;

        match observed.status.state {
            TargetSyncState::ForeignReplaced | TargetSyncState::LinkedInSync => {
                return Err(conflict_single(
                    dest_path,
                    "disk entry no longer matches recorded copy deployment",
                    format!(
                        "Refusing to overwrite '{}': disk entry was replaced by a foreign link or file",
                        dest_path.display()
                    ),
                ));
            }
            TargetSyncState::TargetEdited
            | TargetSyncState::Diverged
            | TargetSyncState::DivergedNoBase
                if !force_overwrite_diverged =>
            {
                return Err(conflict_single(
                    dest_path,
                    format!(
                        "copy deployment has unpushed target edits ({})",
                        observed.status.state.as_str()
                    ),
                    format!(
                        "Refusing to overwrite '{}' ({}) without force_overwrite_diverged: target copy has unpushed edits",
                        dest_path.display(),
                        observed.status.state.as_str()
                    ),
                ));
            }
            _ => {}
        }

        let center_obs = observed
            .center_obs
            .ok_or_else(|| AppError::io("central library observation missing"))?;
        let target_obs = observed.target_obs;

        // Unconditional protected-entry guard (nested `.git`, symlinks, junctions,
        // FIFOs/devices) — NEVER bypassed by `force_overwrite_diverged` (`CODEX-W8-W1-2`).
        center_obs
            .ensure_no_protected("Deploy skill to target (library)", &observed.central_dir)
            .map_err(|e| conflict_single(&observed.central_dir, "protected entries", format!("{e:#}")))?;
        if let Some(ref t_obs) = target_obs {
            t_obs
                .ensure_no_protected("Deploy skill to target (target)", dest_path)
                .map_err(|e| conflict_single(dest_path, "protected entries", format!("{e:#}")))?;
        }

        if desired_mode == sync_engine::SyncMode::Symlink {
            if let Some(ref t_obs) = target_obs {
                if t_obs.has_local_only_files() && !force_overwrite_diverged {
                    return Err(conflict_single(
                        dest_path,
                        format!(
                            "target-only ignored files ({}) would be lost by symlink conversion",
                            t_obs.local_only_files.join(", ")
                        ),
                        format!(
                            "Refusing to convert '{}' to a symlink: target contains target-only ignored files ({}) that replacing with a symlink would destroy",
                            dest_path.display(),
                            t_obs.local_only_files.join(", ")
                        ),
                    ));
                }
            }
            return Ok((
                false,
                DeployDiskAction::ConvertCopyToSymlink {
                    center_obs,
                    target_obs,
                    base_tree: observed.base_tree,
                },
            ));
        }

        // `desired_mode == Copy`.
        if observed.status.state == TargetSyncState::InSync && observed.status.has_base_tree {
            if target_owns_row
                && owner_dep.enabled
                && owner_dep.status == "ok"
                && legacy_matches_current("copy")
            {
                return Ok((true, DeployDiskAction::NoOp));
            }
            return Ok((
                false,
                DeployDiskAction::AdoptExistingCopy {
                    existing_tree_oid: owner_dep.deployed_tree_oid.clone(),
                },
            ));
        }

        // Check if any target-only local file collides with an incoming library file (`CODEX-W8-W1-2`).
        if !force_overwrite_diverged {
            if let Some(ref t_obs) = target_obs {
                let incoming_folded: HashSet<String> = center_obs
                    .managed_manifest
                    .content
                    .iter()
                    .chain(center_obs.managed_manifest.ignores.iter())
                    .map(|f| safety::fold_name(&f.path))
                    .collect();
                let colliding: Vec<String> = t_obs
                    .local_only_files
                    .iter()
                    .filter(|rel| incoming_folded.contains(&safety::fold_name(rel)))
                    .cloned()
                    .collect();
                if !colliding.is_empty() {
                    return Err(conflict_single(
                        dest_path,
                        format!(
                            "incoming library files collide with target-only files ({})",
                            colliding.join(", ")
                        ),
                        format!(
                            "Refusing to refresh '{}': incoming library files would overwrite target-only files ({})",
                            dest_path.display(),
                            colliding.join(", ")
                        ),
                    ));
                }
            }
        }

        return Ok((
            false,
            DeployDiskAction::ReplaceCopy {
                center_obs,
                target_obs,
                base_tree: observed.base_tree,
            },
        ));
    }

    // Recorded symlink / junction deployment.
    match disk_state {
        sync_engine::TargetState::RealDir
        | sync_engine::TargetState::RealFile
        | sync_engine::TargetState::ForeignLink => Err(conflict_single(
            dest_path,
            "does not match its recorded symlink deployment",
            format!(
                "Refusing to overwrite '{}': recorded symlink was replaced by a foreign entry",
                dest_path.display()
            ),
        )),
        sync_engine::TargetState::LinkToSource => {
            let skipped_junction = fallback == sync_engine::LinkFallback::Copy
                && sync_engine::entry_kind(dest_path)
                    .map_err(|e| AppError::io(format!("{e:#}")))?
                    == sync_engine::EntryKind::Junction;
            if !skipped_junction && desired_mode == sync_engine::SyncMode::Symlink {
                if target_owns_row
                    && owner_dep.enabled
                    && owner_dep.status == "ok"
                    && legacy_matches_current(&owner_dep.mode)
                {
                    Ok((true, DeployDiskAction::NoOp))
                } else {
                    Ok((false, DeployDiskAction::AdoptExistingLink))
                }
            } else {
                Ok((
                    false,
                    DeployDiskAction::FreshWrite {
                        prev_state: disk_state,
                    },
                ))
            }
        }
        sync_engine::TargetState::Absent => Ok((
            false,
            DeployDiskAction::FreshWrite {
                prev_state: sync_engine::TargetState::Absent,
            },
        )),
    }
}

/// RAII guard for generic symlink/fresh-copy replacements retaining any
/// previous on-disk entry until `finalize()` after SQLite commits.
struct GenericReplaceGuard {
    dest: PathBuf,
    backup: Option<(PathBuf, sync_engine::TargetState)>,
    placed_mode: sync_engine::SyncMode,
    published_dir_inv: Option<FullInventory>,
    published_link_identity: Option<(sync_engine::EntryKind, PathBuf)>,
    finalized: bool,
}

impl GenericReplaceGuard {
    fn finalize(mut self) {
        self.finalized = true;
        if let Some((backup_path, prev_state)) = self.backup.take() {
            if let Err(err) = sync_engine::remove_classified_target(&backup_path, prev_state) {
                log::warn!(
                    "Deploy succeeded, but previous backup {} could not be removed: {err}",
                    backup_path.display()
                );
            }
        }
    }

    fn rollback(mut self) -> anyhow::Result<()> {
        if self.finalized {
            return Ok(());
        }
        self.finalized = true;
        rollback_generic_publication(
            &self.dest,
            self.backup.take(),
            self.placed_mode,
            self.published_dir_inv.as_ref(),
            self.published_link_identity.as_ref(),
        )
    }
}

impl Drop for GenericReplaceGuard {
    fn drop(&mut self) {
        if !self.finalized {
            self.finalized = true;
            if let Err(err) = rollback_generic_publication(
                &self.dest,
                self.backup.take(),
                self.placed_mode,
                self.published_dir_inv.as_ref(),
                self.published_link_identity.as_ref(),
            ) {
                log::error!("Deploy publication rollback failed: {err:#}");
            }
        }
    }
}

/// Deferred two-phase publication handle that retains any previous on-disk
/// entry as a sibling backup until `finalize()` is called AFTER `baselines.git`
/// pinning and the single SQLite commit transaction succeed (`CODEX-W8-W1-5`).
enum CommittedTargetPublication {
    None,
    DirSwap(CommittedDirSwap),
    SymlinkSwap(CommittedSymlinkSwap),
    GenericReplace(GenericReplaceGuard),
}

impl CommittedTargetPublication {
    fn finalize(self) {
        match self {
            Self::None => {}
            Self::DirSwap(swap) => swap.finalize(),
            Self::SymlinkSwap(swap) => swap.finalize(),
            Self::GenericReplace(guard) => guard.finalize(),
        }
    }

    fn rollback(self) -> anyhow::Result<()> {
        match self {
            Self::None => Ok(()),
            Self::DirSwap(swap) => swap.rollback(),
            Self::SymlinkSwap(swap) => swap.rollback(),
            Self::GenericReplace(guard) => guard.rollback(),
        }
    }
}

fn park_generic_backup(dest: &Path, backup_path: &Path) -> PathBuf {
    safety::park_recovery_dir(
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("skill"),
        backup_path,
        "deploy-recovery",
        "pre-deploy",
    )
}

fn rollback_generic_publication(
    dest: &Path,
    backup: Option<(PathBuf, sync_engine::TargetState)>,
    placed_mode: sync_engine::SyncMode,
    published_dir_inv: Option<&FullInventory>,
    published_link_identity: Option<&(sync_engine::EntryKind, PathBuf)>,
) -> anyhow::Result<()> {
    file_watcher::mute_self_writes(dest);
    let current_kind = sync_engine::entry_kind(dest)?;
    match (placed_mode, current_kind) {
        (
            sync_engine::SyncMode::Symlink,
            sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction,
        ) => {
            // Verify exact link kind + raw link target before unlinking (`R2-06`).
            let current_target = std::fs::read_link(dest).ok();
            let matches_published = published_link_identity.is_some_and(
                |(expected_kind, expected_target)| {
                    *expected_kind == current_kind
                        && current_target.as_ref() == Some(expected_target)
                },
            );
            if !matches_published {
                if let Some((backup_path, _)) = backup {
                    let preserved = park_generic_backup(dest, &backup_path);
                    anyhow::bail!(
                        "Deploy rollback preserved externally changed link at {} in place; prior entry saved at {}",
                        dest.display(),
                        preserved.display()
                    );
                }
                anyhow::bail!(
                    "Deploy rollback preserved externally changed link at {} in place",
                    dest.display()
                );
            }
            if let Err(err) =
                sync_engine::remove_classified_target(dest, sync_engine::TargetState::LinkToSource)
            {
                if let Some((backup_path, _)) = backup {
                    let preserved = park_generic_backup(dest, &backup_path);
                    anyhow::bail!(
                        "Deploy rollback could not unlink {} ({err}); prior entry saved at {}",
                        dest.display(),
                        preserved.display()
                    );
                }
                return Err(err);
            }
        }
        (sync_engine::SyncMode::Copy, sync_engine::EntryKind::Other) => {
            if let Some(expected_inv) = published_dir_inv {
                let matches = FullInventory::capture(dest)
                    .map(|live| live == *expected_inv)
                    .unwrap_or(false);
                if !matches {
                    if let Some((backup_path, _)) = backup {
                        let preserved = park_generic_backup(dest, &backup_path);
                        anyhow::bail!(
                            "Deploy rollback preserved modified {} in place; prior entry saved at {}",
                            dest.display(),
                            preserved.display()
                        );
                    }
                    anyhow::bail!(
                        "Deploy rollback preserved externally modified newly placed {}",
                        dest.display()
                    );
                }
            }
            if let Err(err) = std::fs::remove_dir_all(dest) {
                if let Some((backup_path, _)) = backup {
                    let preserved = park_generic_backup(dest, &backup_path);
                    anyhow::bail!(
                        "Deploy rollback could not remove {} ({err}); prior entry saved at {}",
                        dest.display(),
                        preserved.display()
                    );
                }
                return Err(err.into());
            }
        }
        (_, sync_engine::EntryKind::Absent) => {}
        (_, other) => {
            if let Some((backup_path, _)) = backup {
                let preserved = park_generic_backup(dest, &backup_path);
                anyhow::bail!(
                    "Deploy rollback refused to remove unexpected entry kind {:?} at {}; prior entry saved at {}",
                    other,
                    dest.display(),
                    preserved.display()
                );
            }
            anyhow::bail!(
                "Deploy rollback refused to remove unexpected entry kind {:?} at {}",
                other,
                dest.display()
            );
        }
    }

    if let Some((backup_path, _)) = backup {
        file_watcher::mute_self_writes(&backup_path);
        // Restore prior backup ONLY into a vacant destination slot (`R2-06`).
        if let Err(err) = sync_engine::rename_noreplace(&backup_path, dest) {
            let preserved = park_generic_backup(dest, &backup_path);
            anyhow::bail!(
                "Deploy rollback could not restore {} into vacant slot ({err}); prior entry saved at {}",
                dest.display(),
                preserved.display()
            );
        }
    }
    Ok(())
}

fn publish_copy_replacement(
    central_dir: &Path,
    dest_path: &Path,
    target_root: &Path,
    relative_path: &str,
    center_obs: &ObservedSkillDir,
    target_obs: Option<&ObservedSkillDir>,
    base_tree: Option<&DeploymentTreeData>,
    force_overwrite_diverged: bool,
) -> Result<(CommittedTargetPublication, Option<String>), AppError> {
    let live_central_inv =
        FullInventory::capture(central_dir).map_err(|e| AppError::io(format!("{e:#}")))?;
    if live_central_inv != center_obs.inventory {
        return Err(AppError::io(format!(
            "Deploy stopped: library directory {} changed externally while staging; retry",
            central_dir.display()
        )));
    }

    safety::ensure_no_symlink_ancestors(target_root, relative_path)
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;
    if let Some(parent) = dest_path.parent() {
        file_watcher::mute_self_writes(parent);
        std::fs::create_dir_all(parent).map_err(|e| AppError::io(format!("{e:#}")))?;
    }

    let stage =
        StagedTargetSync::new_sibling(dest_path).map_err(|e| AppError::io(format!("{e:#}")))?;
    let staged = stage.contents();
    center_obs
        .write_managed_to(&staged)
        .map_err(|e| AppError::io(format!("{e:#}")))?;

    // Snapshot managed tree BEFORE carrying over target-side local-only files so
    // secrets/notes never leak into `baselines.git`.
    let tree_oid = if can_use_base_store() {
        Some(
            baseline::write_deployment_tree_from_entries(&center_obs.managed_tree_entries())
                .map_err(|e| AppError::io(format!("{e:#}")))?,
        )
    } else {
        None
    };

    if let Some(t_obs) = target_obs {
        safety::carry_over_local_only_files(dest_path, &staged, &t_obs.local_only_files)
            .map_err(|e| AppError::io(format!("{e:#}")))?;
        safety::preserve_shared_dir_modes(dest_path, &staged)
            .map_err(|e| AppError::io(format!("{e:#}")))?;
        if !force_overwrite_diverged {
            let base_ignores = base_tree.map(target_sync::ignore_files_from_tree);
            let base_content = base_tree.map(|t| t.content_manifest.as_slice());
            ensure_replacement_keeps_local_only(
                "Deploy skill to target",
                dest_path,
                &staged,
                base_ignores.as_deref(),
                base_content,
                CheckFiles::ReplacedOrDeleted,
            )
            .map_err(|e| conflict_single(dest_path, "local-only file conflict", format!("{e:#}")))?;
        }

        let committed = safety::swap_dir_checked_deferred(
            &staged,
            dest_path,
            &t_obs.inventory,
            "Deploy skill to target",
        )
        .map_err(|e| AppError::io(format!("{e:#}")))?;
        drop(stage);
        Ok((CommittedTargetPublication::DirSwap(committed), tree_oid))
    } else {
        let committed =
            safety::place_new_dir_checked_deferred(&staged, dest_path, "Deploy skill to target")
                .map_err(|e| AppError::io(format!("{e:#}")))?;
        drop(stage);
        Ok((CommittedTargetPublication::DirSwap(committed), tree_oid))
    }
}

fn publish_fresh_entry(
    central_dir: &Path,
    dest_path: &Path,
    target_root: &Path,
    relative_path: &str,
    desired_mode: sync_engine::SyncMode,
    fallback: sync_engine::LinkFallback,
    prev_state: sync_engine::TargetState,
) -> Result<(CommittedTargetPublication, sync_engine::SyncMode, Option<String>), AppError> {
    safety::ensure_no_symlink_ancestors(target_root, relative_path)
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;
    if let Some(parent) = dest_path.parent() {
        file_watcher::mute_self_writes(parent);
        std::fs::create_dir_all(parent).map_err(|e| AppError::io(format!("{e:#}")))?;
    }

    if desired_mode == sync_engine::SyncMode::Symlink {
        let staged_link = skill_placement::staged_sibling(dest_path);
        file_watcher::mute_self_writes(&staged_link);
        if sync_engine::create_dir_link_only(central_dir, &staged_link, fallback).is_ok() {
            let published_link_identity = match (
                sync_engine::entry_kind(&staged_link),
                std::fs::read_link(&staged_link),
            ) {
                (Ok(kind), Ok(target)) => Some((kind, target)),
                _ => None,
            };
            let backup = if prev_state != sync_engine::TargetState::Absent {
                let bak = safety::backup_sibling(dest_path);
                file_watcher::mute_self_writes(&bak);
                file_watcher::mute_self_writes(dest_path);
                if let Err(err) = sync_engine::rename_with_retry(dest_path, &bak) {
                    let _ = sync_engine::remove_target(&staged_link);
                    return Err(AppError::io(format!(
                        "Failed to set aside {}: {err}",
                        dest_path.display()
                    )));
                }
                Some((bak, prev_state))
            } else {
                None
            };
            file_watcher::mute_self_writes(dest_path);
            if let Err(err) = sync_engine::rename_noreplace(&staged_link, dest_path) {
                let _ = sync_engine::remove_target(&staged_link);
                let mut restore_note = String::new();
                if let Some((ref bak, _)) = backup {
                    if let Err(rb_err) = sync_engine::rename_noreplace(bak, dest_path) {
                        let preserved = park_generic_backup(dest_path, bak);
                        restore_note = format!(
                            " (restore failed: {rb_err}; prior entry preserved at {})",
                            preserved.display()
                        );
                    }
                }
                return Err(AppError::io(format!(
                    "Failed to place symlink at {}: {err}{restore_note}",
                    dest_path.display()
                )));
            }
            return Ok((
                CommittedTargetPublication::GenericReplace(GenericReplaceGuard {
                    dest: dest_path.to_path_buf(),
                    backup,
                    placed_mode: sync_engine::SyncMode::Symlink,
                    published_dir_inv: None,
                    published_link_identity,
                    finalized: false,
                }),
                sync_engine::SyncMode::Symlink,
                None,
            ));
        }
        let _ = sync_engine::remove_target(&staged_link);
        // Symlink/junction creation unavailable on this host: degrade cleanly to Copy.
    }

    let center_obs =
        ObservedSkillDir::capture(central_dir, None).map_err(|e| AppError::io(format!("{e:#}")))?;
    center_obs
        .ensure_no_protected("Deploy skill to target (library)", central_dir)
        .map_err(|e| conflict_single(central_dir, "protected entries", format!("{e:#}")))?;

    let stage =
        StagedTargetSync::new_sibling(dest_path).map_err(|e| AppError::io(format!("{e:#}")))?;
    let staged = stage.contents();
    center_obs
        .write_managed_to(&staged)
        .map_err(|e| AppError::io(format!("{e:#}")))?;

    let tree_oid = if can_use_base_store() {
        Some(
            baseline::write_deployment_tree_from_entries(&center_obs.managed_tree_entries())
                .map_err(|e| AppError::io(format!("{e:#}")))?,
        )
    } else {
        None
    };

    if prev_state == sync_engine::TargetState::Absent {
        let committed =
            safety::place_new_dir_checked_deferred(&staged, dest_path, "Deploy skill to target")
                .map_err(|e| AppError::io(format!("{e:#}")))?;
        drop(stage);
        return Ok((
            CommittedTargetPublication::DirSwap(committed),
            sync_engine::SyncMode::Copy,
            tree_oid,
        ));
    }

    let published_inv =
        FullInventory::capture(&staged).map_err(|e| AppError::io(format!("{e:#}")))?;
    let bak = safety::backup_sibling(dest_path);
    file_watcher::mute_self_writes(&bak);
    file_watcher::mute_self_writes(dest_path);
    sync_engine::rename_with_retry(dest_path, &bak).map_err(|e| {
        AppError::io(format!(
            "Failed to set aside {}: {e}",
            dest_path.display()
        ))
    })?;
    if let Err(err) = sync_engine::rename_noreplace(&staged, dest_path) {
        let mut restore_note = String::new();
        if let Err(rb_err) = sync_engine::rename_noreplace(&bak, dest_path) {
            let preserved = park_generic_backup(dest_path, &bak);
            restore_note = format!(
                " (restore failed: {rb_err}; prior entry preserved at {})",
                preserved.display()
            );
        }
        return Err(AppError::io(format!(
            "Failed to place copy at {}: {err}{restore_note}",
            dest_path.display()
        )));
    }
    drop(stage);
    Ok((
        CommittedTargetPublication::GenericReplace(GenericReplaceGuard {
            dest: dest_path.to_path_buf(),
            backup: Some((bak, prev_state)),
            placed_mode: sync_engine::SyncMode::Copy,
            published_dir_inv: Some(published_inv),
            published_link_identity: None,
            finalized: false,
        }),
        sync_engine::SyncMode::Copy,
        tree_oid,
    ))
}

#[cfg(test)]
std::thread_local! {
    static TEST_AFTER_DEPLOY_PUBLISH_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&Path)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct AfterDeployPublishHookGuard {
    prev: Option<Box<dyn FnMut(&Path)>>,
}

#[cfg(test)]
impl AfterDeployPublishHookGuard {
    fn set<F: FnMut(&Path) + 'static>(f: F) -> Self {
        let prev = TEST_AFTER_DEPLOY_PUBLISH_HOOK
            .with(|slot| std::mem::replace(&mut *slot.borrow_mut(), Some(Box::new(f))));
        Self { prev }
    }
}

#[cfg(test)]
impl Drop for AfterDeployPublishHookGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        TEST_AFTER_DEPLOY_PUBLISH_HOOK.with(|slot| *slot.borrow_mut() = prev);
    }
}

fn execute_deploy_plan(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    is_unseeded_shared: bool,
    opts: &TargetDeployOptions,
    plan: UnifiedDeployPlan,
) -> Result<TargetDeployOutcome, AppError> {
    let case_insensitive = target_registry::dir_uses_case_insensitive_fs(&plan.effective_skills_dir);

    if plan.already_current {
        // Reconcile any stale non-`ExternalOwned` inbox observations even when
        // disk & deployment row are already current, while enforcing the CAS fence (`R2-09`).
        let mut fence_conflict: Option<String> = None;
        let tx_res = store.in_write_transaction(|conn| {
            if let Err(msg) = verify_target_fences_in_conn(conn, &plan.fences)? {
                fence_conflict = Some(msg.clone());
                return Err(anyhow_to_rusqlite(anyhow::anyhow!(msg)));
            }
            retire_stale_target_entries_in_conn(
                conn,
                target,
                Path::new(&plan.effective_skills_dir),
                &plan.relative_path,
                case_insensitive,
            )?;
            Ok(())
        });
        if let Err(err) = tx_res {
            if let Some(msg) = fence_conflict {
                return Err(conflict_single(&plan.dest_path, "target changed concurrently", msg));
            }
            return Err(AppError::db(err));
        }

        let existing = plan.owned_dep.as_ref();
        return Ok(TargetDeployOutcome {
            ok: true,
            dry_run: false,
            changed: false,
            skill_id: skill.id.clone(),
            skill_name: skill.name.clone(),
            target_id: target.id.clone(),
            target_display_name: target.display_name.clone(),
            target_kind: target.kind,
            deployment_id: existing.map(|d| d.id.clone()),
            relative_path: plan.relative_path,
            target_path: plan.dest_path.to_string_lossy().to_string(),
            mode: existing
                .map(|d| d.mode.clone())
                .unwrap_or_else(|| plan.desired_mode.as_str().to_string()),
            deployed_tree_oid: existing.and_then(|d| d.deployed_tree_oid.clone()),
            identity_warnings: plan.identity_warnings,
        });
    }

    // Fail fast BEFORE mutating disk when target settings changed between locked
    // reload/planning and execution (`R2-09`); Phase 3 repeats the same CAS check
    // atomically inside `in_write_transaction` to catch concurrent changes during
    // Phase 1 publication.
    if let Some(msg) = verify_target_fences_read_only(store, &plan.fences)? {
        return Err(conflict_single(
            &plan.dest_path,
            "target changed concurrently",
            msg,
        ));
    }

    let target_root = Path::new(&plan.effective_skills_dir);
    let _cache_invalidation = skill_identity::PhysicalPathMutationInvalidator::new(&plan.dest_path);
    let (publication, actual_mode, tree_oid) = match plan.disk_action {
        DeployDiskAction::NoOp => unreachable!("handled above"),
        DeployDiskAction::AdoptExistingLink => (
            CommittedTargetPublication::None,
            sync_engine::SyncMode::Symlink,
            None,
        ),
        DeployDiskAction::AdoptExistingCopy { existing_tree_oid } => {
            let resolved_oid = match existing_tree_oid {
                Some(oid) => Some(oid),
                None if can_use_base_store() => Some(
                    baseline::write_managed_deployment_tree(&plan.dest_path)
                        .map_err(|e| AppError::io(format!("{e:#}")))?,
                ),
                None => None,
            };
            (
                CommittedTargetPublication::None,
                sync_engine::SyncMode::Copy,
                resolved_oid,
            )
        }
        DeployDiskAction::ReplaceCopy {
            center_obs,
            target_obs,
            base_tree,
        } => {
            let (pub_guard, oid) = publish_copy_replacement(
                &plan.central_dir,
                &plan.dest_path,
                target_root,
                &plan.relative_path,
                &center_obs,
                target_obs.as_ref(),
                base_tree.as_ref(),
                opts.force_overwrite_diverged,
            )?;
            (pub_guard, sync_engine::SyncMode::Copy, oid)
        }
        DeployDiskAction::ConvertCopyToSymlink {
            center_obs,
            target_obs,
            base_tree,
        } => match target_obs {
            Some(ref t_obs) => match safety::swap_dir_with_symlink_deferred(
                &plan.central_dir,
                &plan.dest_path,
                &t_obs.inventory,
                plan.fallback,
            ) {
                Ok(swap) => (
                    CommittedTargetPublication::SymlinkSwap(swap),
                    sync_engine::SyncMode::Symlink,
                    None,
                ),
                Err(_) => {
                    // Symlink/junction unavailable on host; fall back safely to copy refresh.
                    let (pub_guard, oid) = publish_copy_replacement(
                        &plan.central_dir,
                        &plan.dest_path,
                        target_root,
                        &plan.relative_path,
                        &center_obs,
                        Some(t_obs),
                        base_tree.as_ref(),
                        opts.force_overwrite_diverged,
                    )?;
                    (pub_guard, sync_engine::SyncMode::Copy, oid)
                }
            },
            None => publish_fresh_entry(
                &plan.central_dir,
                &plan.dest_path,
                target_root,
                &plan.relative_path,
                sync_engine::SyncMode::Symlink,
                plan.fallback,
                sync_engine::TargetState::Absent,
            )?,
        },
        DeployDiskAction::FreshWrite { prev_state } => publish_fresh_entry(
            &plan.central_dir,
            &plan.dest_path,
            target_root,
            &plan.relative_path,
            plan.desired_mode,
            plan.fallback,
            prev_state,
        )?,
    };

    #[cfg(test)]
    TEST_AFTER_DEPLOY_PUBLISH_HOOK.with(|slot| {
        if let Some(ref mut hook) = *slot.borrow_mut() {
            hook(&plan.dest_path);
        }
    });

    let deployment_id = plan
        .owned_dep
        .as_ref()
        .map(|d| d.id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let now = chrono::Utc::now().timestamp_millis();
    let source_hash = content_hash::hash_directory(&plan.central_dir)
        .ok()
        .or_else(|| skill.content_hash.clone());

    // Phase 2: pin `baselines.git` refs for primary AND all same-skill sibling readers.
    let mut ref_pins: Vec<(String, CommittedRefPin)> = Vec::new();
    if actual_mode == sync_engine::SyncMode::Copy {
        if let Some(oid) = tree_oid.as_deref() {
            let mut pin_ids: Vec<String> = vec![deployment_id.clone()];
            for sib in &plan.sibling_deps {
                if !pin_ids.contains(&sib.id) {
                    pin_ids.push(sib.id.clone());
                }
            }
            for pid in pin_ids {
                match CommittedRefPin::pin(&pid, oid) {
                    Ok(pin) => ref_pins.push((pid, pin)),
                    Err(err) => {
                        let mut rb_notes = Vec::new();
                        for (prev_id, prev_pin) in ref_pins {
                            if let Err(rb_err) = prev_pin.rollback() {
                                rb_notes.push(format!("pin '{prev_id}': {rb_err:#}"));
                            }
                        }
                        if let Err(rb_err) = publication.rollback() {
                            rb_notes.push(format!("{rb_err:#}"));
                        }
                        return Err(attach_rollback_notes(
                            AppError::io(format!("{err:#}")),
                            rb_notes,
                        ));
                    }
                }
            }
        }
    }

    let primary_record = DeploymentRecord {
        id: deployment_id.clone(),
        skill_id: skill.id.clone(),
        target_id: target.id.clone(),
        relative_path: plan.relative_path.clone(),
        target_path: plan.dest_path.to_string_lossy().to_string(),
        mode: actual_mode.as_str().to_string(),
        enabled: true,
        status: "ok".to_string(),
        synced_at: Some(now),
        last_error: None,
        source_hash: source_hash.clone(),
        deployed_tree_oid: if actual_mode == sync_engine::SyncMode::Copy {
            tree_oid.clone()
        } else {
            None
        },
    };

    // Phase 3: single atomic SQLite commit transaction (`CODEX-W8-W1-5`,
    // `R2-08`, `R2-09`, `R2-10`, `R2-12`).
    let mut fence_conflict: Option<String> = None;
    let db_result = store.in_write_transaction(|conn| {
        if let Err(msg) = verify_target_fences_in_conn(conn, &plan.fences)? {
            fence_conflict = Some(msg.clone());
            return Err(anyhow_to_rusqlite(anyhow::anyhow!(msg)));
        }

        if is_unseeded_shared {
            target_registry::upsert_deployment_target_in_conn(conn, target)?;
        }

        let saved = target_registry::upsert_deployment_in_conn(conn, &primary_record, true)
            .map_err(anyhow_to_rusqlite)?;

        if target.kind == TargetKind::GlobalAgent && target.instance_key.is_none() {
            conn.execute(
                "INSERT OR REPLACE INTO skill_targets (
                    id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    saved.id,
                    saved.skill_id,
                    target.agent_key,
                    saved.target_path,
                    saved.mode,
                    saved.status,
                    saved.synced_at,
                    saved.last_error,
                    saved.source_hash,
                ],
            )?;
        }

        // Synchronize sibling physical readers sharing this slot (`CODEX-W8-W1-3`, `R2-08`).
        for sib in &plan.sibling_deps {
            let updated_sib = DeploymentRecord {
                mode: saved.mode.clone(),
                status: "ok".to_string(),
                synced_at: Some(now),
                last_error: None,
                source_hash: source_hash.clone(),
                deployed_tree_oid: saved.deployed_tree_oid.clone(),
                ..sib.clone()
            };
            let saved_sib = target_registry::upsert_deployment_in_conn(conn, &updated_sib, true)
                .map_err(anyhow_to_rusqlite)?;

            if let Some(sib_target) =
                target_registry::get_deployment_target_in_conn(conn, &saved_sib.target_id)?
            {
                if sib_target.kind == TargetKind::GlobalAgent && sib_target.instance_key.is_none() {
                    conn.execute(
                        "UPDATE skill_targets
                         SET mode = ?1, status = 'ok', synced_at = ?2, last_error = NULL, source_hash = ?3
                         WHERE skill_id = ?4 AND tool = ?5 AND target_path = ?6",
                        params![
                            saved_sib.mode,
                            now,
                            source_hash,
                            saved_sib.skill_id,
                            sib_target.agent_key,
                            saved_sib.target_path,
                        ],
                    )?;
                }
            }
        }

        // Retire non-`ExternalOwned` target_entries for this slot (`CODEX-W8-W1-8`).
        retire_stale_target_entries_in_conn(
            conn,
            target,
            Path::new(&plan.effective_skills_dir),
            &plan.relative_path,
            case_insensitive,
        )?;

        // Advance `project_reconcile_epoch:<project_id>` exactly once per physically
        // affected project reader (`R2-12`).
        for project_id in &plan.affected_project_ids {
            crate::commands::projects::bump_project_reconcile_epoch_in_conn(conn, project_id)?;
        }

        Ok(saved)
    });

    let saved = match db_result {
        Ok(res) => res,
        Err(err) => {
            let mut rb_notes = Vec::new();
            for (pid, pin) in ref_pins {
                if let Err(rb_err) = pin.rollback() {
                    rb_notes.push(format!("pin '{pid}': {rb_err:#}"));
                }
            }
            if let Err(rb_err) = publication.rollback() {
                rb_notes.push(format!("{rb_err:#}"));
            }
            let base_err = if let Some(msg) = fence_conflict {
                conflict_single(&plan.dest_path, "target changed concurrently", msg)
            } else {
                AppError::db(err)
            };
            return Err(attach_rollback_notes(base_err, rb_notes));
        }
    };

    // Phase 4: finalize pins and disk backup under `RepoLock`.
    if actual_mode == sync_engine::SyncMode::Copy {
        for (pid, pin) in ref_pins {
            if pid == deployment_id && saved.id != deployment_id {
                let _ = pin.rollback();
                if let Some(oid) = tree_oid.as_deref() {
                    let _ = baseline::pin_deployment_tree(&saved.id, oid);
                }
            } else {
                pin.finalize();
            }
        }
    } else if can_use_base_store() {
        baseline::forget_deployment_tree(&saved.id);
        for sib in &plan.sibling_deps {
            baseline::forget_deployment_tree(&sib.id);
        }
    }

    publication.finalize();

    Ok(TargetDeployOutcome {
        ok: true,
        dry_run: false,
        changed: true,
        skill_id: skill.id.clone(),
        skill_name: skill.name.clone(),
        target_id: target.id.clone(),
        target_display_name: target.display_name.clone(),
        target_kind: target.kind,
        deployment_id: Some(saved.id),
        relative_path: saved.relative_path,
        target_path: saved.target_path,
        mode: saved.mode,
        deployed_tree_oid: saved.deployed_tree_oid,
        identity_warnings: plan.identity_warnings,
    })
}

fn retire_stale_target_entries_in_conn(
    conn: &rusqlite::Connection,
    target: &DeploymentTargetRecord,
    skills_root: &Path,
    relative_path: &str,
    case_insensitive: bool,
) -> rusqlite::Result<()> {
    let entries = target_registry::list_target_entries_in_conn(conn, Some(&target.id))?;
    for entry in entries {
        if entry.user_disposition == UserDisposition::ExternalOwned {
            continue;
        }
        if target_registry::same_target_relative_path(
            Some(skills_root),
            &entry.relative_path,
            relative_path,
            case_insensitive,
        ) {
            target_registry::delete_target_entry_in_conn(conn, &entry.id)?;
        }
    }
    Ok(())
}

// ── unified undeploy planning & execution ──

enum ObservedSlotIdentity {
    Copy(FullInventory),
    Link {
        kind: sync_engine::EntryKind,
        raw_target: PathBuf,
    },
    DiscardAllowed,
}

struct UndeployPlacementItem {
    dep_id: String,
    from_unified: bool,
    relative_path: String,
    dest_path: PathBuf,
    active_root: PathBuf,
    disk_state: sync_engine::TargetState,
    has_surviving_reader: bool,
    expected_identity: Option<ObservedSlotIdentity>,
}

struct UnifiedUndeployPlan {
    items: Vec<UndeployPlacementItem>,
    delete_legacy_tool: Option<String>,
    fences: Vec<PlannedTargetFence>,
    affected_project_ids: BTreeSet<String>,
}

fn resolve_undeploy_root<'a>(
    target: &'a DeploymentTargetRecord,
    effective_skills_dir: &'a str,
    dep: &DeploymentRecord,
) -> (&'static str, &'a str) {
    if !dep.enabled {
        if let Some(ref disabled_dir) = target.disabled_dir {
            if !disabled_dir.trim().is_empty()
                && target_registry::strip_lexical_prefix(&dep.target_path, disabled_dir).is_some()
            {
                return ("disabled_dir", disabled_dir.as_str());
            }
        }
    }
    ("skills_dir", effective_skills_dir)
}

#[cfg(test)]
fn plan_target_undeploy(
    store: &SkillStore,
    skill: &SkillRecord,
    snapshot: &TargetPlanningSnapshot,
    opts: &TargetUndeployOptions,
) -> Result<Option<UnifiedUndeployPlan>, AppError> {
    plan_target_undeploy_filtered(store, skill, snapshot, None, opts)
}

fn plan_target_undeploy_filtered(
    store: &SkillStore,
    skill: &SkillRecord,
    snapshot: &TargetPlanningSnapshot,
    only_deployment_ids: Option<&[String]>,
    opts: &TargetUndeployOptions,
) -> Result<Option<UnifiedUndeployPlan>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            plan_target_undeploy_filtered_in_pass(store, skill, snapshot, only_deployment_ids, opts)
        })
    })
}

fn plan_target_undeploy_filtered_in_pass(
    store: &SkillStore,
    skill: &SkillRecord,
    snapshot: &TargetPlanningSnapshot,
    only_deployment_ids: Option<&[String]>,
    opts: &TargetUndeployOptions,
) -> Result<Option<UnifiedUndeployPlan>, AppError> {
    let target = &snapshot.target;
    let effective_skills_dir =
        preflight_and_resolve_target_skills_dir(&snapshot.tool_settings, target, true)?;
    let filter_set: Option<HashSet<&str>> =
        only_deployment_ids.map(|ids| ids.iter().map(String::as_str).collect());
    let mut matched_deps: Vec<DeploymentRecord> = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?
        .into_iter()
        .filter(|d| {
            d.skill_id == skill.id
                && filter_set
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(d.id.as_str()))
        })
        .collect();
    matched_deps.sort_by(|a, b| a.relative_path.cmp(&b.relative_path).then_with(|| a.id.cmp(&b.id)));

    let all_legacy_targets = store.get_all_targets().map_err(AppError::db)?;
    let legacy_for_tool: Option<&SkillTargetRecord> = if target.kind == TargetKind::GlobalAgent {
        all_legacy_targets
            .iter()
            .find(|t| t.skill_id == skill.id && t.tool == target.agent_key)
    } else {
        None
    };

    // Secondary legacy global targets (`target.instance_key.is_some()`) and
    // slot-filtered undeploys (`only_deployment_ids.is_some()`) NEVER fall back
    // to another root's legacy `skill_targets` row (`CODEX-W8-W1-4`, `CODEX-W9-W1-4`).
    let mut synthetic_legacy_dep: Option<DeploymentRecord> = None;
    if matched_deps.is_empty() {
        if only_deployment_ids.is_none()
            && target.kind == TargetKind::GlobalAgent
            && target.instance_key.is_none()
        {
            if let Some(leg) = legacy_for_tool {
                if target_registry::strip_lexical_prefix(&leg.target_path, &effective_skills_dir)
                    .is_some()
                {
                    let rel = target_registry::derive_relative_path(
                        &effective_skills_dir,
                        &leg.target_path,
                    );
                    synthetic_legacy_dep = Some(DeploymentRecord {
                        id: leg.id.clone(),
                        skill_id: leg.skill_id.clone(),
                        target_id: target.id.clone(),
                        relative_path: rel,
                        target_path: leg.target_path.clone(),
                        mode: leg.mode.clone(),
                        enabled: true,
                        status: leg.status.clone(),
                        synced_at: leg.synced_at,
                        last_error: leg.last_error.clone(),
                        source_hash: leg.source_hash.clone(),
                        deployed_tree_oid: None,
                    });
                }
            }
        }
        if synthetic_legacy_dep.is_none() {
            return Ok(None);
        }
    }

    let all_targets = snapshot.all_targets();
    let target_by_id: HashMap<&str, &DeploymentTargetRecord> = all_targets
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();
    let all_deployments = skill_identity::list_all_deployments_from_store(store)?;

    let removing_ids: HashSet<String> = matched_deps.iter().map(|d| d.id.clone()).collect();
    let removing_entries: Vec<(DeploymentRecord, bool)> = if let Some(leg_dep) = synthetic_legacy_dep
    {
        vec![(leg_dep, false)]
    } else {
        matched_deps.into_iter().map(|d| (d, true)).collect()
    };

    let other_global_remains = if target.kind == TargetKind::GlobalAgent {
        all_deployments.iter().any(|other| {
            !removing_ids.contains(&other.id)
                && other.skill_id == skill.id
                && (other.target_id != target.id || (only_deployment_ids.is_some() && other.enabled))
                && target_by_id.get(other.target_id.as_str()).is_some_and(|t| {
                    t.kind == TargetKind::GlobalAgent && t.agent_key == target.agent_key
                })
        })
    } else {
        false
    };

    // Scope legacy `skill_targets` deletion strictly to the matching placement
    // (`R2-07`, `R2-08`): never delete another global root's legacy projection.
    let delete_legacy_tool = if target.kind == TargetKind::GlobalAgent {
        match legacy_for_tool {
            Some(leg) => {
                let leg_path = Path::new(&leg.target_path);
                let matches_removed_path = removing_entries.iter().any(|(d, _)| {
                    skill_identity::same_physical_entry_non_waking(
                        Path::new(&d.target_path),
                        leg_path,
                    )
                });
                let leg_under_this_root =
                    target_registry::strip_lexical_prefix(&leg.target_path, &effective_skills_dir)
                        .is_some()
                        || leg_path.parent().is_some_and(|p| {
                            skill_identity::same_physical_dir_root_non_waking(
                                p,
                                Path::new(&effective_skills_dir),
                            )
                        });
                // In ID-filtered slot-exact mode (`only_deployment_ids.is_some()`),
                // restrict legacy `skill_targets` cleanup strictly to physical path
                // matches so an unrelated legacy slot at a different path survives
                // (`CODEX-W9-W1-4`).
                let allow_legacy_fallback = only_deployment_ids.is_none()
                    && target.instance_key.is_none()
                    && leg_under_this_root
                    && !other_global_remains;
                if matches_removed_path || allow_legacy_fallback {
                    Some(target.agent_key.clone())
                } else {
                    None
                }
            }
            None => None,
        }
    } else {
        None
    };

    let central_dir = PathBuf::from(&skill.central_path);
    let mut items = Vec::with_capacity(removing_entries.len());
    let mut affected_project_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(ref pid) = target.project_id {
        affected_project_ids.insert(pid.clone());
    }
    let mut fence_extra_ids: Vec<String> = Vec::new();

    for (dep, from_unified) in removing_entries {
        let (root_label, active_root_str) =
            resolve_undeploy_root(target, &effective_skills_dir, &dep);
        ensure_target_root_preflight(active_root_str)?;
        ensure_target_entry_ancestors_preflight(Path::new(&dep.target_path))?;

        let dest_path = safety::validated_target_path_under_root(
            &target.id,
            root_label,
            active_root_str,
            &dep.relative_path,
            &dep.target_path,
        )
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;

        // Unified cross-target survivor check across BOTH `deployments` and `skill_targets`
        // using volume-aware physical entry identity (`AGY-W8-W1-1`, `CODEX-W8-W1-3`, `R2-07`).
        let other_unified_survives = all_deployments.iter().any(|other| {
            !removing_ids.contains(&other.id)
                && skill_identity::same_physical_entry_non_waking(
                    Path::new(&other.target_path),
                    &dest_path,
                )
        });
        let other_legacy_survives = all_legacy_targets.iter().any(|other| {
            let excluded = delete_legacy_tool
                .as_deref()
                .is_some_and(|tool| other.skill_id == skill.id && other.tool == tool);
            !excluded
                && skill_identity::same_physical_entry_non_waking(
                    Path::new(&other.target_path),
                    &dest_path,
                )
        });
        let has_surviving_reader = other_unified_survives || other_legacy_survives;

        let disk_state = if has_surviving_reader {
            sync_engine::TargetState::Absent
        } else {
            classify_target_non_waking(&dest_path, Some(&central_dir))?
        };

        let expected_identity = if !has_surviving_reader
            && disk_state != sync_engine::TargetState::Absent
        {
            deployment_diagnostics::ensure_removal_preserves_central_library(
                &dest_path,
                Some(&central_dir),
            )
            .map_err(|e| {
                conflict_single(
                    &dest_path,
                    "overlaps central library storage",
                    format!("{e:#}"),
                )
            })?;

            // Cross-reader `ExternalOwned` / `VendorBundled` enforcement (`R2-11`).
            check_cross_reader_external_or_vendor_entries(
                store,
                &all_targets,
                &snapshot.tool_settings,
                &dest_path,
                skill,
                target,
                "undeploy",
            )?;

            // Vendor protection guard on undeploy across ALL target kinds (`CODEX-W8-W1-8`, `R2-05`).
            check_target_protection_guard(
                &effective_skills_dir,
                &target.display_name,
                &dep.relative_path,
                &dest_path,
                &central_dir,
                skill,
                "undeploy",
            )?;
            if active_root_str != effective_skills_dir {
                check_target_protection_guard(
                    active_root_str,
                    &target.display_name,
                    &dep.relative_path,
                    &dest_path,
                    &central_dir,
                    skill,
                    "undeploy",
                )?;
            }

            // Collect all physically sharing project readers whose directory view
            // changes when this item is removed from disk (`R2-12`).
            let active_root_path = Path::new(active_root_str);
            for other in &all_targets {
                if other.id == target.id {
                    continue;
                }
                let other_root =
                    effective_target_skills_dir_from_settings(&snapshot.tool_settings, other);
                let shares = (!other_root.trim().is_empty()
                    && skill_identity::same_physical_dir_root_non_waking(
                        Path::new(&other_root),
                        active_root_path,
                    ))
                    || other.disabled_dir.as_deref().is_some_and(|d| {
                        !d.trim().is_empty()
                            && skill_identity::same_physical_dir_root_non_waking(
                                Path::new(d),
                                active_root_path,
                            )
                    });
                if shares {
                    fence_extra_ids.push(other.id.clone());
                    if let Some(ref pid) = other.project_id {
                        affected_project_ids.insert(pid.clone());
                    }
                }
            }

            Some(verify_undeploy_disk_ownership(
                &dep,
                target,
                skill,
                &dest_path,
                root_label,
                active_root_str,
                disk_state,
                opts,
            )?)
        } else {
            None
        };

        items.push(UndeployPlacementItem {
            dep_id: dep.id,
            from_unified,
            relative_path: dep.relative_path,
            dest_path,
            active_root: PathBuf::from(active_root_str),
            disk_state,
            has_surviving_reader,
            expected_identity,
        });
    }

    let fences = build_target_fences_from_snapshot(snapshot, false, &fence_extra_ids)?;

    Ok(Some(UnifiedUndeployPlan {
        items,
        delete_legacy_tool,
        fences,
        affected_project_ids,
    }))
}

#[allow(clippy::too_many_arguments)]
fn verify_undeploy_disk_ownership(
    dep: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
    dest_path: &Path,
    root_label: &str,
    active_root: &str,
    disk_state: sync_engine::TargetState,
    opts: &TargetUndeployOptions,
) -> Result<ObservedSlotIdentity, AppError> {
    if dep.status == "foreign_replaced" {
        return Err(conflict_single(
            dest_path,
            "deployment is marked foreign_replaced",
            format!(
                "Refusing to remove '{}': deployment is marked foreign_replaced; use forget_deployment_db_only to drop the DB record without touching disk",
                dest_path.display()
            ),
        ));
    }

    if matches!(dep.mode.as_str(), "symlink" | "junction") {
        if disk_state != sync_engine::TargetState::LinkToSource {
            return Err(conflict_single(
                dest_path,
                "replaced by a foreign link or real entry",
                format!(
                    "Refusing to remove '{}': recorded symlink was replaced on disk; use forget_deployment_db_only to drop the DB record without touching disk",
                    dest_path.display()
                ),
            ));
        }
        let kind = sync_engine::entry_kind(dest_path).map_err(|e| AppError::io(format!("{e:#}")))?;
        let raw_target =
            std::fs::read_link(dest_path).map_err(|e| AppError::io(format!("{e:#}")))?;
        return Ok(ObservedSlotIdentity::Link { kind, raw_target });
    }

    // Copy deployment.
    if disk_state != sync_engine::TargetState::RealDir {
        return Err(conflict_single(
            dest_path,
            "recorded copy was replaced by a symlink or file",
            format!(
                "Refusing to remove '{}': recorded copy was replaced on disk; use forget_deployment_db_only to drop the DB record without touching disk",
                dest_path.display()
            ),
        ));
    }

    let observed = target_sync::observe_deployment_for_deploy(
        dep,
        target,
        skill,
        Some((root_label, active_root)),
    )
    .map_err(|e| AppError::io(format!("{e:#}")))?;

    let (target_inv, has_local_only, local_only_files, protected_entries) = match observed.target_obs
    {
        Some(obs) => (
            Some(obs.inventory),
            !obs.local_only_files.is_empty(),
            obs.local_only_files,
            obs.protected_entries,
        ),
        None => (None, false, Vec::new(), Vec::new()),
    };

    let has_unpushed_edits = matches!(
        observed.status.state,
        TargetSyncState::TargetEdited
            | TargetSyncState::Diverged
            | TargetSyncState::DivergedNoBase
    );
    if !opts.allow_discard_unpushed_copy_edits
        && (has_unpushed_edits || has_local_only || !protected_entries.is_empty())
    {
        let mut reasons = Vec::new();
        if has_unpushed_edits {
            reasons.push(format!(
                "unpushed copy edits ({})",
                observed.status.state.as_str()
            ));
        }
        if has_local_only {
            reasons.push(format!(
                "target-only ignored files ({})",
                local_only_files.join(", ")
            ));
        }
        if !protected_entries.is_empty() {
            reasons.push(format!(
                "protected entries ({})",
                protected_entries.join(", ")
            ));
        }
        let reason_text = reasons.join("; ");
        return Err(conflict_single_discardable_copy_edits(
            dest_path,
            reason_text.clone(),
            format!(
                "Refusing to undeploy '{}': {reason_text} (pass allow_discard_unpushed_copy_edits=true to discard)",
                dest_path.display()
            ),
        ));
    }

    if opts.allow_discard_unpushed_copy_edits {
        return Ok(ObservedSlotIdentity::DiscardAllowed);
    }

    let inv = match target_inv {
        Some(inv) => inv,
        None => FullInventory::capture(dest_path).map_err(|e| AppError::io(format!("{e:#}")))?,
    };
    Ok(ObservedSlotIdentity::Copy(inv))
}

fn park_undeploy_backup(dest: &Path, backup: &Path) -> PathBuf {
    safety::park_recovery_dir(
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("skill"),
        backup,
        "undeploy-recovery",
        "pre-undeploy",
    )
}

#[cfg(test)]
std::thread_local! {
    static TEST_AFTER_UNDEPLOY_SET_ASIDE_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&Path)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct AfterUndeploySetAsideHookGuard {
    prev: Option<Box<dyn FnMut(&Path)>>,
}

#[cfg(test)]
impl AfterUndeploySetAsideHookGuard {
    fn set<F: FnMut(&Path) + 'static>(f: F) -> Self {
        let prev = TEST_AFTER_UNDEPLOY_SET_ASIDE_HOOK
            .with(|slot| std::mem::replace(&mut *slot.borrow_mut(), Some(Box::new(f))));
        Self { prev }
    }
}

#[cfg(test)]
impl Drop for AfterUndeploySetAsideHookGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        TEST_AFTER_UNDEPLOY_SET_ASIDE_HOOK.with(|slot| *slot.borrow_mut() = prev);
    }
}

/// Set-aside backup guard for two-phase undeploy (`CODEX-W8-W1-5`, `R2-06`):
/// verifies the moved entry matches the planned `ObservedSlotIdentity` BEFORE
/// deleting SQLite rows or the backup, and restores `backup -> dest` only into
/// a vacant slot on mismatch or DB failure.
struct PendingUndeployRemoval {
    dest: PathBuf,
    backup: PathBuf,
    active_root: PathBuf,
    disk_state: sync_engine::TargetState,
    finalized: bool,
}

impl PendingUndeployRemoval {
    fn set_aside(
        dest: &Path,
        active_root: &Path,
        disk_state: sync_engine::TargetState,
        expected_identity: Option<&ObservedSlotIdentity>,
    ) -> Result<Self, AppError> {
        let _cache_invalidation = skill_identity::PhysicalPathMutationInvalidator::new(dest);
        let backup = safety::backup_sibling(dest);
        file_watcher::mute_self_writes(&backup);
        file_watcher::mute_self_writes(dest);
        sync_engine::rename_with_retry(dest, &backup).map_err(|e| {
            AppError::io(format!(
                "Failed to set aside {} for undeploy: {e}",
                dest.display()
            ))
        })?;

        #[cfg(test)]
        TEST_AFTER_UNDEPLOY_SET_ASIDE_HOOK.with(|slot| {
            if let Some(ref mut hook) = *slot.borrow_mut() {
                hook(dest);
            }
        });

        // Race-free post-set-aside verification (`R2-06`): catch any external
        // editor write or link replacement between planning and set-aside.
        let identity_matches = match expected_identity {
            Some(ObservedSlotIdentity::Copy(expected_inv)) => {
                FullInventory::capture(&backup)
                    .map(|live| live == *expected_inv)
                    .unwrap_or(false)
            }
            Some(ObservedSlotIdentity::Link { kind, raw_target }) => {
                sync_engine::entry_kind(&backup)
                    .map(|actual_kind| actual_kind == *kind)
                    .unwrap_or(false)
                    && std::fs::read_link(&backup)
                        .map(|actual_target| actual_target == *raw_target)
                        .unwrap_or(false)
            }
            Some(ObservedSlotIdentity::DiscardAllowed) | None => true,
        };

        if !identity_matches {
            // Restore ONLY into a vacant destination slot (`R2-06`).
            if let Err(restore_err) = sync_engine::rename_noreplace(&backup, dest) {
                let preserved = park_undeploy_backup(dest, &backup);
                let restore_detail = if restore_err.kind() == std::io::ErrorKind::AlreadyExists {
                    format!("destination is now occupied ({restore_err})")
                } else {
                    format!("could not restore exclusively into destination ({restore_err})")
                };
                return Err(conflict_single(
                    dest,
                    "changed externally after undeploy planning",
                    format!(
                        "Refusing to undeploy '{}': directory or link changed externally after planning and {restore_detail}; moved entry preserved at {}",
                        dest.display(),
                        preserved.display()
                    ),
                ));
            }
            return Err(conflict_single(
                dest,
                "changed externally after undeploy planning",
                format!(
                    "Refusing to undeploy '{}': directory or link changed externally after planning; restored in place without deleting",
                    dest.display()
                ),
            ));
        }

        Ok(Self {
            dest: dest.to_path_buf(),
            backup,
            active_root: active_root.to_path_buf(),
            disk_state,
            finalized: false,
        })
    }

    fn finalize(mut self) {
        self.finalized = true;
        file_watcher::mute_self_writes(&self.backup);
        if let Err(err) = sync_engine::remove_classified_target(&self.backup, self.disk_state) {
            log::warn!(
                "Undeploy committed for {}, but backup {} could not be removed: {err}",
                self.dest.display(),
                self.backup.display()
            );
        }
        prune_empty_parents_up_to(self.dest.parent(), &self.active_root);
    }

    fn rollback(mut self) -> Result<(), String> {
        let _cache_invalidation = skill_identity::PhysicalPathMutationInvalidator::new(&self.dest);
        self.finalized = true;
        file_watcher::mute_self_writes(&self.backup);
        file_watcher::mute_self_writes(&self.dest);
        if let Err(err) = sync_engine::rename_noreplace(&self.backup, &self.dest) {
            let preserved = park_undeploy_backup(&self.dest, &self.backup);
            let msg = format!(
                "undeploy rollback could not restore {} into vacant slot ({err}); original preserved at {}",
                self.dest.display(),
                preserved.display()
            );
            log::error!("{msg}");
            return Err(msg);
        }
        Ok(())
    }
}

impl Drop for PendingUndeployRemoval {
    fn drop(&mut self) {
        if !self.finalized {
            self.finalized = true;
            let _cache_invalidation =
                skill_identity::PhysicalPathMutationInvalidator::new(&self.dest);
            if let Err(err) = sync_engine::rename_noreplace(&self.backup, &self.dest) {
                let preserved = park_undeploy_backup(&self.dest, &self.backup);
                log::error!(
                    "PendingUndeployRemoval auto-rollback could not restore {} ({err}); preserved at {}",
                    self.dest.display(),
                    preserved.display()
                );
            }
        }
    }
}

fn prune_empty_parents_up_to(start: Option<&Path>, root: &Path) {
    let Ok(canon_root) = dunce::canonicalize(root) else {
        return;
    };
    let mut cursor = start.map(Path::to_path_buf);
    while let Some(dir) = cursor {
        let Ok(canon_dir) = dunce::canonicalize(&dir) else {
            break;
        };
        if canon_dir == canon_root || !canon_dir.starts_with(&canon_root) {
            break;
        }
        let mut cache_invalidation = skill_identity::PhysicalPathMutationInvalidator::new(&dir);
        if std::fs::remove_dir(&dir).is_err() {
            cache_invalidation.disarm();
            break;
        }
        drop(cache_invalidation);
        cursor = dir.parent().map(Path::to_path_buf);
    }
}

fn execute_undeploy_plan(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    plan: UnifiedUndeployPlan,
) -> Result<TargetUndeployOutcome, AppError> {
    // Fail fast BEFORE setting aside disk entries when target settings changed
    // between locked reload/planning and execution (`R2-09`); Phase 2 repeats
    // the same CAS check atomically inside `in_write_transaction`.
    if let Some(msg) = verify_target_fences_read_only(store, &plan.fences)? {
        let path = plan
            .items
            .first()
            .map(|i| i.dest_path.as_path())
            .unwrap_or_else(|| Path::new(&target.skills_dir));
        return Err(conflict_single(path, "target changed concurrently", msg));
    }

    // Phase 1: move every non-survivor disk entry aside and verify its exact
    // observed identity BEFORE running SQLite deletes (`R2-06`).
    let mut staged_removals: Vec<PendingUndeployRemoval> = Vec::new();
    for item in &plan.items {
        if !item.has_surviving_reader && item.disk_state != sync_engine::TargetState::Absent {
            match PendingUndeployRemoval::set_aside(
                &item.dest_path,
                &item.active_root,
                item.disk_state,
                item.expected_identity.as_ref(),
            ) {
                Ok(guard) => staged_removals.push(guard),
                Err(err) => {
                    let mut rb_notes = Vec::new();
                    for guard in staged_removals.into_iter().rev() {
                        if let Err(msg) = guard.rollback() {
                            rb_notes.push(msg);
                        }
                    }
                    return Err(attach_rollback_notes(err, rb_notes));
                }
            }
        }
    }

    // Phase 2: single atomic SQLite delete transaction (`CODEX-W8-W1-5`,
    // `R2-09`, `R2-10`, `R2-12`).
    let mut fence_conflict: Option<String> = None;
    let db_result = store.in_write_transaction(|conn| {
        if let Err(msg) = verify_target_fences_in_conn(conn, &plan.fences)? {
            fence_conflict = Some(msg.clone());
            return Err(anyhow_to_rusqlite(anyhow::anyhow!(msg)));
        }
        for item in &plan.items {
            if item.from_unified {
                conn.execute("DELETE FROM deployments WHERE id = ?1", params![item.dep_id])?;
            }
        }
        if let Some(ref tool) = plan.delete_legacy_tool {
            conn.execute(
                "DELETE FROM skill_targets WHERE skill_id = ?1 AND tool = ?2",
                params![skill.id, tool],
            )?;
        }
        target_registry::bump_target_mutation_epoch_in_conn(conn, &target.id)?;
        for project_id in &plan.affected_project_ids {
            crate::commands::projects::bump_project_reconcile_epoch_in_conn(conn, project_id)?;
        }
        Ok(())
    });

    if let Err(err) = db_result {
        let mut rb_notes = Vec::new();
        for guard in staged_removals.into_iter().rev() {
            if let Err(msg) = guard.rollback() {
                rb_notes.push(msg);
            }
        }
        let base_err = if let Some(msg) = fence_conflict {
            let path = plan
                .items
                .first()
                .map(|i| i.dest_path.as_path())
                .unwrap_or_else(|| Path::new(&target.skills_dir));
            conflict_single(path, "target changed concurrently", msg)
        } else {
            AppError::db(err)
        };
        return Err(attach_rollback_notes(base_err, rb_notes));
    }

    // Phase 3: finalize disk deletions, prune empty parents, forget refs.
    let removed_from_disk = !staged_removals.is_empty();
    for guard in staged_removals {
        guard.finalize();
    }
    if can_use_base_store() {
        for item in &plan.items {
            baseline::forget_deployment_tree(&item.dep_id);
        }
    }

    let first = &plan.items[0];
    Ok(TargetUndeployOutcome {
        ok: true,
        dry_run: false,
        changed: true,
        removed_from_disk,
        removed_db_record: true,
        skill_id: skill.id.clone(),
        skill_name: skill.name.clone(),
        target_id: target.id.clone(),
        target_display_name: target.display_name.clone(),
        target_kind: target.kind,
        deployment_id: Some(first.dep_id.clone()),
        relative_path: Some(first.relative_path.clone()),
        target_path: Some(first.dest_path.to_string_lossy().to_string()),
    })
}

fn noop_undeploy_outcome(
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    dry_run: bool,
) -> TargetUndeployOutcome {
    TargetUndeployOutcome {
        ok: true,
        dry_run,
        changed: false,
        removed_from_disk: false,
        removed_db_record: false,
        skill_id: skill.id.clone(),
        skill_name: skill.name.clone(),
        target_id: target.id.clone(),
        target_display_name: target.display_name.clone(),
        target_kind: target.kind,
        deployment_id: None,
        relative_path: None,
        target_path: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use std::fs;

    struct WslDistrosGuard;
    impl WslDistrosGuard {
        fn set(distros: Vec<String>) -> Self {
            hermes_profiles::set_test_running_wsl_distros(Some(distros));
            Self
        }
    }
    impl Drop for WslDistrosGuard {
        fn drop(&mut self) {
            hermes_profiles::set_test_running_wsl_distros(None);
        }
    }

    fn create_skill(
        store: &SkillStore,
        id: &str,
        slug: &str,
        frontmatter_name: &str,
        body: &str,
    ) -> SkillRecord {
        let dir = central_repo::skills_dir().join(slug);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {frontmatter_name}\ndescription: test\n---\n{body}\n"),
        )
        .unwrap();
        let hash = content_hash::hash_directory(&dir).ok();
        let rec = SkillRecord {
            id: id.to_string(),
            name: slug.to_string(),
            description: Some("test".to_string()),
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: dir.to_string_lossy().to_string(),
            content_hash: hash,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        store.insert_skill(&rec).unwrap();
        rec
    }

    fn register_hermes_profile(
        store: &SkillStore,
        id: &str,
        skills_dir: &Path,
        sync_mode_override: Option<&str>,
    ) -> DeploymentTargetRecord {
        let instance_key = id
            .strip_prefix("instance:hermes:")
            .unwrap_or(id)
            .to_string();
        let rec = DeploymentTargetRecord {
            id: id.to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some(instance_key),
            project_id: None,
            display_name: "Hermes (dev)".to_string(),
            skills_dir: skills_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: sync_mode_override.map(str::to_string),
            auto_link_identical: false,
            discovery_source: "hermes_profile".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&rec).unwrap()
    }

    #[test]
    fn deploy_and_undeploy_hermes_profile_copy_mode_pins_base_tree_and_classifies_in_sync() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-dev-skills");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:dev",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-eval", "eval-skill", "eval-skill", "v1");

        // Deploy into a nested Hermes category using default copy mode.
        let out = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions {
                category_rel_dir: Some("mlops/evaluation".to_string()),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(out.ok);
        assert!(out.changed);
        assert_eq!(out.mode, "copy");
        assert_eq!(out.relative_path, "mlops/evaluation/eval-skill");
        let dep_id = out.deployment_id.clone().unwrap();
        let tree_oid = out.deployed_tree_oid.clone().unwrap();
        assert!(!tree_oid.is_empty());

        // Base tree is pinned -> `classify_deployment_sync` immediately reports `InSync`.
        let status = target_sync::classify_deployment_sync(&store, &dep_id).unwrap();
        assert_eq!(status.state, TargetSyncState::InSync);
        assert!(status.has_base_tree);
        assert_eq!(status.deployed_tree_oid.as_deref(), Some(tree_oid.as_str()));

        // Clean undeploy removes disk copy, DB row, and deployment ref.
        let un = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un.changed);
        assert!(un.removed_from_disk);
        assert!(un.removed_db_record);
        assert!(!Path::new(&out.target_path).exists());
        assert!(store.get_deployment(&dep_id).unwrap().is_none());
        assert!(baseline::pinned_deployment_tree_oid(&dep_id)
            .unwrap()
            .is_none());
    }

    #[test]
    fn deploy_hermes_profile_explicit_symlink_mode_and_clean_undeploy() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-symlink-skills");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:symlink",
            &profile_skills,
            Some("symlink"),
        );
        let skill = create_skill(&store, "sk-link", "linked-skill", "linked-skill", "v1");

        let out = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(out.changed);
        let dep_id = out.deployment_id.clone().unwrap();
        let status = target_sync::classify_deployment_sync(&store, &dep_id).unwrap();
        // On platforms where symlink/junction creation succeeds, state is LinkedInSync;
        // if an OS denies both and falls back to copy, it is still InSync with a pinned tree.
        assert!(matches!(
            status.state,
            TargetSyncState::LinkedInSync | TargetSyncState::InSync
        ));

        let un = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un.removed_from_disk);
        assert!(un.removed_db_record);
        // Central library copy must remain intact.
        assert!(Path::new(&skill.central_path).join("SKILL.md").exists());
    }

    #[test]
    fn refuses_deploy_over_bundled_manifest_and_hub_lock_protected_skills() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-protected-skills");
        fs::create_dir_all(profile_skills.join(".hub")).unwrap();
        fs::write(
            profile_skills.join(".bundled_manifest"),
            "stock-skill:deadbeef\n",
        )
        .unwrap();
        fs::write(
            profile_skills.join(".hub").join("lock.json"),
            r#"{"skills":{"hub-skill":{"install_path":"hub-skill"}}}"#,
        )
        .unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:prot",
            &profile_skills,
            None,
        );
        let stock = create_skill(&store, "sk-stock", "stock-skill", "stock-skill", "custom");
        let hub = create_skill(&store, "sk-hub", "hub-skill", "hub-skill", "custom");

        let err1 = deploy_skill_to_target(
            &store,
            &stock.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err1.kind, ErrorKind::TargetConflict);
        assert!(!profile_skills.join("stock-skill").exists());

        let err2 = deploy_skill_to_target(
            &store,
            &hub.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err2.kind, ErrorKind::TargetConflict);
        assert!(!profile_skills.join("hub-skill").exists());
    }

    #[test]
    fn refuses_deploy_over_unmanaged_third_party_directory_no_clobber() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-noclobber");
        let existing = profile_skills.join("orca-cli");
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("SKILL.md"), "---\nname: orca-cli\n---\nowner\n").unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:nc",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-orca", "orca-cli", "orca-cli", "library");

        let err = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::TargetConflict);
        // Existing unmanaged content must be untouched.
        let disk_body = fs::read_to_string(existing.join("SKILL.md")).unwrap();
        assert!(disk_body.contains("owner"));
    }

    #[test]
    fn refuses_undeploy_of_edited_copy_until_discard_confirmed() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-edited");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:edited",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-edit", "editable", "editable", "original");

        let deployed = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let dep_id = deployed.deployment_id.clone().unwrap();

        // Simulate an unpushed target edit made inside Hermes.
        fs::write(
            Path::new(&deployed.target_path).join("SKILL.md"),
            "---\nname: editable\ndescription: test\n---\nlocal-agent-edit\n",
        )
        .unwrap();

        let status = target_sync::classify_deployment_sync(&store, &dep_id).unwrap();
        assert_eq!(status.state, TargetSyncState::TargetEdited);

        // Undeploy without discard flag must refuse with TargetConflict and preserve disk.
        let err = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions {
                dry_run: false,
                allow_discard_unpushed_copy_edits: false,
            },
        )
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::TargetConflict);
        assert!(Path::new(&deployed.target_path).exists());
        assert!(store.get_deployment(&dep_id).unwrap().is_some());

        // Re-deploy without force_overwrite_diverged also refuses.
        let re_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(re_err.kind, ErrorKind::TargetConflict);

        // Once caller confirms discard, undeploy succeeds cleanly.
        let confirmed = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions {
                dry_run: false,
                allow_discard_unpushed_copy_edits: true,
            },
        )
        .unwrap();
        assert!(confirmed.removed_from_disk);
        assert!(confirmed.removed_db_record);
        assert!(!Path::new(&deployed.target_path).exists());
    }

    #[test]
    fn refuses_stopped_wsl_unc_target_before_any_filesystem_probe() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let _wsl = WslDistrosGuard::set(vec!["openclaw".to_string()]);

        let stopped_root = r"\\wsl.localhost\hermes-stopped\home\alice\.hermes\skills";
        let target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:wsl:hermes-stopped:alice".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("wsl:hermes-stopped:alice".to_string()),
                project_id: None,
                display_name: "Hermes (WSL hermes-stopped)".to_string(),
                skills_dir: stopped_root.to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "wsl_probe".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let skill = create_skill(&store, "sk-wsl", "wsl-skill", "wsl-skill", "v1");

        // Both dry_run and live deploy must fail lexically with InvalidInput.
        let dry_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(dry_err.kind, ErrorKind::InvalidInput);
        assert!(dry_err.message.contains("stopped"));

        let live_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(live_err.kind, ErrorKind::InvalidInput);

        // Undeploy also fails lexically before touching disk.
        let un_err = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(un_err.kind, ErrorKind::InvalidInput);
    }

    #[test]
    fn dry_run_has_zero_footprint_and_populates_identity_warnings() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-dryrun");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:dry",
            &profile_skills,
            None,
        );
        let h1 = create_skill(&store, "sk-h1", "handoff", "handoff", "v1");
        let h2 = create_skill(&store, "sk-h2", "handoff-2", "handoff", "v2");

        // Deploy h1 first so h2 will collide on frontmatter `name: handoff`.
        deploy_skill_to_target(&store, &h1.id, &target.id, TargetDeployOptions::default()).unwrap();

        let deps_before = store.list_deployments_for_target(&target.id).unwrap();
        assert_eq!(deps_before.len(), 1);

        let preview = deploy_skill_to_target(
            &store,
            &h2.id,
            &target.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(preview.ok);
        assert!(preview.dry_run);
        assert!(preview.changed);
        assert_eq!(preview.mode, "copy");
        assert_eq!(preview.identity_warnings.len(), 1);
        assert_eq!(
            preview.identity_warnings[0].colliding_skill_id.as_deref(),
            Some("sk-h1")
        );

        // Zero disk writes and zero DB writes.
        assert!(!profile_skills.join("handoff-2").exists());
        assert_eq!(
            store.list_deployments_for_target(&target.id).unwrap().len(),
            1
        );
    }

    #[test]
    fn rejects_path_traversal_and_dot_dir_categories() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-cat");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:cat",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-cat", "cat-skill", "cat-skill", "v1");

        for bad_cat in ["../escape", ".archive", "mlops/.hub", ".git/hooks", "/abs/path"] {
            let err = deploy_skill_to_target(
                &store,
                &skill.id,
                &target.id,
                TargetDeployOptions {
                    category_rel_dir: Some(bad_cat.to_string()),
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert_eq!(
                err.kind,
                ErrorKind::InvalidInput,
                "expected invalid_input for category {bad_cat:?}"
            );
        }
    }

    #[test]
    fn refuses_undeploy_of_foreign_replaced_symlink_and_preserves_disk() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-foreign");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:foreign",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-foreign", "orca-cli", "orca-cli", "lib");

        // Pre-existing real directory at dest while DB claims a symlink deployment.
        let replaced_dir = profile_skills.join("orca-cli");
        fs::create_dir_all(&replaced_dir).unwrap();
        fs::write(replaced_dir.join("SKILL.md"), "---\nname: orca-cli\n---\nforeign\n").unwrap();

        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-foreign".to_string(),
                skill_id: skill.id.clone(),
                target_id: target.id.clone(),
                relative_path: "orca-cli".to_string(),
                target_path: replaced_dir.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "foreign_replaced".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        let err = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions {
                dry_run: false,
                allow_discard_unpushed_copy_edits: true,
            },
        )
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::TargetConflict);
        assert!(err.message.contains("forget_deployment_db_only"));
        // Disk directory must remain untouched.
        assert!(replaced_dir.join("SKILL.md").exists());
    }

    #[test]
    fn batch_deploy_reports_partial_success_and_retires_stale_target_entries() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-batch");
        fs::create_dir_all(&profile_skills).unwrap();

        // Pre-existing unmanaged dir blocks `blocked-skill`, while `ok-skill` succeeds.
        let blocked_dir = profile_skills.join("blocked-skill");
        fs::create_dir_all(&blocked_dir).unwrap();
        fs::write(blocked_dir.join("SKILL.md"), "---\nname: blocked-skill\n---\n").unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:batch",
            &profile_skills,
            None,
        );
        let ok_skill = create_skill(&store, "sk-ok", "ok-skill", "ok-skill", "ok");
        let blocked_skill =
            create_skill(&store, "sk-blk", "blocked-skill", "blocked-skill", "blk");

        // Insert a stale inbox target_entry for `ok-skill` that should retire on deploy.
        store
            .upsert_target_entry_observation(&target_registry::TargetEntryRecord {
                id: "entry-stale".to_string(),
                target_id: target.id.clone(),
                relative_path: "ok-skill".to_string(),
                found_path: profile_skills.join("ok-skill").to_string_lossy().to_string(),
                frontmatter_name: Some("ok-skill".to_string()),
                fingerprint: None,
                ownership_class: target_registry::OwnershipClass::AgentAuthored,
                matched_skill_id: None,
                user_disposition: target_registry::UserDisposition::Inbox,
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();

        let report = batch_deploy_to_target(
            &store,
            &[ok_skill.id.clone(), blocked_skill.id.clone(), ok_skill.id.clone()],
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();

        assert!(!report.ok);
        assert_eq!(report.deployed.len(), 1);
        assert_eq!(report.deployed[0].skill_id, ok_skill.id);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].skill_id, blocked_skill.id);
        assert_eq!(report.failed[0].error_kind, "target_conflict");
        assert!(store.list_target_entries(Some(&target.id)).unwrap().is_empty());
    }

    #[test]
    fn force_overwrite_diverged_replaces_edited_copy_and_repins_base_tree() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-force");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:force",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-force", "force-skill", "force-skill", "library-v1");

        let first =
            deploy_skill_to_target(&store, &skill.id, &target.id, TargetDeployOptions::default())
                .unwrap();
        fs::write(
            Path::new(&first.target_path).join("SKILL.md"),
            "---\nname: force-skill\ndescription: test\n---\ntarget-local-edit\n",
        )
        .unwrap();

        let forced = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions {
                force_overwrite_diverged: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(forced.changed);
        let body = fs::read_to_string(Path::new(&forced.target_path).join("SKILL.md")).unwrap();
        assert!(body.contains("library-v1"));

        let status =
            target_sync::classify_deployment_sync(&store, forced.deployment_id.as_deref().unwrap())
                .unwrap();
        assert_eq!(status.state, TargetSyncState::InSync);
    }

    #[test]
    fn global_agent_delegation_syncs_skill_targets_and_emits_identity_warnings() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let custom_dir = scratch.path().join("custom-global-agent");
        fs::create_dir_all(&custom_dir).unwrap();

        let custom_tools = vec![tool_adapters::CustomToolDef {
            key: "test_global".to_string(),
            display_name: "Test Global".to_string(),
            skills_dir: custom_dir.to_string_lossy().to_string(),
            project_relative_skills_dir: None,
            category: Default::default(),
            icon: None,
        }];
        store
            .set_setting(
                "custom_tools",
                &serde_json::to_string(&custom_tools).unwrap(),
            )
            .unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let global_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: target_registry::global_target_id("test_global"),
                kind: TargetKind::GlobalAgent,
                agent_key: "test_global".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Test Global".to_string(),
                skills_dir: custom_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "custom_tool".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let s1 = create_skill(&store, "sk-g1", "research", "research", "v1");
        let s2 = create_skill(&store, "sk-g2", "research-2", "research", "v2");

        let d1 = deploy_skill_to_target(
            &store,
            &s1.id,
            &global_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(d1.changed);
        assert!(d1.identity_warnings.is_empty());
        assert_eq!(store.get_targets_for_skill(&s1.id).unwrap().len(), 1);

        let d2 = deploy_skill_to_target(
            &store,
            &s2.id,
            &global_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(d2.changed);
        assert_eq!(d2.identity_warnings.len(), 1);
        assert_eq!(
            d2.identity_warnings[0].colliding_skill_id.as_deref(),
            Some("sk-g1")
        );

        let u2 = undeploy_skill_from_target(
            &store,
            &s2.id,
            &global_target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(u2.removed_from_disk);
        assert!(u2.removed_db_record);
        assert!(store.get_targets_for_skill(&s2.id).unwrap().is_empty());
        assert!(!Path::new(&d2.target_path).exists());
    }

    #[test]
    fn shared_user_agents_deploy_respects_dry_run_no_clobber_and_undeploy() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let shared_id = target_registry::SHARED_USER_AGENTS_TARGET_ID;
        let shared_dir = scratch.path().join("home").join(".agents").join("skills");

        // Pre-seed unmanaged Orca and Hindsight entries inside `~/.agents/skills`.
        let orca_dir = shared_dir.join("orca-cli");
        let hindsight_dir = shared_dir.join("hindsight-coding-agent-setup");
        fs::create_dir_all(&orca_dir).unwrap();
        fs::create_dir_all(&hindsight_dir).unwrap();
        fs::write(
            orca_dir.join("SKILL.md"),
            "---\nname: orca-cli\ndescription: orca\n---\norca-owned\n",
        )
        .unwrap();
        fs::write(
            hindsight_dir.join("SKILL.md"),
            "---\nname: hindsight-coding-agent-setup\ndescription: hindsight\n---\nhindsight-owned\n",
        )
        .unwrap();

        let fresh = create_skill(&store, "sk-shared-ok", "my-shared-skill", "my-shared-skill", "v1");
        let colliding_orca = create_skill(&store, "sk-shared-orca", "orca-cli", "orca-cli", "lib");
        let colliding_hindsight = create_skill(
            &store,
            "sk-shared-hindsight",
            "hindsight-coding-agent-setup",
            "hindsight-coding-agent-setup",
            "lib",
        );
        let dup_fm = create_skill(&store, "sk-shared-dup", "orca-cli-copy", "orca-cli", "lib");

        // `shared:user_agents` is not seeded yet.
        assert!(store.get_deployment_target(shared_id).unwrap().is_none());

        // 1. Undeploy before seeding is a zero-write noop.
        let pre_un = undeploy_skill_from_target(
            &store,
            &fresh.id,
            shared_id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(pre_un.ok);
        assert!(!pre_un.changed);
        assert_eq!(pre_un.target_kind, TargetKind::SharedDir);
        assert!(store.get_deployment_target(shared_id).unwrap().is_none());

        // 2. Dry-run deploy before seeding succeeds with zero disk and zero SQLite writes.
        let preview = deploy_skill_to_target(
            &store,
            &fresh.id,
            shared_id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(preview.ok);
        assert!(preview.dry_run);
        assert!(preview.changed);
        assert_eq!(preview.target_id, shared_id);
        assert_eq!(preview.target_kind, TargetKind::SharedDir);
        assert!(!shared_dir.join("my-shared-skill").exists());
        assert!(store.get_deployment_target(shared_id).unwrap().is_none());

        // Dry-run also detects live unmanaged frontmatter collisions before seeding.
        let dup_preview = deploy_skill_to_target(
            &store,
            &dup_fm.id,
            shared_id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dup_preview.identity_warnings.len(), 1);
        assert_eq!(
            dup_preview.identity_warnings[0].colliding_source,
            "unmanaged_live_entry"
        );
        assert_eq!(
            dup_preview.identity_warnings[0].colliding_relative_path,
            "orca-cli"
        );
        assert!(store.get_deployment_target(shared_id).unwrap().is_none());

        // 3. NoClobber refuses overwriting pre-existing Orca/Hindsight entries (dry-run and live).
        let dry_orca_err = deploy_skill_to_target(
            &store,
            &colliding_orca.id,
            shared_id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(dry_orca_err.kind, ErrorKind::TargetConflict);
        assert!(store.get_deployment_target(shared_id).unwrap().is_none());

        let live_hindsight_err = deploy_skill_to_target(
            &store,
            &colliding_hindsight.id,
            shared_id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(live_hindsight_err.kind, ErrorKind::TargetConflict);
        // AGY-W8-W1-8: refused live deploy must NOT prematurely seed shared:user_agents in SQLite.
        assert!(store.get_deployment_target(shared_id).unwrap().is_none());
        assert!(fs::read_to_string(orca_dir.join("SKILL.md"))
            .unwrap()
            .contains("orca-owned"));
        assert!(fs::read_to_string(hindsight_dir.join("SKILL.md"))
            .unwrap()
            .contains("hindsight-owned"));

        // 4. Live deploy auto-seeds `shared:user_agents` (`TargetKind::SharedDir`) and writes skill
        //    without creating Windows NTFS junctions (`LinkFallback::Copy`).
        let deployed = deploy_skill_to_target(
            &store,
            &fresh.id,
            shared_id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(deployed.ok);
        assert!(!deployed.dry_run);
        assert!(deployed.changed);
        assert_eq!(deployed.target_id, shared_id);
        assert_eq!(deployed.target_kind, TargetKind::SharedDir);
        assert_ne!(deployed.mode, "junction");
        assert!(Path::new(&deployed.target_path).join("SKILL.md").exists());

        let persisted_target = store
            .get_deployment_target(shared_id)
            .unwrap()
            .expect("live deploy must seed shared:user_agents");
        assert_eq!(persisted_target.kind, TargetKind::SharedDir);
        assert_eq!(
            persisted_target.agent_key,
            target_registry::SHARED_USER_AGENTS_KEY
        );

        // 5. Clean undeploy removes managed skill while preserving unmanaged Orca/Hindsight entries.
        let undeployed = undeploy_skill_from_target(
            &store,
            &fresh.id,
            shared_id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(undeployed.ok);
        assert!(undeployed.changed);
        assert!(undeployed.removed_from_disk);
        assert!(undeployed.removed_db_record);
        assert_eq!(undeployed.target_kind, TargetKind::SharedDir);
        assert!(!Path::new(&deployed.target_path).exists());
        assert!(store.list_deployments_for_target(shared_id).unwrap().is_empty());
        assert!(fs::read_to_string(orca_dir.join("SKILL.md"))
            .unwrap()
            .contains("orca-owned"));
        assert!(fs::read_to_string(hindsight_dir.join("SKILL.md"))
            .unwrap()
            .contains("hindsight-owned"));
    }

    fn create_test_dir_link(src: &Path, dst: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src, dst).is_ok()
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(src, dst).is_ok() {
                true
            } else {
                junction::create(src, dst).is_ok()
            }
        }
    }

    fn register_custom_global(
        store: &SkillStore,
        key: &str,
        display_name: &str,
        skills_dir: &str,
    ) -> DeploymentTargetRecord {
        let mut custom_tools: Vec<tool_adapters::CustomToolDef> = store
            .get_setting("custom_tools")
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default();
        custom_tools.retain(|t| t.key != key);
        custom_tools.push(tool_adapters::CustomToolDef {
            key: key.to_string(),
            display_name: display_name.to_string(),
            skills_dir: skills_dir.to_string(),
            project_relative_skills_dir: None,
            category: Default::default(),
            icon: None,
        });
        store
            .set_setting(
                "custom_tools",
                &serde_json::to_string(&custom_tools).unwrap(),
            )
            .unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: target_registry::global_target_id(key),
                kind: TargetKind::GlobalAgent,
                agent_key: key.to_string(),
                instance_key: None,
                project_id: None,
                display_name: display_name.to_string(),
                skills_dir: skills_dir.to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "custom_tool".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap()
    }

    #[test]
    fn codex_w8_w1_1_refuses_deploy_inside_sibling_library_skill_and_allows_external_link_to_source()
    {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        let skill_a = create_skill(&store, "sk-a", "skill-a", "skill-a", "v1");
        let sibling_lib = create_skill(&store, "sk-b", "other-skill", "other-skill", "v1");

        // Target registered inside a sibling managed library skill (`central_repo::skills_dir()/other-skill/sub`).
        let inside_sibling_root = PathBuf::from(&sibling_lib.central_path).join("sub");
        let bad_target = register_hermes_profile(
            &store,
            "instance:hermes:profile:inside-lib",
            &inside_sibling_root,
            None,
        );

        let dry_err = deploy_skill_to_target(
            &store,
            &skill_a.id,
            &bad_target.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(dry_err.kind, ErrorKind::TargetConflict);
        assert!(!inside_sibling_root.exists());

        let live_err = deploy_skill_to_target(
            &store,
            &skill_a.id,
            &bad_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(live_err.kind, ErrorKind::TargetConflict);
        assert!(!inside_sibling_root.exists());

        // Normal external target containing a valid symlink pointing back to `skill_a.central_path`
        // must still be recognized cleanly as `LinkToSource` (`changed: false` when already recorded).
        let ext_root = scratch.path().join("external-target");
        fs::create_dir_all(&ext_root).unwrap();
        let ext_link = ext_root.join("skill-a");
        if create_test_dir_link(Path::new(&skill_a.central_path), &ext_link) {
            let ext_target = register_hermes_profile(
                &store,
                "instance:hermes:profile:ext-link",
                &ext_root,
                Some("symlink"),
            );
            let adopted = deploy_skill_to_target(
                &store,
                &skill_a.id,
                &ext_target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            assert!(adopted.ok);
            assert!(adopted.changed);
            assert_eq!(adopted.mode, "symlink");

            let repeat = deploy_skill_to_target(
                &store,
                &skill_a.id,
                &ext_target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            assert!(repeat.ok);
            assert!(!repeat.changed);
        }
    }

    #[test]
    fn codex_w8_w1_2_copy_refresh_preserves_gitignored_files_and_protects_mode_conversion_and_nested_git(
    ) {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-gitignore");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:gitignored",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-gi", "gi-skill", "gi-skill", "v1");
        fs::write(Path::new(&skill.central_path).join(".gitignore"), "notes.local\n").unwrap();

        let deployed = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let target_dir = PathBuf::from(&deployed.target_path);
        fs::write(target_dir.join("notes.local"), "my secret local notes").unwrap();

        // Advance library (`LibraryAhead`).
        fs::write(Path::new(&skill.central_path).join("NEW.md"), "fresh docs\n").unwrap();

        // 1. Copy-to-copy refresh delivers `NEW.md` while preserving gitignored `notes.local`.
        let refreshed = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(refreshed.changed);
        assert_eq!(
            fs::read_to_string(target_dir.join("NEW.md")).unwrap(),
            "fresh docs\n"
        );
        assert_eq!(
            fs::read_to_string(target_dir.join("notes.local")).unwrap(),
            "my secret local notes"
        );

        // 2. Mode conversion `copy -> symlink` must refuse while `notes.local` exists.
        let conv_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions {
                mode_override: Some("symlink".to_string()),
                force_overwrite_diverged: false,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(conv_err.kind, ErrorKind::TargetConflict);
        assert!(target_dir.join("notes.local").exists());

        // 3. Nested `.git` inside target copy must be refused unconditionally (even with force).
        let nested_git = target_dir.join(".git");
        fs::create_dir_all(&nested_git).unwrap();
        fs::write(nested_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let git_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions {
                force_overwrite_diverged: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(git_err.kind, ErrorKind::TargetConflict);
        assert!(nested_git.join("HEAD").exists());
    }

    fn seed_project_row(store: &SkillStore, id: &str, path: &Path, workspace_type: &str) {
        store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: id.to_string(),
                name: id.to_string(),
                path: path.to_string_lossy().to_string(),
                workspace_type: workspace_type.to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
    }

    #[test]
    fn agy_w8_w1_1_and_codex_w8_w1_3_shared_physical_readers_survivor_and_sibling_pin_sync() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let shared_dir = scratch.path().join("home").join(".agents").join("skills");
        fs::create_dir_all(&shared_dir).unwrap();
        let mut overrides = HashMap::new();
        overrides.insert("cline".to_string(), shared_dir.to_string_lossy().to_string());
        store
            .set_setting(
                "custom_tool_paths",
                &serde_json::to_string(&overrides).unwrap(),
            )
            .unwrap();
        let cline_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: target_registry::global_target_id("cline"),
                kind: TargetKind::GlobalAgent,
                agent_key: "cline".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Cline".to_string(),
                skills_dir: shared_dir.to_string_lossy().to_string(),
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
        let shared_id = target_registry::SHARED_USER_AGENTS_TARGET_ID;

        let skill = create_skill(&store, "sk-shared-sync", "shared-sync", "shared-sync", "v1");

        // 1. Deploy via `global:cline`, then adopt via `shared:user_agents` at the same directory.
        let d_cline = deploy_skill_to_target(
            &store,
            &skill.id,
            &cline_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(d_cline.changed);
        let cline_dep_id = d_cline.deployment_id.clone().unwrap();

        let d_shared = deploy_skill_to_target(
            &store,
            &skill.id,
            shared_id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(d_shared.changed);
        let shared_dep_id = d_shared.deployment_id.clone().unwrap();
        assert_eq!(d_shared.deployed_tree_oid, d_cline.deployed_tree_oid);

        // 2. Advance library and refresh via `shared:user_agents` -> BOTH pins & OIDs update.
        fs::write(
            Path::new(&skill.central_path).join("SKILL.md"),
            "---\nname: shared-sync\ndescription: test\n---\nv2-updated\n",
        )
        .unwrap();
        let refreshed = deploy_skill_to_target(
            &store,
            &skill.id,
            shared_id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(refreshed.changed);
        let new_oid = refreshed.deployed_tree_oid.clone().unwrap();
        let cline_after = store.get_deployment(&cline_dep_id).unwrap().unwrap();
        assert_eq!(cline_after.deployed_tree_oid.as_deref(), Some(new_oid.as_str()));
        assert_eq!(
            target_sync::classify_deployment_sync(&store, &cline_dep_id)
                .unwrap()
                .state,
            TargetSyncState::InSync
        );
        assert_eq!(
            target_sync::classify_deployment_sync(&store, &shared_dep_id)
                .unwrap()
                .state,
            TargetSyncState::InSync
        );

        // 3. Undeploy `shared:user_agents` while `global:cline` survives -> disk preserved!
        let un_shared = undeploy_skill_from_target(
            &store,
            &skill.id,
            shared_id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un_shared.removed_db_record);
        assert!(!un_shared.removed_from_disk);
        assert!(shared_dir.join("shared-sync").join("SKILL.md").exists());

        // 4. Re-deploy `shared:user_agents`, then undeploy `global:cline` FIRST -> disk preserved!
        deploy_skill_to_target(&store, &skill.id, shared_id, TargetDeployOptions::default())
            .unwrap();
        let un_cline = undeploy_skill_from_target(
            &store,
            &skill.id,
            &cline_target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un_cline.removed_db_record);
        assert!(!un_cline.removed_from_disk);
        assert!(shared_dir.join("shared-sync").join("SKILL.md").exists());

        // 5. Undeploy the final survivor (`shared:user_agents`) -> disk removed!
        let un_last = undeploy_skill_from_target(
            &store,
            &skill.id,
            shared_id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un_last.removed_db_record);
        assert!(un_last.removed_from_disk);
        assert!(!shared_dir.join("shared-sync").exists());

        // 6. ProjectDir + LinkedWorkspace sharing a physical root preserve disk for survivor.
        let shared_proj_root = scratch.path().join("shared-proj-root");
        fs::create_dir_all(&shared_proj_root).unwrap();
        seed_project_row(&store, "p1", &scratch.path().join("proj-p1"), "project");
        seed_project_row(&store, "p2", &shared_proj_root, "linked");
        let proj_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "project:p1:claude_code".to_string(),
                kind: TargetKind::ProjectDir,
                agent_key: "claude_code".to_string(),
                instance_key: Some(".claude/skills".to_string()),
                project_id: Some("p1".to_string()),
                display_name: "Project P1".to_string(),
                skills_dir: shared_proj_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "project".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let linked_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "linked:p2".to_string(),
                kind: TargetKind::LinkedWorkspace,
                agent_key: "custom".to_string(),
                instance_key: None,
                project_id: Some("p2".to_string()),
                display_name: "Linked P2".to_string(),
                skills_dir: shared_proj_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "linked".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        deploy_skill_to_target(
            &store,
            &skill.id,
            &proj_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        deploy_skill_to_target(
            &store,
            &skill.id,
            &linked_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();

        let un_proj = undeploy_skill_from_target(
            &store,
            &skill.id,
            &proj_target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(!un_proj.removed_from_disk);
        assert!(shared_proj_root.join("shared-sync").exists());

        let un_linked = undeploy_skill_from_target(
            &store,
            &skill.id,
            &linked_target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un_linked.removed_from_disk);
        assert!(!shared_proj_root.join("shared-sync").exists());
    }

    #[test]
    fn codex_w8_w1_4_and_18_global_agent_target_binding_noop_disabled_edited_and_wsl_copy() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let primary_dir = scratch.path().join("review-primary");
        let legacy_dir = scratch.path().join("review-legacy");
        fs::create_dir_all(&primary_dir).unwrap();
        fs::create_dir_all(&legacy_dir).unwrap();

        let primary =
            register_custom_global(&store, "review", "Review", &primary_dir.to_string_lossy());
        let secondary = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:review:legacy:2".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "review".to_string(),
                instance_key: Some("legacy:2".to_string()),
                project_id: None,
                display_name: "Review (legacy)".to_string(),
                skills_dir: legacy_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "legacy_migration".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let skill = create_skill(&store, "sk-rev", "rev-skill", "rev-skill", "v1");

        // 1. Deploy onto primary `global:review`.
        let d1 = deploy_skill_to_target(
            &store,
            &skill.id,
            &primary.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(d1.changed);
        let primary_dep_id = d1.deployment_id.clone().unwrap();

        // 2. Unchanged repeat deploy on primary returns `changed: false` and `Some(dep_id)`.
        let d_repeat = deploy_skill_to_target(
            &store,
            &skill.id,
            &primary.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(!d_repeat.changed);
        assert_eq!(d_repeat.deployment_id.as_deref(), Some(primary_dep_id.as_str()));

        // 3. Secondary legacy target deploy MUST refuse without touching primary.
        let sec_deploy_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &secondary.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(sec_deploy_err.kind, ErrorKind::InvalidInput);
        assert!(primary_dir.join("rev-skill").join("SKILL.md").exists());
        assert!(!legacy_dir.join("rev-skill").exists());

        // 4. Secondary legacy target undeploy (unoccupied) MUST be a no-op leaving primary intact.
        let sec_un = undeploy_skill_from_target(
            &store,
            &skill.id,
            &secondary.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(!sec_un.changed);
        assert!(!sec_un.removed_from_disk);
        assert!(!sec_un.removed_db_record);
        assert!(primary_dir.join("rev-skill").join("SKILL.md").exists());
        assert!(store.get_deployment(&primary_dep_id).unwrap().is_some());

        // 5. Local target edit (`TargetEdited`) on primary copy refused when `!force_overwrite_diverged`.
        fs::write(
            primary_dir.join("rev-skill").join("SKILL.md"),
            "---\nname: rev-skill\ndescription: test\n---\nlocal-global-edit\n",
        )
        .unwrap();
        let edit_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &primary.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(edit_err.kind, ErrorKind::TargetConflict);
        assert!(fs::read_to_string(primary_dir.join("rev-skill").join("SKILL.md"))
            .unwrap()
            .contains("local-global-edit"));

        // 6. Disabling `target.enabled = false` on `GlobalAgent` refuses deploy.
        store
            .set_deployment_target_enabled(&primary.id, false)
            .unwrap();
        let disabled_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &primary.id,
            TargetDeployOptions {
                force_overwrite_diverged: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(disabled_err.kind, ErrorKind::InvalidInput);

        // 7. Running-WSL custom `GlobalAgent` enforces `"copy"` mode even when global `sync_mode = "symlink"`.
        let _wsl = WslDistrosGuard::set(vec!["openclaw".to_string()]);
        store.set_setting("sync_mode", "symlink").unwrap();
        let wsl_global = register_custom_global(
            &store,
            "freehand_wsl",
            "Freehand WSL",
            r"\\wsl.localhost\openclaw\home\alice\.freehand\skills",
        );
        let wsl_sym_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &wsl_global.id,
            TargetDeployOptions {
                mode_override: Some("symlink".to_string()),
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(wsl_sym_err.kind, ErrorKind::InvalidInput);
    }

    #[test]
    fn codex_w8_w1_6_reloads_disabled_target_under_mutation_lock() {
        let scratch = central_repo::Scratch::new();
        let db_path = scratch.path().join("db.sqlite");
        let store = SkillStore::new(&db_path).unwrap();
        let profile_skills = scratch.path().join("hermes-lock-reload");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:lock-reload",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-lock", "lock-skill", "lock-skill", "v1");

        // Hold `TargetMutationLock` while spawning a concurrent writer, then disable the target
        // before releasing the lock so the queued writer must reload and refuse.
        let held_lock = TargetMutationLock::acquire(&target.id, "test hold").unwrap();
        let target_id = target.id.clone();
        let skill_id = skill.id.clone();
        let db_path_clone = db_path.clone();

        let handle = std::thread::spawn(move || {
            let worker_store = SkillStore::new(&db_path_clone).unwrap();
            deploy_skill_to_target(
                &worker_store,
                &skill_id,
                &target_id,
                TargetDeployOptions::default(),
            )
        });

        std::thread::sleep(std::time::Duration::from_millis(40));
        store
            .set_deployment_target_enabled(&target.id, false)
            .unwrap();
        drop(held_lock);

        let err = handle.join().unwrap().unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(!profile_skills.join("lock-skill").exists());
    }

    #[test]
    fn codex_w8_w1_5_two_phase_rollback_on_sqlite_insert_and_delete_failure() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-rollback");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:rollback",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-rb", "rb-skill", "rb-skill", "v1");

        // 1. Inject SQLite INSERT failure -> disk must roll back cleanly so retry succeeds!
        store
            .in_write_transaction(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_dep_insert BEFORE INSERT ON deployments
                     BEGIN SELECT RAISE(ABORT, 'injected insert fail'); END;",
                )
            })
            .unwrap();

        let insert_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(insert_err.kind, ErrorKind::Database);
        assert!(
            !profile_skills.join("rb-skill").exists(),
            "failed deploy must roll back newly written directory"
        );

        store
            .in_write_transaction(|conn| conn.execute_batch("DROP TRIGGER fail_dep_insert;"))
            .unwrap();

        let retry = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(retry.ok);
        assert!(retry.changed);
        assert!(profile_skills.join("rb-skill").join("SKILL.md").exists());

        // 2. Inject SQLite DELETE failure -> undeploy must restore the on-disk directory!
        store
            .in_write_transaction(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_dep_delete BEFORE DELETE ON deployments
                     BEGIN SELECT RAISE(ABORT, 'injected delete fail'); END;",
                )
            })
            .unwrap();

        let delete_err = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(delete_err.kind, ErrorKind::Database);
        assert!(
            profile_skills.join("rb-skill").join("SKILL.md").exists(),
            "failed undeploy must restore on-disk directory"
        );

        store
            .in_write_transaction(|conn| conn.execute_batch("DROP TRIGGER fail_dep_delete;"))
            .unwrap();

        let retry_un = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(retry_un.removed_from_disk);
        assert!(retry_un.removed_db_record);
        assert!(!profile_skills.join("rb-skill").exists());
    }

    #[test]
    fn agy_w8_w1_2_and_codex_w8_w1_7_project_and_linked_disabled_dir_and_reconcile_epoch() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();

        let proj_skills = scratch.path().join("proj").join(".claude").join("skills");
        let proj_disabled = scratch
            .path()
            .join("proj")
            .join(".claude")
            .join("skills-disabled");
        fs::create_dir_all(&proj_skills).unwrap();
        fs::create_dir_all(&proj_disabled).unwrap();
        seed_project_row(&store, "proj-1", &scratch.path().join("proj"), "project");

        let proj_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "project:proj-1:claude_code".to_string(),
                kind: TargetKind::ProjectDir,
                agent_key: "claude_code".to_string(),
                instance_key: Some(".claude/skills".to_string()),
                project_id: Some("proj-1".to_string()),
                display_name: "Project 1".to_string(),
                skills_dir: proj_skills.to_string_lossy().to_string(),
                disabled_dir: Some(proj_disabled.to_string_lossy().to_string()),
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "project".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let skill = create_skill(&store, "sk-proj", "proj-skill", "proj-skill", "v1");

        // 1. Live deploy and undeploy both advance `project_reconcile_epoch:proj-1`.
        let epoch_key = "project_reconcile_epoch:proj-1";
        assert!(store.get_setting(epoch_key).unwrap().is_none());

        deploy_skill_to_target(
            &store,
            &skill.id,
            &proj_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert_eq!(store.get_setting(epoch_key).unwrap().as_deref(), Some("1"));

        undeploy_skill_from_target(
            &store,
            &skill.id,
            &proj_target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert_eq!(store.get_setting(epoch_key).unwrap().as_deref(), Some("2"));

        // 2. Disabled copy deployment in `disabled_dir`: deploy refuses conflict, undeploy cleans up!
        let disabled_copy_path = proj_disabled.join("proj-skill");
        fs::create_dir_all(&disabled_copy_path).unwrap();
        fs::write(
            disabled_copy_path.join("SKILL.md"),
            "---\nname: proj-skill\ndescription: test\n---\nv1\n",
        )
        .unwrap();
        let tree_oid = baseline::write_managed_deployment_tree(&disabled_copy_path).unwrap();
        baseline::pin_deployment_tree("dep-disabled-copy", &tree_oid).unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-disabled-copy".to_string(),
                skill_id: skill.id.clone(),
                target_id: proj_target.id.clone(),
                relative_path: "proj-skill".to_string(),
                target_path: disabled_copy_path.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: Some(tree_oid),
            })
            .unwrap();

        let dup_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &proj_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(dup_err.kind, ErrorKind::TargetConflict);

        let un_disabled = undeploy_skill_from_target(
            &store,
            &skill.id,
            &proj_target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un_disabled.removed_from_disk);
        assert!(un_disabled.removed_db_record);
        assert!(!disabled_copy_path.exists());
        assert_eq!(store.get_setting(epoch_key).unwrap().as_deref(), Some("3"));

        // 3. LinkedWorkspace disabled symlink + foreign occupant in `disabled_dir`.
        let linked_skills = scratch.path().join("linked").join("skills");
        let linked_disabled = scratch.path().join("linked").join("skills-disabled");
        fs::create_dir_all(&linked_skills).unwrap();
        fs::create_dir_all(&linked_disabled).unwrap();
        seed_project_row(&store, "ws-1", &linked_skills, "linked");
        let linked_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "linked:ws-1".to_string(),
                kind: TargetKind::LinkedWorkspace,
                agent_key: "custom".to_string(),
                instance_key: None,
                project_id: Some("ws-1".to_string()),
                display_name: "Linked WS".to_string(),
                skills_dir: linked_skills.to_string_lossy().to_string(),
                disabled_dir: Some(linked_disabled.to_string_lossy().to_string()),
                recursive_scan: true,
                sync_mode_override: Some("symlink".to_string()),
                auto_link_identical: false,
                discovery_source: "linked".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let disabled_link = linked_disabled.join("cat").join("proj-skill");
        fs::create_dir_all(disabled_link.parent().unwrap()).unwrap();
        if create_test_dir_link(Path::new(&skill.central_path), &disabled_link) {
            store
                .upsert_deployment(&DeploymentRecord {
                    id: "dep-disabled-link".to_string(),
                    skill_id: skill.id.clone(),
                    target_id: linked_target.id.clone(),
                    relative_path: "cat/proj-skill".to_string(),
                    target_path: disabled_link.to_string_lossy().to_string(),
                    mode: "symlink".to_string(),
                    enabled: false,
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();

            let un_link = undeploy_skill_from_target(
                &store,
                &skill.id,
                &linked_target.id,
                TargetUndeployOptions::default(),
            )
            .unwrap();
            assert!(un_link.removed_from_disk);
            assert!(!disabled_link.exists());
            assert!(!linked_disabled.join("cat").exists());
        }

        // Foreign unmanaged occupant in `disabled_dir` blocks fresh deploy.
        let foreign_disabled = linked_disabled.join("proj-skill");
        fs::create_dir_all(&foreign_disabled).unwrap();
        fs::write(foreign_disabled.join("SKILL.md"), "---\nname: foreign\n---\n").unwrap();
        let foreign_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &linked_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap_err();
        assert_eq!(foreign_err.kind, ErrorKind::TargetConflict);
    }

    #[test]
    fn codex_w8_w1_8_protects_post_deploy_manifest_hub_and_external_owned_entries() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-post-protect");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:post-protect",
            &profile_skills,
            None,
        );
        let s_bundled = create_skill(&store, "sk-bun", "bun-skill", "bun-skill", "v1");
        let s_hub = create_skill(&store, "sk-hub2", "hub2-skill", "hub2-skill", "v1");

        deploy_skill_to_target(
            &store,
            &s_bundled.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        deploy_skill_to_target(&store, &s_hub.id, &target.id, TargetDeployOptions::default())
            .unwrap();

        // Post-deploy vendor manifest and Hub lock claims must block undeploy even with discard=true.
        fs::write(
            profile_skills.join(".bundled_manifest"),
            "bun-skill:deadbeef\n",
        )
        .unwrap();
        fs::create_dir_all(profile_skills.join(".hub")).unwrap();
        fs::write(
            profile_skills.join(".hub").join("lock.json"),
            r#"{"skills":{"hub2-skill":{"install_path":"hub2-skill"}}}"#,
        )
        .unwrap();

        let un_bun_err = undeploy_skill_from_target(
            &store,
            &s_bundled.id,
            &target.id,
            TargetUndeployOptions {
                dry_run: false,
                allow_discard_unpushed_copy_edits: true,
            },
        )
        .unwrap_err();
        assert_eq!(un_bun_err.kind, ErrorKind::TargetConflict);
        assert!(profile_skills.join("bun-skill").join("SKILL.md").exists());

        let un_hub_err = undeploy_skill_from_target(
            &store,
            &s_hub.id,
            &target.id,
            TargetUndeployOptions {
                dry_run: false,
                allow_discard_unpushed_copy_edits: true,
            },
        )
        .unwrap_err();
        assert_eq!(un_hub_err.kind, ErrorKind::TargetConflict);
        assert!(profile_skills.join("hub2-skill").join("SKILL.md").exists());

        // Symlink explicitly forgotten as `UserDisposition::ExternalOwned` must NOT be reclaimed!
        let shared_target = target_registry::ensure_shared_user_agents_target(&store).unwrap();
        let shared_dir = PathBuf::from(&shared_target.skills_dir);
        fs::create_dir_all(&shared_dir).unwrap();
        let s_ext = create_skill(&store, "sk-ext", "ext-link-skill", "ext-link-skill", "v1");
        let ext_slot = shared_dir.join("ext-link-skill");
        if create_test_dir_link(Path::new(&s_ext.central_path), &ext_slot) {
            store
                .upsert_target_entry_observation(&target_registry::TargetEntryRecord {
                    id: "entry-ext-owned".to_string(),
                    target_id: shared_target.id.clone(),
                    relative_path: "ext-link-skill".to_string(),
                    found_path: ext_slot.to_string_lossy().to_string(),
                    frontmatter_name: Some("ext-link-skill".to_string()),
                    fingerprint: None,
                    ownership_class: OwnershipClass::ThirdParty,
                    matched_skill_id: Some(s_ext.id.clone()),
                    user_disposition: UserDisposition::ExternalOwned,
                    owner_hint: Some("dev_override".to_string()),
                    link_target: Some(s_ext.central_path.clone()),
                    first_seen_at: 1,
                    last_seen_at: 1,
                })
                .unwrap();

            let ext_err = deploy_skill_to_target(
                &store,
                &s_ext.id,
                &shared_target.id,
                TargetDeployOptions {
                    force_overwrite_diverged: true,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert_eq!(ext_err.kind, ErrorKind::TargetConflict);
            assert!(store
                .list_deployments_for_target(&shared_target.id)
                .unwrap()
                .is_empty());
            let entries = store.list_target_entries(Some(&shared_target.id)).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].user_disposition, UserDisposition::ExternalOwned);
        }
    }

    #[test]
    fn codex_w8_w1_21_single_placement_across_categories_and_multi_row_undeploy() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-cats");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:cats",
            &profile_skills,
            None,
        );
        let skill = create_skill(&store, "sk-multi-cat", "demo", "demo", "v1");

        // 1. Deploy into `zebra`, then attempting to deploy into `alpha` must refuse.
        let z = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions {
                category_rel_dir: Some("zebra".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(z.relative_path, "zebra/demo");

        let cat_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions {
                category_rel_dir: Some("alpha".to_string()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(cat_err.kind, ErrorKind::TargetConflict);
        assert!(profile_skills.join("zebra").join("demo").exists());
        assert!(!profile_skills.join("alpha").join("demo").exists());

        // 2. Seed a second pre-existing row (`alpha/demo`) and verify target-level undeploy
        //    removes BOTH placements deterministically regardless of lexical order.
        let alpha_dir = profile_skills.join("alpha").join("demo");
        fs::create_dir_all(&alpha_dir).unwrap();
        fs::write(
            alpha_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: test\n---\nv1\n",
        )
        .unwrap();
        let oid = baseline::write_managed_deployment_tree(&alpha_dir).unwrap();
        baseline::pin_deployment_tree("dep-alpha-pre", &oid).unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-alpha-pre".to_string(),
                skill_id: skill.id.clone(),
                target_id: target.id.clone(),
                relative_path: "alpha/demo".to_string(),
                target_path: alpha_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: Some(oid),
            })
            .unwrap();

        let un = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un.removed_from_disk);
        assert!(un.removed_db_record);
        assert!(!profile_skills.join("alpha").join("demo").exists());
        assert!(!profile_skills.join("zebra").join("demo").exists());
        assert!(store
            .list_deployments_for_target(&target.id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn codex_w8_w1_13_batch_dry_run_matches_live_intra_batch_identity_warnings() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-batch-dup");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:batch-dup",
            &profile_skills,
            None,
        );
        let h1 = create_skill(&store, "sk-b1", "handoff", "handoff", "v1");
        let h2 = create_skill(&store, "sk-b2", "handoff-2", "handoff", "v2");

        let dry = batch_deploy_to_target(
            &store,
            &[h1.id.clone(), h2.id.clone()],
            &target.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(dry.ok);
        assert_eq!(dry.deployed.len(), 2);
        assert!(dry.deployed[0].identity_warnings.is_empty());
        assert_eq!(dry.deployed[1].identity_warnings.len(), 1);
        assert_eq!(
            dry.deployed[1].identity_warnings[0]
                .colliding_skill_id
                .as_deref(),
            Some("sk-b1")
        );

        let live = batch_deploy_to_target(
            &store,
            &[h1.id.clone(), h2.id.clone()],
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(live.ok);
        assert_eq!(live.deployed.len(), 2);
        assert!(live.deployed[0].identity_warnings.is_empty());
        assert_eq!(live.deployed[1].identity_warnings.len(), 1);
        assert_eq!(
            live.deployed[1].identity_warnings[0].colliding_skill_id,
            dry.deployed[1].identity_warnings[0].colliding_skill_id
        );
        assert_eq!(
            live.deployed[1].identity_warnings[0].colliding_relative_path,
            dry.deployed[1].identity_warnings[0].colliding_relative_path
        );
    }

    fn create_dir_link_for_test(src: &Path, dst: &Path) {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).unwrap();
        }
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
    }

    fn host_fs_supports_distinct_siblings(dir: &Path) -> bool {
        let probe_a = dir.join("__probe_Straße");
        let probe_b = dir.join("__probe_STRASSE");
        let _ = fs::remove_dir_all(&probe_a);
        let _ = fs::remove_dir_all(&probe_b);
        if fs::create_dir_all(&probe_a).is_err() {
            return false;
        }
        let b_absent_initially = !probe_b.exists();
        let created_b = b_absent_initially && fs::create_dir(&probe_b).is_ok();
        let distinct = created_b
            && !skill_identity::same_physical_entry_non_waking(&probe_a, &probe_b);
        let _ = fs::remove_dir_all(&probe_a);
        let _ = fs::remove_dir_all(&probe_b);
        distinct
    }

    #[test]
    fn r2_05_deploy_refuses_stopped_wsl_leaf_and_ancestor_alias_without_waking() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let skill = create_skill(&store, "sk-r205", "wsl-guard-skill", "wsl-guard-skill", "v1");

        // (a) Local target containing a leaf symlink pointing into an offline root:
        //     both `dry_run: true` and live deploy must refuse with `TargetConflict`
        //     and perform ZERO OS syscalls on `offline_root`.
        let offline_root = scratch.path().join("offline_root");
        let offline_skill = offline_root.join("wsl-guard-skill");
        fs::create_dir_all(&offline_skill).unwrap();
        fs::write(offline_skill.join("SKILL.md"), "---\nname: wsl-guard-skill\n---\n").unwrap();

        let local_root = scratch.path().join("local-target");
        fs::create_dir_all(&local_root).unwrap();
        let leaf_link = local_root.join("wsl-guard-skill");
        create_dir_link_for_test(&offline_skill, &leaf_link);

        let local_target =
            register_hermes_profile(&store, "instance:hermes:profile:local-r205", &local_root, None);

        // (b) Target whose root is behind an ancestor symlink into `offline_root`.
        let parent_dir = scratch.path().join("alias-parent");
        let alias_dir = parent_dir.join("alias");
        create_dir_link_for_test(&offline_root, &alias_dir);
        let alias_target = register_hermes_profile(
            &store,
            "instance:hermes:profile:alias-r205",
            &alias_dir,
            None,
        );

        let _offline = skill_identity::OfflineRootGuard::new(vec![offline_root.clone()]);
        let log_guard = skill_identity::FsAccessLogGuard::start();

        for dry_run in [true, false] {
            let err_leaf = deploy_skill_to_target(
                &store,
                &skill.id,
                &local_target.id,
                TargetDeployOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .expect_err("deploy over leaf link to offline root must refuse");
            assert_eq!(err_leaf.kind, ErrorKind::TargetConflict);

            let err_alias = deploy_skill_to_target(
                &store,
                &skill.id,
                &alias_target.id,
                TargetDeployOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .expect_err("deploy into target behind ancestor link to offline root must refuse");
            assert_eq!(err_alias.kind, ErrorKind::InvalidInput);
        }

        let offline_str = offline_root.to_string_lossy();
        for p in log_guard.snapshot() {
            let ps = p.to_string_lossy();
            assert!(
                !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none(),
                "zero OS syscalls may touch offline_root during deploy, saw {}",
                p.display()
            );
        }
    }

    #[test]
    fn r2_06_undeploy_refuses_and_preserves_copy_edited_after_planning() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let profile_skills = scratch.path().join("hermes-r206-undeploy");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:r206-undeploy",
            &profile_skills,
            Some("copy"),
        );
        let skill = create_skill(&store, "sk-r206-u", "edit-race", "edit-race", "v1");

        let deployed = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let dest = PathBuf::from(&deployed.target_path);
        assert!(dest.join("SKILL.md").exists());

        // Plan undeploy while the copy is clean, then simulate an external editor
        // writing `notes.txt` before `execute_undeploy_plan` runs.
        let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
            &store,
            &target.id,
            &skill.id,
            "test undeploy post-plan edit",
        )
        .unwrap();
        let plan = plan_target_undeploy(
            &store,
            &reloaded_skill,
            &snapshot,
            &TargetUndeployOptions::default(),
        )
        .unwrap()
        .expect("undeploy plan should exist");

        fs::write(dest.join("notes.txt"), "unsaved user notes").unwrap();

        let err = execute_undeploy_plan(&store, &reloaded_skill, &snapshot.target, plan)
            .expect_err("undeploy must refuse when copy changed after planning");
        assert_eq!(err.kind, ErrorKind::TargetConflict);
        assert_eq!(
            fs::read_to_string(dest.join("notes.txt")).unwrap(),
            "unsaved user notes",
            "user notes written after planning must survive at dest_path"
        );
        assert_eq!(
            store.list_deployments_for_target(&target.id).unwrap().len(),
            1,
            "deployment row must remain in SQLite when undeploy aborts"
        );
    }

    #[test]
    fn r2_06_deploy_rollback_preserves_external_replacement_link_and_surfaces_recovery_path() {
        let scratch = central_repo::Scratch::new();
        let db_path = scratch.path().join("db.sqlite");
        let store = SkillStore::new(&db_path).unwrap();
        let profile_skills = scratch.path().join("hermes-r206-rb");
        fs::create_dir_all(&profile_skills).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:r206-rb",
            &profile_skills,
            Some("symlink"),
        );
        let skill = create_skill(&store, "sk-r206-rb", "rb-link", "rb-link", "v1");
        let dest_path = profile_skills.join("rb-link");
        let external_dir = scratch.path().join("external-override");
        fs::create_dir_all(&external_dir).unwrap();
        fs::write(external_dir.join("marker.txt"), "external").unwrap();

        // Seed an existing copy at `dest_path` owned by this target so converting to
        // symlink creates a real backup that rollback must preserve.
        deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions {
                mode_override: Some("copy".to_string()),
                ..Default::default()
            },
        )
        .unwrap();

        // Force SQLite update to fail after disk publication, and replace `dest_path`
        // with a different external symlink right after publication so rollback sees
        // an externally replaced link.
        store
            .in_write_transaction(|conn| {
                conn.execute_batch(
                    "CREATE TEMP TRIGGER fail_dep_update_r206
                     BEFORE UPDATE ON deployments
                     BEGIN
                         SELECT RAISE(ABORT, 'injected_r206_commit_failure');
                     END;",
                )?;
                Ok(())
            })
            .unwrap();

        let external_clone = external_dir.clone();
        let _hook = AfterDeployPublishHookGuard::set(move |dest| {
            let _ = sync_engine::remove_target(dest);
            create_dir_link_for_test(&external_clone, dest);
        });

        let err = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions {
                mode_override: Some("symlink".to_string()),
                ..Default::default()
            },
        )
        .expect_err("injected SQLite trigger must fail deploy and run rollback");
        drop(_hook);

        store
            .in_write_transaction(|conn| {
                conn.execute_batch("DROP TRIGGER IF EXISTS temp.fail_dep_update_r206;")?;
                Ok(())
            })
            .unwrap();

        // External replacement link must survive untouched at `dest_path`!
        let live_target = fs::read_link(&dest_path).expect("external symlink must survive");
        assert!(
            skill_identity::same_physical_dir_root_non_waking(&dest_path, &external_dir),
            "dest_path must still point to external_dir, got {}",
            live_target.display()
        );
        // Error message must expose the rollback recovery note (never discarded!).
        assert!(
            err.message.contains("rollback:") && err.message.contains("preserved at"),
            "error must report rollback recovery path, got: {}",
            err.message
        );
    }

    #[test]
    fn r2_07_volume_aware_physical_entry_identity_distinguishes_strasse_and_matches_aliases() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let shared_root = scratch.path().join("r207-shared-root");
        fs::create_dir_all(&shared_root).unwrap();

        let target_a = register_hermes_profile(
            &store,
            "instance:hermes:profile:r207-a",
            &shared_root,
            Some("copy"),
        );
        let alias_root = scratch.path().join("r207-alias-root");
        create_dir_link_for_test(&shared_root, &alias_root);
        let target_b = register_hermes_profile(
            &store,
            "instance:hermes:profile:r207-b",
            &shared_root,
            Some("copy"),
        );

        // Verify volume-aware parent-symlink alias resolution directly at entry & root level.
        assert!(skill_identity::same_physical_dir_root_non_waking(
            &shared_root,
            &alias_root
        ));

        // 1. Distinct Unicode siblings (`Straße` vs `STRASSE`) when host FS allows both
        //    (Windows NTFS & Linux ext4): deploying/refreshing/undeploying one must NEVER
        //    synchronize pins with or treat the other as a survivor.
        if host_fs_supports_distinct_siblings(&shared_root) {
            let sk_a = create_skill(&store, "sk-strasse-lower", "Straße", "strasse-a", "v1-a");
            let sk_b = create_skill(&store, "sk-strasse-upper", "STRASSE", "strasse-b", "v1-b");

            let d_a = deploy_skill_to_target(
                &store,
                &sk_a.id,
                &target_a.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            let d_b = deploy_skill_to_target(
                &store,
                &sk_b.id,
                &target_b.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            assert!(shared_root.join("Straße").join("SKILL.md").exists());
            assert!(shared_root.join("STRASSE").join("SKILL.md").exists());
            assert!(
                !skill_identity::same_physical_entry_non_waking(
                    &shared_root.join("Straße"),
                    &alias_root.join("STRASSE")
                ),
                "distinct NTFS/ext4 directories Straße and STRASSE must not collide even across parent alias"
            );
            assert!(
                skill_identity::same_physical_entry_non_waking(
                    &shared_root.join("Straße"),
                    &alias_root.join("Straße")
                ),
                "same physical directory via parent alias must match"
            );

            // Refresh `Straße` after updating its library content; `STRASSE`'s OID & mode stay untouched.
            fs::write(
                Path::new(&sk_a.central_path).join("SKILL.md"),
                "---\nname: strasse-a\ndescription: test\n---\nv2-a\n",
            )
            .unwrap();
            let d_a2 = deploy_skill_to_target(
                &store,
                &sk_a.id,
                &target_a.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            assert_ne!(d_a2.deployed_tree_oid, d_a.deployed_tree_oid);
            let dep_b_after = store
                .get_deployment(d_b.deployment_id.as_deref().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(dep_b_after.deployed_tree_oid, d_b.deployed_tree_oid);

            // Undeploying `Straße` MUST remove `Straße` from disk (NOT treat `STRASSE` as survivor!).
            let un_a = undeploy_skill_from_target(
                &store,
                &sk_a.id,
                &target_a.id,
                TargetUndeployOptions::default(),
            )
            .unwrap();
            assert!(un_a.removed_from_disk);
            assert!(!shared_root.join("Straße").exists());
            assert!(shared_root.join("STRASSE").join("SKILL.md").exists());

            let un_b = undeploy_skill_from_target(
                &store,
                &sk_b.id,
                &target_b.id,
                TargetUndeployOptions::default(),
            )
            .unwrap();
            assert!(un_b.removed_from_disk);
            assert!(!shared_root.join("STRASSE").exists());
        }

        // 2. Genuine parent-directory symlink alias across target_a and target_b:
        //    refresh syncs sibling OID/pins, and single-reader undeploy preserves disk
        //    in BOTH directions (`target_a` first, then `target_b` first).
        let sk_alias = create_skill(&store, "sk-r207-alias", "DemoSkill", "demo-skill", "v1");
        deploy_skill_to_target(&store, &sk_alias.id, &target_a.id, TargetDeployOptions::default())
            .unwrap();
        let d_b = deploy_skill_to_target(
            &store,
            &sk_alias.id,
            &target_b.id,
            TargetDeployOptions::default(),
        )
        .unwrap();

        fs::write(
            Path::new(&sk_alias.central_path).join("SKILL.md"),
            "---\nname: demo-skill\ndescription: test\n---\nv2\n",
        )
        .unwrap();
        let d_a2 = deploy_skill_to_target(
            &store,
            &sk_alias.id,
            &target_a.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let b_row = store
            .get_deployment(d_b.deployment_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            b_row.deployed_tree_oid, d_a2.deployed_tree_oid,
            "refreshing aliased physical directory via target_a must sync target_b's pin/OID"
        );

        let un_b = undeploy_skill_from_target(
            &store,
            &sk_alias.id,
            &target_b.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(!un_b.removed_from_disk, "target_a survives so disk must stay");
        assert!(shared_root.join("DemoSkill").exists());

        let un_a = undeploy_skill_from_target(
            &store,
            &sk_alias.id,
            &target_a.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un_a.removed_from_disk);
        assert!(!shared_root.join("DemoSkill").exists());
    }

    #[test]
    fn r2_08_primary_global_deploy_protects_occupied_secondary_legacy_projection() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let primary_dir = scratch.path().join("r208-primary");
        let secondary_dir = scratch.path().join("r208-secondary");
        fs::create_dir_all(&primary_dir).unwrap();
        fs::create_dir_all(&secondary_dir).unwrap();

        let primary = register_custom_global(
            &store,
            "review_r208",
            "Review R208",
            &primary_dir.to_string_lossy(),
        );
        let secondary = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:review_r208:legacy:2".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "review_r208".to_string(),
                instance_key: Some("legacy:2".to_string()),
                project_id: None,
                display_name: "Review R208 (legacy)".to_string(),
                skills_dir: secondary_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "legacy_migration".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let skill = create_skill(&store, "sk-r208", "r208-skill", "r208-skill", "v1");

        // Seed a v10-representable secondary placement (unified + legacy `skill_targets` row)
        // with NO primary placement.
        let sec_skill_dir = secondary_dir.join("r208-skill");
        fs::create_dir_all(&sec_skill_dir).unwrap();
        fs::write(
            sec_skill_dir.join("SKILL.md"),
            "---\nname: r208-skill\ndescription: test\n---\nv1\n",
        )
        .unwrap();
        let oid = baseline::write_managed_deployment_tree(&sec_skill_dir).unwrap();
        baseline::pin_deployment_tree("dep-sec-r208", &oid).unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-sec-r208".to_string(),
                skill_id: skill.id.clone(),
                target_id: secondary.id.clone(),
                relative_path: "r208-skill".to_string(),
                target_path: sec_skill_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: Some(oid),
            })
            .unwrap();
        store
            .in_write_transaction(|conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at)
                     VALUES (?1, ?2, ?3, ?4, 'copy', 'ok', 1)",
                    params![
                        "dep-sec-r208",
                        skill.id,
                        "review_r208",
                        sec_skill_dir.to_string_lossy().to_string()
                    ],
                )?;
                Ok(())
            })
            .unwrap();

        // 1. Primary deploy (both dry_run and live) MUST refuse with TargetConflict
        //    without displacing secondary's `skill_targets` projection!
        for dry_run in [true, false] {
            let err = deploy_skill_to_target(
                &store,
                &skill.id,
                &primary.id,
                TargetDeployOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .expect_err("primary global deploy must refuse while secondary owns legacy projection");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
        }
        assert!(!primary_dir.join("r208-skill").exists());
        let leg_after_refusal = store
            .get_all_targets()
            .unwrap()
            .into_iter()
            .find(|t| t.skill_id == skill.id && t.tool == "review_r208")
            .expect("secondary legacy skill_targets row must survive");
        assert!(target_registry::same_platform_path(
            &leg_after_refusal.target_path,
            &sec_skill_dir.to_string_lossy()
        ));

        // 2. Undeploying primary while secondary owns it must be a no-op leaving secondary intact.
        let noop = undeploy_skill_from_target(
            &store,
            &skill.id,
            &primary.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(!noop.changed);
        assert!(sec_skill_dir.exists());

        // 3. Undeploying secondary removes both its disk dir and `skill_targets` row,
        //    after which deploying primary succeeds cleanly.
        let un_sec = undeploy_skill_from_target(
            &store,
            &skill.id,
            &secondary.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un_sec.removed_from_disk);
        assert!(!sec_skill_dir.exists());
        assert!(store
            .get_all_targets()
            .unwrap()
            .into_iter()
            .all(|t| !(t.skill_id == skill.id && t.tool == "review_r208")));

        let d_pri = deploy_skill_to_target(
            &store,
            &skill.id,
            &primary.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(d_pri.changed);
        assert!(primary_dir.join("r208-skill").join("SKILL.md").exists());
    }

    #[test]
    fn r2_09_in_tx_cas_catches_concurrent_disable_and_retarget() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let dir_a = scratch.path().join("r209-dir-a");
        let dir_b = scratch.path().join("r209-dir-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:r209",
            &dir_a,
            Some("copy"),
        );
        let skill = create_skill(&store, "sk-r209", "cas-skill", "cas-skill", "v1");

        // (a) Plan deploy under lock, then disable target in SQLite (bumping epoch),
        //     then run `execute_deploy_plan` -> must fail with TargetConflict, roll back disk,
        //     and commit zero deployment rows!
        {
            let (_lock, snapshot, reloaded_skill) =
                acquire_target_lock_and_reload(&store, &target.id, &skill.id, "test r209 disable")
                    .unwrap();
            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();

            store
                .set_deployment_target_enabled(&snapshot.target.id, false)
                .unwrap();

            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("concurrent disable after planning must fail CAS in write tx");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(!dir_a.join("cas-skill").exists(), "disk slot must roll back");
            assert!(store
                .list_deployments_for_target(&target.id)
                .unwrap()
                .is_empty());
        }

        // Re-enable, plan again, then retarget `skills_dir` to `dir_b` after planning.
        store
            .set_deployment_target_enabled(&target.id, true)
            .unwrap();
        {
            let (_lock, snapshot, reloaded_skill) =
                acquire_target_lock_and_reload(&store, &target.id, &skill.id, "test r209 retarget")
                    .unwrap();
            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();

            let mut retargeted = snapshot.target.clone();
            retargeted.skills_dir = dir_b.to_string_lossy().to_string();
            store.upsert_deployment_target(&retargeted).unwrap();

            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("concurrent retarget after planning must fail CAS in write tx");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(!dir_a.join("cas-skill").exists());
            assert!(store
                .list_deployments_for_target(&target.id)
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn r2_10_repeat_deploy_retires_stale_inbox_without_mutating_retired_scenario_skill_tools() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let tool_dir = scratch.path().join("r210-tool-skills");
        fs::create_dir_all(&tool_dir).unwrap();
        let target =
            register_custom_global(&store, "r210tool", "R210 Tool", &tool_dir.to_string_lossy());
        let skill = create_skill(&store, "sk-r210", "preset-skill", "preset-skill", "v1");

        // Seed a legacy `scenario_skill_tools` row (OFF): v12 retires active-preset
        // toggle write-through, so deploy/undeploy must leave it untouched.
        store
            .in_write_transaction(|conn| {
                conn.execute(
                    "INSERT INTO scenarios (id, name, description, icon, sort_order, created_at, updated_at)
                     VALUES ('sc-r210', 'Legacy R210', NULL, NULL, 0, 1, 1)",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO scenario_skills (scenario_id, skill_id, added_at) VALUES ('sc-r210', ?1, 1)",
                    params![skill.id],
                )?;
                conn.execute(
                    "INSERT INTO scenario_skill_tools (scenario_id, skill_id, tool, enabled, updated_at)
                     VALUES ('sc-r210', ?1, 'r210tool', 0, 1)",
                    params![skill.id],
                )?;
                Ok(())
            })
            .unwrap();

        let d_ok = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(d_ok.changed);
        let toggle_after_deploy = store
            .get_scenario_skill_tool_toggles("sc-r210", &skill.id)
            .unwrap()
            .into_iter()
            .find(|t| t.tool == "r210tool")
            .unwrap()
            .enabled;
        assert!(
            !toggle_after_deploy,
            "v12 target_deploy must not write through to retired scenario_skill_tools"
        );

        // Seed stale Inbox observation on the managed slot + ExternalOwned observation on
        // another slot -> repeat deploy (`already_current`) retires stale Inbox row and
        // preserves ExternalOwned.
        store
            .upsert_target_entry(&target_registry::TargetEntryRecord {
                id: "ent-stale-inbox-r210".to_string(),
                target_id: target.id.clone(),
                relative_path: "preset-skill".to_string(),
                found_path: tool_dir.join("preset-skill").to_string_lossy().to_string(),
                frontmatter_name: Some("preset-skill".to_string()),
                fingerprint: skill.content_hash.clone(),
                ownership_class: OwnershipClass::AgentAuthored,
                user_disposition: UserDisposition::Inbox,
                matched_skill_id: Some(skill.id.clone()),
                owner_hint: None,
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();
        store
            .upsert_target_entry(&target_registry::TargetEntryRecord {
                id: "ent-ext-keep-r210".to_string(),
                target_id: target.id.clone(),
                relative_path: "other-ext-skill".to_string(),
                found_path: tool_dir.join("other-ext-skill").to_string_lossy().to_string(),
                frontmatter_name: Some("other-ext-skill".to_string()),
                fingerprint: None,
                ownership_class: OwnershipClass::ThirdParty,
                user_disposition: UserDisposition::ExternalOwned,
                matched_skill_id: None,
                owner_hint: Some("dev_override".to_string()),
                link_target: None,
                first_seen_at: 1,
                last_seen_at: 1,
            })
            .unwrap();

        let d_repeat = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(!d_repeat.changed);
        let remaining_entries = store.list_target_entries(Some(&target.id)).unwrap();
        assert!(
            remaining_entries.iter().all(|e| e.id != "ent-stale-inbox-r210"),
            "stale inbox row for managed slot must be retired on repeat deploy"
        );
        assert!(
            remaining_entries.iter().any(|e| e.id == "ent-ext-keep-r210"),
            "ExternalOwned entry must be preserved"
        );

        let un_ok = undeploy_skill_from_target(
            &store,
            &skill.id,
            &target.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(un_ok.removed_from_disk);
    }

    #[test]
    fn r2_11_cross_reader_external_owned_blocks_deploy_and_undeploy() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let shared_root = scratch.path().join("r211-shared");
        fs::create_dir_all(&shared_root).unwrap();

        let reader_a = register_hermes_profile(
            &store,
            "instance:hermes:profile:r211-a",
            &shared_root,
            Some("symlink"),
        );
        let reader_b = register_hermes_profile(
            &store,
            "instance:hermes:profile:r211-b",
            &shared_root,
            Some("symlink"),
        );
        let skill = create_skill(&store, "sk-r211", "ext-shared", "ext-shared", "v1");

        // Deploy symlink via BOTH readers A and B at the same physical root.
        let d_a = deploy_skill_to_target(
            &store,
            &skill.id,
            &reader_a.id,
            TargetDeployOptions {
                mode_override: Some("symlink".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let _d_b = deploy_skill_to_target(
            &store,
            &skill.id,
            &reader_b.id,
            TargetDeployOptions {
                mode_override: Some("symlink".to_string()),
                ..Default::default()
            },
        )
        .unwrap();

        // Mark slot `ExternalOwned` on reader A (`forget_deployment_locked(..., true)`).
        let forgotten = target_sync::forget_deployment_locked(
            &store,
            d_a.deployment_id.as_deref().unwrap(),
            true,
        )
        .unwrap();
        assert!(forgotten.is_some());

        // Deploying via reader B (even though B still has a managed deployment row!) must refuse.
        let dep_err = deploy_skill_to_target(
            &store,
            &skill.id,
            &reader_b.id,
            TargetDeployOptions::default(),
        )
        .expect_err("reader B must respect reader A's ExternalOwned disposition on deploy");
        assert_eq!(dep_err.kind, ErrorKind::TargetConflict);

        // Undeploying via reader B (which would remove the physical disk entry) must also refuse!
        let un_err = undeploy_skill_from_target(
            &store,
            &skill.id,
            &reader_b.id,
            TargetUndeployOptions::default(),
        )
        .expect_err("reader B must respect reader A's ExternalOwned disposition on undeploy");
        assert_eq!(un_err.kind, ErrorKind::TargetConflict);

        // Disk link and reader A's ExternalOwned observation remain intact.
        assert!(shared_root.join("ext-shared").exists());
        let a_entries = store.list_target_entries(Some(&reader_a.id)).unwrap();
        assert!(a_entries
            .iter()
            .any(|e| e.user_disposition == UserDisposition::ExternalOwned));
    }

    #[test]
    fn r2_12_shared_copy_update_advances_sibling_project_reconcile_epoch() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let shared_root = scratch.path().join("r212-project-shared");
        fs::create_dir_all(&shared_root).unwrap();

        let profile_target = register_hermes_profile(
            &store,
            "instance:hermes:profile:r212",
            &shared_root,
            Some("copy"),
        );
        store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: "proj-r212".to_string(),
                name: "Linked Project R212".to_string(),
                path: shared_root.to_string_lossy().to_string(),
                workspace_type: "linked".to_string(),
                linked_agent_key: Some("claude_code".to_string()),
                linked_agent_name: Some("Claude Code".to_string()),
                disabled_path: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let linked_project_target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "linked:proj-r212:shared".to_string(),
                kind: TargetKind::LinkedWorkspace,
                agent_key: "claude_code".to_string(),
                instance_key: Some("shared".to_string()),
                project_id: Some("proj-r212".to_string()),
                display_name: "Linked Project R212".to_string(),
                skills_dir: shared_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let skill = create_skill(&store, "sk-r212", "epoch-skill", "epoch-skill", "v1");
        deploy_skill_to_target(
            &store,
            &skill.id,
            &profile_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        deploy_skill_to_target(
            &store,
            &skill.id,
            &linked_project_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();

        let epoch_key = "project_reconcile_epoch:proj-r212";
        let epoch_before: u64 = store
            .get_setting(epoch_key)
            .unwrap()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);

        // Update library and refresh copy via the PROFILE target (project_id == None):
        // linked project's reconcile epoch MUST advance by 1!
        fs::write(
            Path::new(&skill.central_path).join("SKILL.md"),
            "---\nname: epoch-skill\ndescription: test\n---\nv2\n",
        )
        .unwrap();
        deploy_skill_to_target(
            &store,
            &skill.id,
            &profile_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let epoch_after_refresh: u64 = store
            .get_setting(epoch_key)
            .unwrap()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        assert_eq!(
            epoch_after_refresh,
            epoch_before + 1,
            "refreshing shared copy via profile target must bump sibling project reconcile epoch by 1"
        );

        // Convert mode (copy -> symlink) via the profile target -> epoch advances by 1 again!
        deploy_skill_to_target(
            &store,
            &skill.id,
            &profile_target.id,
            TargetDeployOptions {
                mode_override: Some("symlink".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let epoch_after_convert: u64 = store
            .get_setting(epoch_key)
            .unwrap()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        assert_eq!(
            epoch_after_convert,
            epoch_after_refresh + 1,
            "converting shared copy mode via profile target must bump sibling project reconcile epoch by 1"
        );
    }

    #[test]
    fn r2_13_global_placeholder_root_does_not_self_collide() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let review_dir = scratch.path().join("r213-review-skills");
        fs::create_dir_all(&review_dir).unwrap();
        let _registered = register_custom_global(
            &store,
            "review_r213",
            "Review R213",
            &review_dir.to_string_lossy(),
        );

        // Register `global:review_r213` with the shipped `global://review_r213` placeholder!
        let target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:review_r213".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "review_r213".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Review R213".to_string(),
                skills_dir: "global://review_r213".to_string(),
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

        let sk1 = create_skill(&store, "sk-r213-1", "review-one", "shared-review", "v1");
        let sk2 = create_skill(&store, "sk-r213-2", "review-two", "shared-review", "v2");

        // 1. First deploy emits 0 warnings.
        let d1 = deploy_skill_to_target(
            &store,
            &sk1.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(d1.identity_warnings.is_empty());

        // 2. Unchanged repeat deploy emits 0 warnings (must NOT self-collide!).
        let d1_repeat = deploy_skill_to_target(
            &store,
            &sk1.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(
            d1_repeat.identity_warnings.is_empty(),
            "repeat deploy on global:// placeholder must emit 0 warnings, got {:?}",
            d1_repeat.identity_warnings
        );

        // 3. Second distinct skill with the same frontmatter `name` emits 1 warning.
        let d2 = deploy_skill_to_target(
            &store,
            &sk2.id,
            &target.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            d2.identity_warnings.len(),
            1,
            "second distinct skill sharing frontmatter name on global:// placeholder must emit 1 warning, got {:?}",
            d2.identity_warnings
        );
        assert_eq!(
            d2.identity_warnings[0].colliding_skill_id.as_deref(),
            Some("sk-r213-1")
        );
    }

    #[test]
    fn signoff_retarget_after_locked_reload_before_plan() {
        let scratch = central_repo::Scratch::new();
        let db_path = scratch.path().join("db.sqlite");
        let store = SkillStore::new(&db_path).unwrap();
        let first = scratch.path().join("first");
        let second = scratch.path().join("second");
        let third = scratch.path().join("third");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::create_dir_all(&third).unwrap();

        let target = register_hermes_profile(
            &store,
            "instance:hermes:profile:signoff-r209",
            &first,
            Some("copy"),
        );
        let skill = create_skill(&store, "sk-signoff-r209", "demo", "demo", "v1");

        // 1. Retarget `first -> second` AFTER `acquire_target_lock_and_reload`
        //    and BEFORE `plan_target_deploy` + `execute_deploy_plan`:
        //    must fail with TargetConflict, leaving both `first` and `second`
        //    untouched and zero deployment rows committed.
        {
            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "signoff retarget before plan",
            )
            .unwrap();

            let mut retargeted = snapshot.target.clone();
            retargeted.skills_dir = second.to_string_lossy().to_string();
            store.upsert_deployment_target(&retargeted).unwrap();

            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();
            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("retarget between locked reload and planning must fail");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(!first.join("demo").exists(), "stale root must stay untouched");
            assert!(!second.join("demo").exists(), "new root must stay untouched");
            assert!(store
                .list_deployments_for_target(&target.id)
                .unwrap()
                .is_empty());
        }

        // 2. Disable target AFTER `acquire_target_lock_and_reload` and BEFORE
        //    `plan_target_deploy` + `execute_deploy_plan`: must fail with TargetConflict.
        {
            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "signoff disable before plan",
            )
            .unwrap();

            store
                .set_deployment_target_enabled(&snapshot.target.id, false)
                .unwrap();

            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();
            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("disable between locked reload and planning must fail");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(!second.join("demo").exists());
            assert!(store
                .list_deployments_for_target(&target.id)
                .unwrap()
                .is_empty());
        }

        // 3. Re-enable and retarget AFTER Phase 1 disk publish (before Phase 3
        //    SQLite commit) via hook -> in-tx CAS must fail and roll back disk.
        store
            .set_deployment_target_enabled(&target.id, true)
            .unwrap();
        {
            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "signoff retarget after publish",
            )
            .unwrap();
            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();

            let db_path_hook = db_path.clone();
            let mut retargeted_hook = snapshot.target.clone();
            retargeted_hook.skills_dir = third.to_string_lossy().to_string();
            let _hook = AfterDeployPublishHookGuard::set(move |_dest| {
                let hook_store = SkillStore::new(&db_path_hook).unwrap();
                hook_store.upsert_deployment_target(&retargeted_hook).unwrap();
            });

            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("retarget after disk publish must fail in-tx CAS and roll back");
            drop(_hook);
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(
                !second.join("demo").exists(),
                "published directory at stale root must roll back cleanly"
            );
            assert!(!third.join("demo").exists());
            assert!(store
                .list_deployments_for_target(&target.id)
                .unwrap()
                .is_empty());
        }

        // 4. Deploy cleanly to `third`, then retarget AFTER locked reload and
        //    BEFORE both repeat deploy (`already_current`) and `plan_target_undeploy`.
        let deployed = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(deployed.changed);
        assert!(third.join("demo").join("SKILL.md").exists());

        {
            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "signoff repeat deploy retarget before plan",
            )
            .unwrap();

            let mut retargeted = snapshot.target.clone();
            retargeted.skills_dir = first.to_string_lossy().to_string();
            store.upsert_deployment_target(&retargeted).unwrap();

            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();
            assert!(plan.already_current);
            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("repeat already_current deploy must also reject retarget before plan");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
        }

        // Restore target root to `third`, then test undeploy retarget after reload before plan.
        {
            let mut back_to_third = store.get_deployment_target(&target.id).unwrap().unwrap();
            back_to_third.skills_dir = third.to_string_lossy().to_string();
            store.upsert_deployment_target(&back_to_third).unwrap();

            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "signoff undeploy retarget before plan",
            )
            .unwrap();

            let mut retargeted = snapshot.target.clone();
            retargeted.skills_dir = second.to_string_lossy().to_string();
            store.upsert_deployment_target(&retargeted).unwrap();

            let plan = plan_target_undeploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetUndeployOptions::default(),
            )
            .unwrap()
            .expect("undeploy plan built from snapshot");
            let err = execute_undeploy_plan(&store, &reloaded_skill, &snapshot.target, plan)
                .expect_err("undeploy must reject retarget between locked reload and planning");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(
                third.join("demo").join("SKILL.md").exists(),
                "deployed copy must remain untouched on refused undeploy"
            );
            assert_eq!(
                store.list_deployments_for_target(&target.id).unwrap().len(),
                1
            );
        }
    }

    #[test]
    fn signoff_root_preflight_returns_error_for_exhausted_budget() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let skill = create_skill(&store, "sk-signoff-r205", "budget-skill", "budget-skill", "v1");

        // Build an 18-hop (> MAX_LINK_HOPS = 16) local symlink chain ending at `offline_root`.
        let offline_root = scratch.path().join("offline_budget_terminal");
        fs::create_dir_all(&offline_root).unwrap();
        let mut prev = offline_root.clone();
        for idx in (0..18).rev() {
            let link = scratch.path().join(format!("hop_{idx}"));
            create_dir_link_for_test(&prev, &link);
            prev = link;
        }
        let exhausted_root = prev;

        let exhausted_target = register_hermes_profile(
            &store,
            "instance:hermes:profile:signoff-r205-exhausted",
            &exhausted_root,
            Some("copy"),
        );

        // Also register a target with a valid `skills_dir` whose `disabled_dir` is hop-exhausted.
        let valid_skills_dir = scratch.path().join("valid-skills-dir");
        fs::create_dir_all(&valid_skills_dir).unwrap();
        let mut bad_disabled_target = register_hermes_profile(
            &store,
            "instance:hermes:profile:signoff-r205-bad-disabled",
            &valid_skills_dir,
            Some("copy"),
        );
        bad_disabled_target.disabled_dir = Some(exhausted_root.to_string_lossy().to_string());
        store
            .upsert_deployment_target(&bad_disabled_target)
            .unwrap();

        let _offline = skill_identity::OfflineRootGuard::new(vec![offline_root.clone()]);
        assert!(matches!(
            skill_identity::resolve_path_non_waking(&exhausted_root, true, true),
            NonWakingPathStatus::HopLimitOrLoop { .. }
        ));

        let _ = safety::take_fs_probes();
        let log_guard = skill_identity::FsAccessLogGuard::start();

        // 1. Deploy dry-run AND live deploy on hop-exhausted `skills_dir` must
        //    fail in preflight BEFORE any containment probe!
        for dry_run in [true, false] {
            let err = deploy_skill_to_target(
                &store,
                &skill.id,
                &exhausted_target.id,
                TargetDeployOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .expect_err("hop-exhausted root must fail preflight");
            assert_eq!(err.kind, ErrorKind::InvalidInput);
        }

        // 2. Undeploy dry-run AND live undeploy on hop-exhausted `skills_dir`
        //    must also fail in preflight BEFORE any containment probe!
        for dry_run in [true, false] {
            let err = undeploy_skill_from_target(
                &store,
                &skill.id,
                &exhausted_target.id,
                TargetUndeployOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .expect_err("hop-exhausted root must fail undeploy preflight");
            assert_eq!(err.kind, ErrorKind::InvalidInput);
        }

        let probes_after_exhausted = safety::take_fs_probes();
        assert!(
            probes_after_exhausted.is_empty(),
            "containment must never probe an unresolved hop-exhausted root, got: {probes_after_exhausted:?}"
        );

        // 3. Hop-exhausted `disabled_dir` must never be probed by containment either.
        for dry_run in [true, false] {
            let err = deploy_skill_to_target(
                &store,
                &skill.id,
                &bad_disabled_target.id,
                TargetDeployOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .expect_err("hop-exhausted disabled_dir must fail preflight");
            assert_eq!(err.kind, ErrorKind::InvalidInput);
        }
        let exhausted_str = exhausted_root.to_string_lossy();
        let offline_str = offline_root.to_string_lossy();
        for probe in safety::take_fs_probes() {
            let ps = probe.to_string_lossy();
            assert!(
                !target_registry::same_platform_path(&ps, &exhausted_str)
                    && !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none(),
                "containment must never probe hop-exhausted or offline root, saw {}",
                probe.display()
            );
        }
        for accessed in log_guard.snapshot() {
            let ps = accessed.to_string_lossy();
            assert!(
                !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none(),
                "zero OS syscalls may touch offline_root, saw {}",
                accessed.display()
            );
        }

        // 4. Valid not-yet-created missing root (e.g. fresh `~/.agents/skills`)
        //    must still pass root preflight cleanly!
        let missing_root = scratch.path().join("not-created-yet").join("skills");
        let missing_target = register_hermes_profile(
            &store,
            "instance:hermes:profile:signoff-r205-missing-tail",
            &missing_root,
            Some("copy"),
        );
        let dry = deploy_skill_to_target(
            &store,
            &skill.id,
            &missing_target.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .expect("valid missing-tail root must still pass preflight");
        assert!(dry.ok && dry.dry_run && dry.changed);
    }

    #[test]
    fn signoff_r2_06_directory_rollback_preserves_occupied_empty_directory_and_reports_backup() {
        let scratch = central_repo::Scratch::new();
        let db_path = scratch.path().join("db.sqlite");
        let store = SkillStore::new(&db_path).unwrap();

        // 1. Direct `sync_engine::rename_noreplace(&backup_dir, &occupied_empty_dir)`:
        //    occupied empty directory keeps its exact OS physical entry identity,
        //    returns AlreadyExists, and backup directory stays intact.
        {
            let backup_dir = scratch.path().join("r206-direct-backup");
            let occupied_empty_dir = scratch.path().join("r206-direct-occupied-empty");
            fs::create_dir_all(&backup_dir).unwrap();
            fs::write(backup_dir.join("SKILL.md"), "backup-v1").unwrap();
            fs::create_dir_all(&occupied_empty_dir).unwrap();

            let id_before = skill_identity::physical_entry_id_for_test(&occupied_empty_dir)
                .expect("occupied empty dir must have OS physical entry identity");

            let err = sync_engine::rename_noreplace(&backup_dir, &occupied_empty_dir)
                .expect_err("rename_noreplace must refuse to replace an occupied empty directory");
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

            let id_after = skill_identity::physical_entry_id_for_test(&occupied_empty_dir)
                .expect("occupied empty dir must survive");
            assert_eq!(
                id_before, id_after,
                "occupied empty directory must preserve its exact OS physical entry identity"
            );
            assert!(
                fs::read_dir(&occupied_empty_dir).unwrap().next().is_none(),
                "occupied empty directory must remain empty"
            );
            assert_eq!(
                fs::read_to_string(backup_dir.join("SKILL.md")).unwrap(),
                "backup-v1",
                "backup directory and its files must stay intact"
            );
        }

        // Helper to extract the recovery backup path after `"preserved at "`.
        let extract_preserved_path = |msg: &str| -> PathBuf {
            let marker = "preserved at ";
            let start = msg
                .rfind(marker)
                .unwrap_or_else(|| panic!("expected '{marker}' in error message, got: {msg}"))
                + marker.len();
            let tail = msg[start..].trim();
            let cleaned = tail.trim_end_matches(')');
            PathBuf::from(cleaned)
        };

        // 2. Undeploy copy-mismatch rollback when an external actor edits the
        //    copy after planning AND creates an empty directory at `dest_path`
        //    right after `set_aside`: occupied empty dir keeps exact OS identity
        //    and the error names the intact recovery backup path.
        {
            let profile_skills = scratch.path().join("hermes-r206-mismatch-empty");
            fs::create_dir_all(&profile_skills).unwrap();
            let target = register_hermes_profile(
                &store,
                "instance:hermes:profile:signoff-r206-mismatch",
                &profile_skills,
                Some("copy"),
            );
            let skill = create_skill(&store, "sk-signoff-r206-m", "rb-mismatch", "rb-mismatch", "v1");
            let deployed = deploy_skill_to_target(
                &store,
                &skill.id,
                &target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            let dest = PathBuf::from(&deployed.target_path);

            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "signoff r206 mismatch",
            )
            .unwrap();
            let plan = plan_target_undeploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetUndeployOptions::default(),
            )
            .unwrap()
            .expect("undeploy plan should exist");

            // External edit causes post-set-aside inventory mismatch.
            fs::write(dest.join("notes.txt"), "external-edit").unwrap();

            // Right after `set_aside` vacates `dest`, external actor creates an empty dir there.
            let captured_id = std::sync::Arc::new(std::sync::Mutex::new(None));
            let captured_id_hook = captured_id.clone();
            let _hook = AfterUndeploySetAsideHookGuard::set(move |d| {
                fs::create_dir(d).unwrap();
                *captured_id_hook.lock().unwrap() = skill_identity::physical_entry_id_for_test(d);
            });

            let err = execute_undeploy_plan(&store, &reloaded_skill, &snapshot.target, plan)
                .expect_err("copy mismatch with occupied empty dir must fail and preserve backup");
            drop(_hook);

            assert_eq!(err.kind, ErrorKind::TargetConflict);
            let id_before = captured_id
                .lock()
                .unwrap()
                .expect("hook must capture empty dir physical identity");
            let id_after = skill_identity::physical_entry_id_for_test(&dest)
                .expect("occupied empty dir must survive at dest");
            assert_eq!(
                id_before, id_after,
                "occupied empty directory at dest must keep its exact OS physical entry identity"
            );
            assert!(fs::read_dir(&dest).unwrap().next().is_none());

            let recovery_dir = extract_preserved_path(&err.message);
            assert!(
                recovery_dir.join("SKILL.md").exists(),
                "saved backup copy must exist at reported recovery path {}",
                recovery_dir.display()
            );
            assert_eq!(
                fs::read_to_string(recovery_dir.join("notes.txt")).unwrap(),
                "external-edit"
            );
            assert_eq!(
                store.list_deployments_for_target(&target.id).unwrap().len(),
                1
            );
        }

        // 3. Undeploy DB-failure rollback when an external actor creates an empty
        //    directory at `dest_path` right after `set_aside` and SQLite DELETE fails:
        //    occupied empty dir keeps exact OS identity and error names recovery path.
        {
            let profile_skills = scratch.path().join("hermes-r206-dbfail-empty");
            fs::create_dir_all(&profile_skills).unwrap();
            let target = register_hermes_profile(
                &store,
                "instance:hermes:profile:signoff-r206-dbfail",
                &profile_skills,
                Some("copy"),
            );
            let skill = create_skill(&store, "sk-signoff-r206-d", "rb-dbfail", "rb-dbfail", "v1");
            let deployed = deploy_skill_to_target(
                &store,
                &skill.id,
                &target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            let dest = PathBuf::from(&deployed.target_path);

            store
                .in_write_transaction(|conn| {
                    conn.execute_batch(
                        "CREATE TEMP TRIGGER fail_dep_delete_signoff_r206
                         BEFORE DELETE ON deployments
                         BEGIN
                             SELECT RAISE(ABORT, 'injected_signoff_r206_delete_failure');
                         END;",
                    )?;
                    Ok(())
                })
                .unwrap();

            let captured_id = std::sync::Arc::new(std::sync::Mutex::new(None));
            let captured_id_hook = captured_id.clone();
            let _hook = AfterUndeploySetAsideHookGuard::set(move |d| {
                fs::create_dir(d).unwrap();
                *captured_id_hook.lock().unwrap() = skill_identity::physical_entry_id_for_test(d);
            });

            let err = undeploy_skill_from_target(
                &store,
                &skill.id,
                &target.id,
                TargetUndeployOptions::default(),
            )
            .expect_err("injected SQLite delete failure must fail undeploy and run rollback");
            drop(_hook);

            store
                .in_write_transaction(|conn| {
                    conn.execute_batch(
                        "DROP TRIGGER IF EXISTS temp.fail_dep_delete_signoff_r206;",
                    )?;
                    Ok(())
                })
                .unwrap();

            assert_eq!(err.kind, ErrorKind::Database);
            assert!(
                err.message.contains("rollback:") && err.message.contains("preserved at "),
                "DB-failure error must report rollback recovery path, got: {}",
                err.message
            );
            let id_before = captured_id
                .lock()
                .unwrap()
                .expect("hook must capture empty dir physical identity");
            let id_after = skill_identity::physical_entry_id_for_test(&dest)
                .expect("occupied empty dir must survive at dest");
            assert_eq!(
                id_before, id_after,
                "occupied empty directory at dest must keep its exact OS physical entry identity"
            );
            assert!(fs::read_dir(&dest).unwrap().next().is_none());

            let recovery_dir = extract_preserved_path(&err.message);
            assert!(
                recovery_dir.join("SKILL.md").exists(),
                "saved backup copy must exist at reported recovery path {}",
                recovery_dir.display()
            );
            assert_eq!(
                store.list_deployments_for_target(&target.id).unwrap().len(),
                1
            );
        }
    }

    #[test]
    fn reviewer_delta_global_root_changes_after_planning() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let first = scratch.path().join("global-first");
        let second = scratch.path().join("global-second");
        let third = scratch.path().join("global-third");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::create_dir_all(&third).unwrap();

        let register_custom_root = |dir: &Path| {
            let defs = vec![tool_adapters::CustomToolDef {
                key: "review_global".to_string(),
                display_name: "Review Global".to_string(),
                skills_dir: dir.to_string_lossy().to_string(),
                project_relative_skills_dir: None,
                category: tool_adapters::ToolCategory::Coding,
                icon: None,
            }];
            store
                .set_setting("custom_tools", &serde_json::to_string(&defs).unwrap())
                .unwrap();
        };
        register_custom_root(&first);

        let target = store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:review_global".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "review_global".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Review Global".to_string(),
                skills_dir: "global://review_global".to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let skill = create_skill(&store, "sk-delta-r209", "demo", "demo", "v1");

        // 1. Exact Codex probe: plan under lock pointing at `first`, switch to
        //    `second` via `commands::tools::apply_tool_skills_dir`, then execute ->
        //    MUST fail closed with TargetConflict, leaving both dirs untouched
        //    and zero deployment rows committed.
        {
            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "delta r209 after planning",
            )
            .unwrap();
            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();
            assert_eq!(
                PathBuf::from(&plan.effective_skills_dir),
                first,
                "plan must resolve global:// placeholder from snapshot"
            );

            crate::commands::tools::apply_tool_skills_dir(
                &store,
                "review_global",
                &second.to_string_lossy(),
            )
            .unwrap();
            assert_eq!(
                tool_adapters::find_adapter_with_store(&store, "review_global")
                    .unwrap()
                    .skills_dir(),
                second
            );

            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("global adapter root change after planning must fail with TargetConflict");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(!first.join("demo").exists(), "stale first root must remain untouched");
            assert!(!second.join("demo").exists(), "new second root must remain untouched");
            assert!(
                store.list_deployments_for_target(&target.id).unwrap().is_empty(),
                "zero deployment rows may be committed on refused deploy"
            );
            assert!(
                store.get_all_targets().unwrap().is_empty(),
                "zero legacy skill_targets rows may be committed on refused deploy"
            );
        }

        // 2. Retarget via `apply_tool_skills_dir` BETWEEN locked reload and planning:
        //    planner must use the snapshot (`second`) and executor must reject
        //    with TargetConflict when DB now points to `third`.
        {
            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "delta r209 between reload and plan",
            )
            .unwrap();

            crate::commands::tools::apply_tool_skills_dir(
                &store,
                "review_global",
                &third.to_string_lossy(),
            )
            .unwrap();

            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();
            assert_eq!(
                PathBuf::from(&plan.effective_skills_dir),
                second,
                "planner must resolve effective global root strictly from the locked snapshot"
            );

            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("retarget between locked reload and planning must fail with TargetConflict");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(!second.join("demo").exists());
            assert!(!third.join("demo").exists());
            assert!(store.list_deployments_for_target(&target.id).unwrap().is_empty());
        }

        // 3. Retarget AFTER Phase 1 disk publish (before Phase 3 write tx):
        //    Phase 3 CAS check must fail closed AND roll back the published copy cleanly.
        {
            let store_for_hook = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
            let first_str = first.to_string_lossy().to_string();
            let _hook = AfterDeployPublishHookGuard::set(move |_dest| {
                crate::commands::tools::apply_tool_skills_dir(
                    &store_for_hook,
                    "review_global",
                    &first_str,
                )
                .unwrap();
            });

            let err = deploy_skill_to_target(
                &store,
                &skill.id,
                &target.id,
                TargetDeployOptions::default(),
            )
            .expect_err("global retarget after publish must fail in Phase 3 CAS");
            drop(_hook);

            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(
                !third.join("demo").exists(),
                "published copy at stale third root must roll back cleanly"
            );
            assert!(!first.join("demo").exists());
            assert!(store.list_deployments_for_target(&target.id).unwrap().is_empty());
        }

        // 4. Deploy cleanly to `first`, then verify both repeat `already_current`
        //    deploy and `undeploy` reject global settings retargeting (`apply_tool_skills_dir`
        //    and direct settings update) with TargetConflict.
        let deployed = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(deployed.changed);
        assert!(first.join("demo").join("SKILL.md").exists());

        // 4a. Repeat `already_current` deploy after settings retarget to `second`.
        {
            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "delta r209 repeat already_current",
            )
            .unwrap();
            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();
            assert!(plan.already_current);

            register_custom_root(&second);
            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("repeat already_current deploy must reject global settings retarget");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(first.join("demo").join("SKILL.md").exists());
            assert!(!second.join("demo").exists());
        }

        // 4b. Undeploy after global settings retarget (both direct settings change
        //     and `apply_tool_skills_dir` path change).
        register_custom_root(&first);
        {
            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "delta r209 undeploy retarget",
            )
            .unwrap();
            let plan = plan_target_undeploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetUndeployOptions::default(),
            )
            .unwrap()
            .expect("undeploy plan should exist");

            register_custom_root(&second);
            let err = execute_undeploy_plan(&store, &reloaded_skill, &snapshot.target, plan)
                .expect_err("undeploy must reject global settings retarget");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
            assert!(
                first.join("demo").join("SKILL.md").exists(),
                "deployed copy at first must remain untouched on refused undeploy"
            );
            assert_eq!(store.list_deployments_for_target(&target.id).unwrap().len(), 1);
        }

        // 4c. Disabling the global tool via `disabled_tools` after planning must
        //     also fail closed with TargetConflict.
        register_custom_root(&first);
        {
            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "delta r209 disable tool after plan",
            )
            .unwrap();
            let plan = plan_target_deploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetDeployOptions::default(),
                &[],
            )
            .unwrap();

            store
                .set_setting(
                    "disabled_tools",
                    &serde_json::to_string(&vec!["review_global"]).unwrap(),
                )
                .unwrap();

            let err = execute_deploy_plan(
                &store,
                &reloaded_skill,
                &snapshot.target,
                snapshot.is_unseeded_shared,
                &TargetDeployOptions::default(),
                plan,
            )
            .expect_err("disabling global tool after planning must fail with TargetConflict");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
        }
    }

    #[test]
    fn reviewer_delta_builtin_root_preflight_precedes_adapter_stat() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let skill = create_skill(&store, "sk-delta-r205", "builtin-budget", "builtin-budget", "v1");

        let home_dir = scratch.path().join("home");
        let cursor_dir = home_dir.join(".cursor");
        fs::create_dir_all(&cursor_dir).unwrap();

        // Place an 18-hop (> MAX_LINK_HOPS = 16) local directory-symlink chain
        // at `<scratch-home>/.cursor/skills` ending at `offline_root`.
        let offline_root = scratch.path().join("offline_builtin_terminal");
        fs::create_dir_all(&offline_root).unwrap();
        let mut prev = offline_root.clone();
        for idx in (1..18).rev() {
            let link = scratch.path().join(format!("cursor_hop_{idx}"));
            create_dir_link_for_test(&prev, &link);
            prev = link;
        }
        let cursor_skills_link = cursor_dir.join("skills");
        create_dir_link_for_test(&prev, &cursor_skills_link);

        // Register the unoverridden built-in Cursor global target (`global://cursor`).
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:cursor".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "cursor".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Cursor".to_string(),
                skills_dir: "global://cursor".to_string(),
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

        let _offline = skill_identity::OfflineRootGuard::new(vec![offline_root.clone()]);
        assert!(matches!(
            skill_identity::resolve_path_non_waking(&cursor_skills_link, true, true),
            NonWakingPathStatus::HopLimitOrLoop { .. }
        ));

        let _ = safety::take_fs_probes();
        let log_guard = skill_identity::FsAccessLogGuard::start();

        // 1. Public deploy (dry-run and live) and undeploy (dry-run and live)
        //    on unoverridden `global:cursor` must fail with InvalidInput.
        for dry_run in [true, false] {
            let err = deploy_skill_to_target(
                &store,
                &skill.id,
                "global:cursor",
                TargetDeployOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .expect_err("over-budget built-in global:cursor deploy must fail closed");
            assert_eq!(err.kind, ErrorKind::InvalidInput);
        }
        for dry_run in [true, false] {
            let err = undeploy_skill_from_target(
                &store,
                &skill.id,
                "global:cursor",
                TargetUndeployOptions {
                    dry_run,
                    ..Default::default()
                },
            )
            .expect_err("over-budget built-in global:cursor undeploy must fail closed");
            assert_eq!(err.kind, ErrorKind::InvalidInput);
        }

        // 2. Direct built-in adapter lookup & install detection must also never
        //    traverse into the offline terminal directory.
        let cursor_adapter = tool_adapters::find_adapter_with_store(&store, "cursor")
            .expect("cursor built-in adapter must exist");
        assert_eq!(cursor_adapter.skills_dir(), cursor_skills_link);
        assert!(cursor_adapter.is_installed());

        let containment_probes = safety::take_fs_probes();
        assert!(
            containment_probes.is_empty(),
            "containment must never probe an over-budget built-in root, got: {containment_probes:?}"
        );
        let offline_str = offline_root.to_string_lossy();
        for accessed in log_guard.snapshot() {
            let ps = accessed.to_string_lossy();
            assert!(
                !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none(),
                "zero OS syscalls may touch offline terminal across adapter lookup/preflight/containment, saw {}",
                accessed.display()
            );
        }

        // 3. Over-budget install-detection root (`<scratch-home>/.claude` itself is
        //    an 18-hop chain to `offline_root`) must also fail closed with InvalidInput
        //    and zero terminal access.
        let mut detect_prev = offline_root.clone();
        for idx in (1..18).rev() {
            let link = scratch.path().join(format!("claude_detect_hop_{idx}"));
            create_dir_link_for_test(&detect_prev, &link);
            detect_prev = link;
        }
        let claude_detect_link = home_dir.join(".claude");
        create_dir_link_for_test(&detect_prev, &claude_detect_link);
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:claude_code".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: "global://claude_code".to_string(),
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

        let err = deploy_skill_to_target(
            &store,
            &skill.id,
            "global:claude_code",
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .expect_err("over-budget built-in detect dir must fail closed");
        assert_eq!(err.kind, ErrorKind::InvalidInput);

        let claude_adapter = tool_adapters::find_adapter_with_store(&store, "claude_code")
            .expect("claude_code built-in adapter must exist");
        assert!(
            !claude_adapter.is_installed(),
            "non-waking is_installed must not traverse past hop budget"
        );

        assert!(safety::take_fs_probes().is_empty());
        for accessed in log_guard.snapshot() {
            let ps = accessed.to_string_lossy();
            assert!(
                !target_registry::same_platform_path(&ps, &offline_str)
                    && target_registry::strip_lexical_prefix(&ps, &offline_str).is_none(),
                "zero OS syscalls may touch offline terminal on detect-dir preflight, saw {}",
                accessed.display()
            );
        }
    }

    #[test]
    fn reviewer_delta_r2_06_unsupported_exclusive_dir_rename_preserves_slot_and_reports_backup() {
        let scratch = central_repo::Scratch::new();
        let db_path = scratch.path().join("db.sqlite");
        let store = SkillStore::new(&db_path).unwrap();

        let extract_preserved_path = |msg: &str| -> PathBuf {
            let marker = "preserved at ";
            let start = msg
                .rfind(marker)
                .unwrap_or_else(|| panic!("expected '{marker}' in error message, got: {msg}"))
                + marker.len();
            let tail = msg[start..].trim();
            let cleaned = tail.trim_end_matches(')');
            PathBuf::from(cleaned)
        };

        // 1. Direct `rename_noreplace` with `ForceRenameNoreplaceUnsupportedOnDirGuard`:
        //    - directory -> vacant slot returns `Err(Unsupported)`, neither moved nor created
        //    - directory -> occupied empty dir returns `Err(Unsupported)`, occupied dir keeps
        //      its exact OS identity and backup stays intact
        //    - regular file -> vacant slot STILL succeeds!
        {
            let _guard = sync_engine::ForceRenameNoreplaceUnsupportedOnDirGuard::enable();

            let backup_dir = scratch.path().join("r206-unsupported-backup");
            let vacant_dir = scratch.path().join("r206-unsupported-vacant");
            let occupied_empty = scratch.path().join("r206-unsupported-occupied");
            fs::create_dir_all(&backup_dir).unwrap();
            fs::write(backup_dir.join("SKILL.md"), "backup-unsupported").unwrap();
            fs::create_dir_all(&occupied_empty).unwrap();
            let occupied_id_before = skill_identity::physical_entry_id_for_test(&occupied_empty)
                .expect("occupied empty dir must have physical identity");

            let vacant_err = sync_engine::rename_noreplace(&backup_dir, &vacant_dir)
                .expect_err("unsupported exclusive dir rename must fail on vacant destination");
            assert_eq!(vacant_err.kind(), std::io::ErrorKind::Unsupported);
            assert!(!vacant_dir.exists(), "vacant destination must not be created");
            assert_eq!(
                fs::read_to_string(backup_dir.join("SKILL.md")).unwrap(),
                "backup-unsupported"
            );

            let occupied_err = sync_engine::rename_noreplace(&backup_dir, &occupied_empty)
                .expect_err("unsupported exclusive dir rename must fail on occupied destination");
            assert_eq!(occupied_err.kind(), std::io::ErrorKind::Unsupported);
            assert_eq!(
                occupied_id_before,
                skill_identity::physical_entry_id_for_test(&occupied_empty)
                    .expect("occupied empty dir must survive")
            );
            assert!(fs::read_dir(&occupied_empty).unwrap().next().is_none());
            assert_eq!(
                fs::read_to_string(backup_dir.join("SKILL.md")).unwrap(),
                "backup-unsupported"
            );

            // Regular file rename_noreplace must still succeed while dir-unsupported guard is active.
            let file_from = scratch.path().join("r206-file-from.txt");
            let file_to = scratch.path().join("r206-file-to.txt");
            fs::write(&file_from, "file-ok").unwrap();
            sync_engine::rename_noreplace(&file_from, &file_to)
                .expect("file rename_noreplace must continue to work");
            assert!(!file_from.exists());
            assert_eq!(fs::read_to_string(&file_to).unwrap(), "file-ok");
        }

        // 2. Undeploy copy-mismatch rollback under `ForceRenameNoreplaceUnsupportedOnDirGuard`
        //    (both vacant destination and occupied empty destination).
        for (case_idx, occupy_dest) in [(0, false), (1, true)] {
            let profile_skills = scratch.path().join(format!("hermes-r206-u-mismatch-{case_idx}"));
            fs::create_dir_all(&profile_skills).unwrap();
            let target = register_hermes_profile(
                &store,
                &format!("instance:hermes:profile:delta-r206-mismatch-{case_idx}"),
                &profile_skills,
                Some("copy"),
            );
            let skill = create_skill(
                &store,
                &format!("sk-delta-r206-m-{case_idx}"),
                &format!("u-mismatch-{case_idx}"),
                &format!("u-mismatch-{case_idx}"),
                "v1",
            );
            let deployed = deploy_skill_to_target(
                &store,
                &skill.id,
                &target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            let dest = PathBuf::from(&deployed.target_path);

            let (_lock, snapshot, reloaded_skill) = acquire_target_lock_and_reload(
                &store,
                &target.id,
                &skill.id,
                "delta r206 unsupported mismatch",
            )
            .unwrap();
            let plan = plan_target_undeploy(
                &store,
                &reloaded_skill,
                &snapshot,
                &TargetUndeployOptions::default(),
            )
            .unwrap()
            .expect("undeploy plan should exist");

            fs::write(dest.join("notes.txt"), "external-edit-unsupported").unwrap();

            let captured_id = std::sync::Arc::new(std::sync::Mutex::new(None));
            let captured_id_hook = captured_id.clone();
            let _hook = AfterUndeploySetAsideHookGuard::set(move |d| {
                if occupy_dest {
                    fs::create_dir(d).unwrap();
                    *captured_id_hook.lock().unwrap() =
                        skill_identity::physical_entry_id_for_test(d);
                }
            });
            let _unsupported = sync_engine::ForceRenameNoreplaceUnsupportedOnDirGuard::enable();

            let err = execute_undeploy_plan(&store, &reloaded_skill, &snapshot.target, plan)
                .expect_err("unsupported dir rename during mismatch rollback must fail and park backup");
            drop(_unsupported);
            drop(_hook);

            assert_eq!(err.kind, ErrorKind::TargetConflict);
            if occupy_dest {
                let id_before = captured_id.lock().unwrap().expect("captured id");
                let id_after = skill_identity::physical_entry_id_for_test(&dest)
                    .expect("occupied empty dir must survive");
                assert_eq!(id_before, id_after);
                assert!(fs::read_dir(&dest).unwrap().next().is_none());
            } else {
                assert!(
                    !dest.exists(),
                    "vacant destination must remain untouched when exclusive dir rename is unsupported"
                );
            }

            let recovery_dir = extract_preserved_path(&err.message);
            assert!(
                recovery_dir.join("SKILL.md").exists(),
                "saved backup copy must exist at reported recovery path {}",
                recovery_dir.display()
            );
            assert_eq!(
                fs::read_to_string(recovery_dir.join("notes.txt")).unwrap(),
                "external-edit-unsupported"
            );
            assert_eq!(
                store.list_deployments_for_target(&target.id).unwrap().len(),
                1
            );
        }

        // 3. Undeploy DB-failure rollback under `ForceRenameNoreplaceUnsupportedOnDirGuard`
        //    (both vacant destination and occupied empty destination).
        for (case_idx, occupy_dest) in [(0, false), (1, true)] {
            let profile_skills = scratch.path().join(format!("hermes-r206-u-dbfail-{case_idx}"));
            fs::create_dir_all(&profile_skills).unwrap();
            let target = register_hermes_profile(
                &store,
                &format!("instance:hermes:profile:delta-r206-dbfail-{case_idx}"),
                &profile_skills,
                Some("copy"),
            );
            let skill = create_skill(
                &store,
                &format!("sk-delta-r206-d-{case_idx}"),
                &format!("u-dbfail-{case_idx}"),
                &format!("u-dbfail-{case_idx}"),
                "v1",
            );
            let deployed = deploy_skill_to_target(
                &store,
                &skill.id,
                &target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            let dest = PathBuf::from(&deployed.target_path);

            let trigger_name = format!("fail_dep_delete_delta_r206_{case_idx}");
            store
                .in_write_transaction(|conn| {
                    conn.execute_batch(&format!(
                        "CREATE TEMP TRIGGER {trigger_name}
                         BEFORE DELETE ON deployments
                         BEGIN
                             SELECT RAISE(ABORT, 'injected_delta_r206_delete_failure');
                         END;"
                    ))?;
                    Ok(())
                })
                .unwrap();

            let captured_id = std::sync::Arc::new(std::sync::Mutex::new(None));
            let captured_id_hook = captured_id.clone();
            let _hook = AfterUndeploySetAsideHookGuard::set(move |d| {
                if occupy_dest {
                    fs::create_dir(d).unwrap();
                    *captured_id_hook.lock().unwrap() =
                        skill_identity::physical_entry_id_for_test(d);
                }
            });
            let _unsupported = sync_engine::ForceRenameNoreplaceUnsupportedOnDirGuard::enable();

            let err = undeploy_skill_from_target(
                &store,
                &skill.id,
                &target.id,
                TargetUndeployOptions::default(),
            )
            .expect_err("DB-failure rollback with unsupported exclusive dir rename must park backup");
            drop(_unsupported);
            drop(_hook);

            store
                .in_write_transaction(|conn| {
                    conn.execute_batch(&format!("DROP TRIGGER IF EXISTS temp.{trigger_name};"))?;
                    Ok(())
                })
                .unwrap();

            assert_eq!(err.kind, ErrorKind::Database);
            assert!(
                err.message.contains("rollback:") && err.message.contains("preserved at "),
                "DB-failure error must report rollback recovery path, got: {}",
                err.message
            );
            if occupy_dest {
                let id_before = captured_id.lock().unwrap().expect("captured id");
                let id_after = skill_identity::physical_entry_id_for_test(&dest)
                    .expect("occupied empty dir must survive");
                assert_eq!(id_before, id_after);
                assert!(fs::read_dir(&dest).unwrap().next().is_none());
            } else {
                assert!(
                    !dest.exists(),
                    "vacant destination must remain untouched when exclusive dir rename is unsupported"
                );
            }

            let recovery_dir = extract_preserved_path(&err.message);
            assert!(
                recovery_dir.join("SKILL.md").exists(),
                "saved backup copy must exist at reported recovery path {}",
                recovery_dir.display()
            );
            assert_eq!(
                store.list_deployments_for_target(&target.id).unwrap().len(),
                1
            );
        }
    }

    #[test]
    fn target_deploy_options_deserializes_partial_json_with_defaults() {
        let partial: TargetDeployOptions =
            serde_json::from_str(r#"{"dry_run":true}"#).expect("partial JSON must deserialize");
        assert!(partial.dry_run);
        assert!(!partial.force_overwrite_diverged);
        assert_eq!(partial.category_rel_dir, None);
        assert_eq!(partial.mode_override, None);

        let empty: TargetDeployOptions =
            serde_json::from_str("{}").expect("empty object must deserialize to defaults");
        assert_eq!(empty, TargetDeployOptions::default());
    }

    #[test]
    fn r2_item_e_id_filtered_undeploy_preserves_unrelated_legacy_skill_target_at_different_path() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let codex_skills = scratch.path().join("home").join(".codex").join("skills");
        fs::create_dir_all(&codex_skills).unwrap();

        let target = DeploymentTargetRecord {
            id: target_registry::global_target_id("codex"),
            kind: TargetKind::GlobalAgent,
            agent_key: "codex".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "Codex".to_string(),
            skills_dir: codex_skills.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "builtin".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&target).unwrap();

        let skill = create_skill(&store, "sk-legacy-guard", "x-skill", "x-skill", "body");
        let deployed = deploy_skill_to_target(
            &store,
            &skill.id,
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let active_dep_id = deployed.deployment_id.expect("deployment_id");
        let active_slot = codex_skills.join("x-skill");
        assert!(active_slot.is_dir());

        // Overwrite the legacy `skill_targets` row to point at an unrelated
        // legacy slot `T/legacy/x-skill` (with a real directory on disk) while
        // `T/x-skill` is the ONLY unified global deployment for this skill.
        let legacy_slot = codex_skills.join("legacy").join("x-skill");
        fs::create_dir_all(&legacy_slot).unwrap();
        fs::write(legacy_slot.join("SKILL.md"), "---\nname: x-skill\n---\nlegacy copy\n").unwrap();
        let legacy_slot_str = legacy_slot.to_string_lossy().to_string();
        store
            .in_write_transaction(|conn| {
                conn.execute(
                    "DELETE FROM skill_targets WHERE skill_id = ?1 AND tool = 'codex'",
                    rusqlite::params![&skill.id],
                )?;
                conn.execute(
                    "INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash)
                     VALUES ('legacy-row-1', ?1, 'codex', ?2, 'copy', 'ok', 1, NULL, NULL)",
                    rusqlite::params![&skill.id, &legacy_slot_str],
                )?;
                Ok(())
            })
            .unwrap();

        // Run ID-filtered slot-exact undeploy on `T/x-skill`: MUST remove
        // `T/x-skill` and MUST preserve BOTH the legacy `skill_targets`
        // row and the disk folder at `T/legacy/x-skill` (`CODEX-W9-W1-4`).
        let outcome = undeploy_deployments_from_target(
            &store,
            &skill.id,
            &target.id,
            std::slice::from_ref(&active_dep_id),
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(outcome.ok && outcome.changed && outcome.removed_from_disk);
        assert!(!active_slot.exists(), "requested slot T/x-skill must be removed");
        assert!(
            legacy_slot.join("SKILL.md").is_file(),
            "unrelated legacy directory T/legacy/x-skill must survive ID-filtered undeploy"
        );
        let surviving_targets = store.get_targets_for_skill(&skill.id).unwrap();
        let surviving_legacy = surviving_targets
            .iter()
            .find(|r| r.tool == "codex")
            .expect("unrelated legacy skill_targets row must survive ID-filtered undeploy");
        assert_eq!(surviving_legacy.target_path, legacy_slot_str);
    }

    #[test]
    fn list_target_deploy_descriptors_reports_unknown_when_wsl_probe_times_out() {
        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        let _guard = hermes_profiles::scoped_test_running_wsl_probe(Some(
            hermes_profiles::WslRunningProbeResult::TimedOut(
                hermes_profiles::WSL_RUNNING_PROBE_TIMEOUT,
            ),
        ));
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:wsl:timeout-sm-a9x".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("wsl:timeout-sm-a9x".to_string()),
                project_id: None,
                display_name: "Hermes (WSL timeout-sm-a9x)".to_string(),
                skills_dir: r"\\wsl.localhost\timeout-sm-a9x\home\u\.hermes\skills".to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "wsl_manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let descriptors = list_target_deploy_descriptors(&store).unwrap();
        let wsl_desc = descriptors
            .iter()
            .find(|d| d.target_id == "instance:hermes:wsl:timeout-sm-a9x")
            .expect("WSL target descriptor must be listed");
        assert!(wsl_desc.is_wsl);
        assert_eq!(wsl_desc.reachability, "unknown");
        assert!(
            wsl_desc
                .reachability_reason
                .as_deref()
                .is_some_and(|r| r.contains("timed out")),
            "expected timeout reachability reason, got: {:?}",
            wsl_desc.reachability_reason
        );
    }

    #[test]
    fn plan_target_undeploy_filtered_shares_single_wsl_probe_and_preserves_physical_alias() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let scratch = central_repo::Scratch::new();
        let store = SkillStore::new(&scratch.path().join("db.sqlite")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let skill = create_skill(&store, "aliased-skill", "aliased-skill", "aliased-skill", "# aliased");
        let real_parent = scratch.path().join("real-target-parent");
        let real_root = real_parent.join("skills");
        let alias_parent = scratch.path().join("alias-target-parent");
        let alias_root = alias_parent.join("skills");
        fs::create_dir_all(&real_root).unwrap();

        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&real_parent, &alias_parent).is_err() {
                junction::create(&real_parent, &alias_parent).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_parent, &alias_parent).unwrap();
        }

        let target_a = DeploymentTargetRecord {
            id: "instance:codex:alias_a".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("alias_a".to_string()),
            project_id: None,
            display_name: "Alias A".to_string(),
            skills_dir: real_root.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let target_b = DeploymentTargetRecord {
            id: "instance:codex:alias_b".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("alias_b".to_string()),
            project_id: None,
            display_name: "Alias B".to_string(),
            skills_dir: alias_root.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let wsl_target = DeploymentTargetRecord {
            id: "instance:hermes:wsl:freehand".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("wsl:freehand".to_string()),
            project_id: None,
            display_name: "Hermes (WSL freehand)".to_string(),
            skills_dir: r"\\wsl.localhost\freehand\home\u\.hermes\skills".to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "wsl_manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&target_a).unwrap();
        store.upsert_deployment_target(&target_b).unwrap();
        store.upsert_deployment_target(&wsl_target).unwrap();

        let dep_a = deploy_skill_to_target(
            &store,
            &skill.id,
            &target_a.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let dep_b = deploy_skill_to_target(
            &store,
            &skill.id,
            &target_b.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let dep_a_id = dep_a.deployment_id.expect("dep_a id");
        let dep_b_id = dep_b.deployment_id.expect("dep_b id");

        // Seed multiple `\\wsl.localhost\freehand\...` rows in BOTH `deployments`
        // and `skill_targets`.
        for idx in 0..6 {
            let wsl_id = format!("wsl-row-{idx}");
            let wsl_skill = create_skill(&store, &wsl_id, &wsl_id, &wsl_id, "# wsl");
            let wsl_path = format!(
                r"\\wsl.localhost\freehand\home\u\.hermes\skills\wsl-row-{idx}"
            );
            store
                .upsert_deployment(&DeploymentRecord {
                    id: format!("dep-wsl-{idx}"),
                    skill_id: wsl_skill.id.clone(),
                    target_id: wsl_target.id.clone(),
                    relative_path: format!("wsl-row-{idx}"),
                    target_path: wsl_path.clone(),
                    mode: "copy".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();
            store
                .in_write_transaction(|conn| {
                    conn.execute(
                        "INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash)
                         VALUES (?1, ?2, 'hermes', ?3, 'copy', 'ok', 1, NULL, NULL)",
                        rusqlite::params![format!("leg-wsl-{idx}"), &wsl_skill.id, &wsl_path],
                    )?;
                    Ok(())
                })
                .unwrap();
        }

        let probe_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&probe_calls);
        let _runner = hermes_profiles::scoped_test_wsl_probe_runner(Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            hermes_profiles::WslRunningProbeResult::Confirmed(Vec::new())
        }));

        // (1) With sibling alias active, `plan_target_undeploy_filtered` must invoke
        //     the WSL probe AT MOST ONCE and detect `has_surviving_reader == true`.
        let snapshot = resolve_deploy_target_snapshot(&store, &target_a.id).unwrap();
        let plan_with_alias = plan_target_undeploy_filtered(
            &store,
            &skill,
            &snapshot,
            Some(std::slice::from_ref(&dep_a_id)),
            &TargetUndeployOptions {
                dry_run: true,
                allow_discard_unpushed_copy_edits: false,
            },
        )
        .unwrap()
        .expect("expected undeploy plan");
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "plan_target_undeploy_filtered must invoke WSL probe at most once across all WSL rows"
        );
        assert!(
            plan_with_alias.items[0].has_surviving_reader,
            "sibling deployment via symlink/junction alias must preserve disk entry"
        );

        // (2) Remove the sibling alias row and re-plan: must start a fresh pass
        //     (count = 2) and now plan disk removal (`has_surviving_reader == false`).
        store.delete_deployment(&dep_b_id).unwrap();
        store
            .in_write_transaction(|conn| {
                conn.execute(
                    "DELETE FROM skill_targets WHERE skill_id = ?1 AND tool = 'alias_b'",
                    rusqlite::params![&skill.id],
                )?;
                Ok(())
            })
            .unwrap();
        let plan_without_alias = plan_target_undeploy_filtered(
            &store,
            &skill,
            &snapshot,
            Some(std::slice::from_ref(&dep_a_id)),
            &TargetUndeployOptions {
                dry_run: true,
                allow_discard_unpushed_copy_edits: false,
            },
        )
        .unwrap()
        .expect("expected undeploy plan");
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            2,
            "separate plan_target_undeploy_filtered pass must re-probe WSL fresh"
        );
        assert!(
            !plan_without_alias.items[0].has_surviving_reader,
            "once sibling alias is removed, undeploy must proceed to remove disk entry"
        );
    }

    #[test]
    fn codex_smd1j_1_live_undeploy_revalidates_post_lock_retargeted_sibling_both_directions() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let scratch = central_repo::Scratch::new();
        let base = dunce::canonicalize(scratch.path()).unwrap();
        let store = SkillStore::new(&base.join("db.sqlite")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let make_link = |dest: &Path, link: &Path| {
            #[cfg(windows)]
            {
                if std::os::windows::fs::symlink_dir(dest, link).is_err() {
                    junction::create(dest, link).unwrap();
                }
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(dest, link).unwrap();
            }
        };
        let remove_link = |link: &Path| {
            #[cfg(windows)]
            {
                let _ = fs::remove_dir(link).or_else(|_| fs::remove_file(link));
            }
            #[cfg(unix)]
            {
                let _ = fs::remove_file(link);
            }
        };

        let parent_a = base.join("parent-a");
        let root_a = parent_a.join("skills");
        let parent_other = base.join("parent-other");
        let root_other = parent_other.join("skills");
        let parent_b_link = base.join("parent-b-link");
        let root_b = parent_b_link.join("skills");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_other).unwrap();
        make_link(&parent_other, &parent_b_link);

        let target_a = DeploymentTargetRecord {
            id: "instance:codex:lock_a".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("lock_a".to_string()),
            project_id: None,
            display_name: "Lock A".to_string(),
            skills_dir: root_a.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let target_b = DeploymentTargetRecord {
            id: "instance:codex:lock_b".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("lock_b".to_string()),
            project_id: None,
            display_name: "Lock B".to_string(),
            skills_dir: root_b.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&target_a).unwrap();
        store.upsert_deployment_target(&target_b).unwrap();

        let skill = create_skill(&store, "x-retarget", "x-retarget", "x-retarget", "# body");
        deploy_skill_to_target(&store, &skill.id, &target_a.id, TargetDeployOptions::default())
            .unwrap();
        deploy_skill_to_target(&store, &skill.id, &target_b.id, TargetDeployOptions::default())
            .unwrap();

        // Direction 1: Preview sees disjoint B (plans disk removal). Repoint B's
        // junction from `parent_other` to `parent_a` between pre-lock sharing
        // check and `TargetMutationLock::acquire_many` — even inside an enclosing
        // outer `with_physical_path_cache`, live undeploy MUST retry with the
        // expanded lock set `[lock_a, lock_b]` and preserve `A/x` / `B/x` on disk.
        let lock_attempts: Rc<RefCell<Vec<Vec<String>>>> = Rc::new(RefCell::new(Vec::new()));
        let attempts_ref = Rc::clone(&lock_attempts);
        let link_for_hook = parent_b_link.clone();
        let pa_for_hook = parent_a.clone();
        skill_identity::with_physical_path_cache(|| {
            let dry = undeploy_skill_from_target(
                &store,
                &skill.id,
                &target_a.id,
                TargetUndeployOptions {
                    dry_run: true,
                    allow_discard_unpushed_copy_edits: false,
                },
            )
            .unwrap();
            assert!(dry.removed_from_disk, "dry-run while disjoint should plan disk removal");

            let _hook = BeforeLockAcquireHookGuard::set(move |attempt, lock_ids| {
                attempts_ref.borrow_mut().push(lock_ids.to_vec());
                if attempt == 0 {
                    #[cfg(windows)]
                    {
                        let _ = fs::remove_dir(&link_for_hook)
                            .or_else(|_| fs::remove_file(&link_for_hook));
                        if std::os::windows::fs::symlink_dir(&pa_for_hook, &link_for_hook).is_err()
                        {
                            junction::create(&pa_for_hook, &link_for_hook).unwrap();
                        }
                    }
                    #[cfg(unix)]
                    {
                        let _ = fs::remove_file(&link_for_hook);
                        std::os::unix::fs::symlink(&pa_for_hook, &link_for_hook).unwrap();
                    }
                }
            });

            let live = undeploy_skill_from_target(
                &store,
                &skill.id,
                &target_a.id,
                TargetUndeployOptions::default(),
            )
            .unwrap();
            assert!(live.ok && live.changed);
            assert!(
                !live.removed_from_disk,
                "live undeploy must detect retargeted sibling B/x and preserve disk entry"
            );
        });

        let attempts = lock_attempts.borrow();
        assert_eq!(attempts.len(), 2, "expected retry after post-lock sharing set expanded: {attempts:?}");
        assert_eq!(attempts[0], vec![target_a.id.clone()]);
        assert!(
            attempts[1].contains(&target_a.id) && attempts[1].contains(&target_b.id),
            "retry attempt must acquire expanded lock set containing both A and B: {:?}",
            attempts[1]
        );
        assert!(
            root_a.join("x-retarget/SKILL.md").is_file()
                && root_b.join("x-retarget/SKILL.md").is_file(),
            "B/x contents must remain intact on disk after Direction 1 undeploy"
        );

        // Direction 2 (inverse): Re-deploy A/x while B aliases A, warm preview
        // (`removed_from_disk == false`), then repoint B away to `parent_other`
        // before live undeploy — live undeploy MUST now remove `A/x` from disk
        // while keeping `root_other/x-retarget` intact.
        deploy_skill_to_target(&store, &skill.id, &target_a.id, TargetDeployOptions::default())
            .unwrap();
        skill_identity::with_physical_path_cache(|| {
            let dry = undeploy_skill_from_target(
                &store,
                &skill.id,
                &target_a.id,
                TargetUndeployOptions {
                    dry_run: true,
                    allow_discard_unpushed_copy_edits: false,
                },
            )
            .unwrap();
            assert!(!dry.removed_from_disk, "dry-run while aliased should preserve disk");

            remove_link(&parent_b_link);
            make_link(&parent_other, &parent_b_link);

            let live = undeploy_skill_from_target(
                &store,
                &skill.id,
                &target_a.id,
                TargetUndeployOptions::default(),
            )
            .unwrap();
            assert!(live.ok && live.changed && live.removed_from_disk);
        });
        assert!(
            !root_a.join("x-retarget").exists(),
            "inverse transition must remove A/x once B no longer aliases A"
        );
        assert!(
            root_other.join("x-retarget/SKILL.md").is_file(),
            "separate B/x under parent_other must stay intact"
        );
    }

    #[test]
    fn agy_smd1j_1_production_prune_empty_parents_through_alias_evicts_real_parent_and_keeps_sibling()
    {
        let scratch = central_repo::Scratch::new();
        let base = dunce::canonicalize(scratch.path()).unwrap();
        let store = SkillStore::new(&base.join("db.sqlite")).unwrap();

        let real_parent = base.join("real-parent");
        let real_root = real_parent.join("skills");
        fs::create_dir_all(&real_root).unwrap();

        let alias_parent = base.join("alias-parent");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&real_parent, &alias_parent).is_err() {
                junction::create(&real_parent, &alias_parent).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_parent, &alias_parent).unwrap();
        }
        let alias_root = alias_parent.join("skills");

        let alias_target = register_hermes_profile(
            &store,
            "instance:hermes:profile:alias-prune",
            &alias_root,
            None,
        );
        let skill_a = create_skill(&store, "sk-prune-a", "skill-a", "skill-a", "v1");
        let skill_b = create_skill(&store, "sk-prune-b", "skill-b", "skill-b", "v1");

        let dep_a = deploy_skill_to_target(
            &store,
            &skill_a.id,
            &alias_target.id,
            TargetDeployOptions {
                category_rel_dir: Some("empty_cat".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dep_a.relative_path, "empty_cat/skill-a");

        let dep_b = deploy_skill_to_target(
            &store,
            &skill_b.id,
            &alias_target.id,
            TargetDeployOptions {
                category_rel_dir: Some("keep_cat".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dep_b.relative_path, "keep_cat/skill-b");

        let real_empty_cat = real_root.join("empty_cat");
        let alias_empty_cat = alias_root.join("empty_cat");
        let real_nested = real_empty_cat.join("nested-probe");
        let alias_nested = alias_empty_cat.join("nested-probe");
        let real_keep_skill = real_root.join("keep_cat").join("skill-b");
        assert!(real_empty_cat.is_dir());
        assert!(real_keep_skill.is_dir());

        // Execute inside one continuous locked batch cache scope so
        // `undeploy_skill_from_target` reuses the exact cache warmed here and
        // its production `prune_empty_parents_up_to` loop must evict
        // `real_empty_cat` and its warmed descendants when deleting
        // `alias_empty_cat` (`AGY-SMD1J-1`).
        with_target_undeploy_batch_scope(false, "test aliased empty parent prune", || {
            // Warm ONLY the `real_*` spellings (not `alias_*`) plus the
            // non-empty sibling `keep_cat/skill-b`.
            assert!(skill_identity::same_physical_dir_root_non_waking(
                &real_empty_cat,
                &real_empty_cat
            ));
            assert!(!skill_identity::same_physical_entry_non_waking(
                &real_nested,
                &real_keep_skill
            ));

            let un = undeploy_skill_from_target(
                &store,
                &skill_a.id,
                &alias_target.id,
                TargetUndeployOptions::default(),
            )
            .unwrap();
            assert!(un.ok && un.changed && un.removed_from_disk);
            assert!(
                !real_empty_cat.exists(),
                "production prune_empty_parents_up_to must delete empty_cat through alias"
            );
            assert!(
                real_keep_skill.is_dir(),
                "non-empty sibling category must remain on disk"
            );

            // Before leaving the cache scope:
            // - If pruning skipped eviction, `dir_roots[real_empty_cat]` would
            //   still hold stale `ResolvedDir` while cold `alias_empty_cat`
            //   resolves to `MissingTail`, flipping this verdict to `false` and
            //   recording 0 OS reads on `real_empty_cat`.
            // - Likewise `entries[real_nested]` would hold stale `MissingTail`
            //   rooted at deleted `real_empty_cat` instead of `real_root`.
            let after_log = skill_identity::FsAccessLogGuard::start();
            assert!(
                skill_identity::same_physical_dir_root_non_waking(
                    &real_empty_cat,
                    &alias_empty_cat
                ),
                "evicted real_empty_cat and fresh alias_empty_cat must agree on MissingTail"
            );
            assert!(
                skill_identity::same_physical_entry_non_waking(&real_nested, &alias_nested),
                "evicted descendant under pruned real_empty_cat must match fresh alias_nested"
            );
            assert!(skill_identity::same_physical_entry_non_waking(
                &real_keep_skill,
                &real_keep_skill
            ));
            let after_probed = after_log.snapshot();
            assert!(
                after_probed.iter().any(|p| p == &real_empty_cat),
                "pruned real_empty_cat must be re-probed after eviction: {after_probed:?}"
            );
            assert!(
                !after_probed.iter().any(|p| p == &real_keep_skill),
                "non-empty sibling keep_cat/skill-b must remain cached (0 extra reads): {after_probed:?}"
            );
        })
        .unwrap();
    }
}
