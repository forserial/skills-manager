//! Unified multi-instance target deploy & undeploy engine (`B-6`).
//!
//! Operates on any `deployment_targets.id`:
//! - `TargetKind::GlobalAgent`: delegates to `scenario_service` so `skill_targets`,
//!   `deployments`, copy base trees, and active-preset toggles remain 100% consistent.
//! - `TargetKind::AgentInstance`, `TargetKind::SharedDir`, `TargetKind::ProjectDir`,
//!   `TargetKind::LinkedWorkspace`: enforces lexical non-waking WSL guards, Hermes
//!   `.bundled_manifest`/`.hub/lock.json` protection, `NoClobber` against unmanaged
//!   or foreign targets, copy base-tree pinning (`refs/deployments/<id>`), and
//!   unpushed-edit protection on undeploy.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::core::error::{AppError, ErrorKind, TargetConflictDetail};
use crate::core::skill_identity::{self, IdentityCollisionWarningDto};
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::target_registry::hermes_profiles;
use crate::core::target_registry::{self, DeploymentRecord, DeploymentTargetRecord, TargetKind};
use crate::core::target_sync::safety::{
    self, TargetMutationLock, TargetProtectionGuard,
};
use crate::core::target_sync::{self, TargetSyncState};
use crate::core::{
    baseline, content_hash, deployment_diagnostics, file_watcher, scenario_service,
    skill_metadata, sync_engine, tool_adapters, tool_service,
};

/// Options controlling a single or batch target deployment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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

fn ensure_wsl_running_app_err(path: &str) -> Result<(), AppError> {
    hermes_profiles::ensure_wsl_path_running(path).map_err(|e| AppError::invalid_input(format!("{e:#}")))
}

fn map_deploy_err(err: anyhow::Error) -> AppError {
    if let Some(refused) = err.downcast_ref::<sync_engine::ReplaceRefused>() {
        return AppError::target_conflict(
            refused.to_string(),
            vec![TargetConflictDetail {
                path: refused.target.to_string_lossy().to_string(),
                reason: refused.reason.to_string(),
            }],
        );
    }
    AppError::io(format!("{err:#}"))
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

fn parse_explicit_mode(raw: &str) -> Result<sync_engine::SyncMode, AppError> {
    match raw.trim() {
        "copy" => Ok(sync_engine::SyncMode::Copy),
        "symlink" => Ok(sync_engine::SyncMode::Symlink),
        other => Err(AppError::invalid_input(format!(
            "Invalid deploy mode '{other}' (expected 'copy' or 'symlink')"
        ))),
    }
}

/// Look up `target_id` in SQLite, falling back to an in-memory preview for
/// `shared:user_agents` so dry-run and validation calls never mutate SQLite.
/// Returns `(target, is_unseeded_shared)`.
fn resolve_deploy_target(
    store: &SkillStore,
    target_id: &str,
) -> Result<(DeploymentTargetRecord, bool), AppError> {
    if let Some(existing) = store
        .get_deployment_target(target_id)
        .map_err(AppError::db)?
    {
        return Ok((existing, false));
    }

    if target_id == target_registry::SHARED_USER_AGENTS_TARGET_ID {
        let preview = target_registry::preview_shared_user_agents_target()
            .map_err(|e| AppError::io(format!("{e:#}")))?;
        return Ok((preview, true));
    }

    Err(AppError::not_found(format!(
        "Deployment target not found: {target_id}"
    )))
}

/// Deploy a managed library skill to any registered `deployment_targets.id`.
pub fn deploy_skill_to_target(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    opts: TargetDeployOptions,
) -> Result<TargetDeployOutcome, AppError> {
    let (preview_target, is_unseeded_shared) = resolve_deploy_target(store, target_id)?;
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Skill not found: {skill_id}")))?;

    // Lexical non-waking WSL check BEFORE any filesystem syscall.
    ensure_wsl_running_app_err(&preview_target.skills_dir)?;

    let target = if !opts.dry_run && is_unseeded_shared {
        // Persist `shared:user_agents` on the first live deploy so `--dry-run`
        // and invalid-skill requests leave SQLite untouched.
        target_registry::ensure_shared_user_agents_target(store).map_err(AppError::db)?
    } else {
        preview_target
    };

    match target.kind {
        TargetKind::GlobalAgent => deploy_to_global_agent(store, &skill, &target, opts),
        TargetKind::AgentInstance
        | TargetKind::SharedDir
        | TargetKind::ProjectDir
        | TargetKind::LinkedWorkspace => {
            deploy_to_standalone_target_dir(store, &skill, &target, opts)
        }
    }
}

/// Undeploy a managed library skill from any registered `deployment_targets.id`.
pub fn undeploy_skill_from_target(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    opts: TargetUndeployOptions,
) -> Result<TargetUndeployOutcome, AppError> {
    let (target, _) = resolve_deploy_target(store, target_id)?;
    let skill = store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Skill not found: {skill_id}")))?;

    // Lexical non-waking WSL check BEFORE any filesystem syscall.
    ensure_wsl_running_app_err(&target.skills_dir)?;

    match target.kind {
        TargetKind::GlobalAgent => undeploy_from_global_agent(store, &skill, &target, opts),
        TargetKind::AgentInstance
        | TargetKind::SharedDir
        | TargetKind::ProjectDir
        | TargetKind::LinkedWorkspace => {
            undeploy_from_standalone_target_dir(store, &skill, &target, opts)
        }
    }
}

/// Deploy multiple skills sequentially into one `deployment_targets.id`,
/// preserving per-skill atomicity and returning all successes and failures.
pub fn batch_deploy_to_target(
    store: &SkillStore,
    skill_ids: &[String],
    target_id: &str,
    opts: TargetDeployOptions,
) -> Result<BatchTargetDeployOutcome, AppError> {
    let (target, _) = resolve_deploy_target(store, target_id)?;
    ensure_wsl_running_app_err(&target.skills_dir)?;

    let mut seen = HashSet::new();
    let mut deployed = Vec::new();
    let mut failed = Vec::new();

    for skill_id in skill_ids {
        if !seen.insert(skill_id.as_str()) {
            continue;
        }
        match deploy_skill_to_target(store, skill_id, target_id, opts.clone()) {
            Ok(outcome) => deployed.push(outcome),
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

// ── path & mode resolution helpers ──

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
        if !target.recursive_scan {
            return Err(AppError::invalid_input(format!(
                "Target '{}' does not support nested category directories ({cat:?})",
                target.display_name
            )));
        }
        let validated_cat = validate_category_rel_dir(cat)?;
        let leaf = validated_skill_leaf_slug(central_dir, &skill.name)?;
        let combined = format!("{validated_cat}/{leaf}");
        safety::validate_relative_path(&combined).map_err(|e| AppError::invalid_input(e.to_string()))?;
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

fn resolve_standalone_sync_mode(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
    opts: &TargetDeployOptions,
) -> Result<(sync_engine::SyncMode, sync_engine::LinkFallback), AppError> {
    let is_wsl = target_registry::is_wsl_unc_path(&target.skills_dir);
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

    // Antigravity skips Windows NTFS directory junctions (`#653`) and reads `~/.agents/skills`,
    // so both `antigravity` and `agents_shared` must fall back directly to copy when symlink fails.
    let fallback = if target.agent_key == sync_engine::ANTIGRAVITY
        || target.agent_key == target_registry::SHARED_USER_AGENTS_KEY
    {
        sync_engine::LinkFallback::Copy
    } else {
        sync_engine::link_fallback_for_tool(&target.agent_key)
    };

    Ok((desired, fallback))
}

fn check_target_protection_guard(
    target: &DeploymentTargetRecord,
    relative_path: &str,
    dest_path: &Path,
    central_dir: &Path,
    skill: &SkillRecord,
) -> Result<(), AppError> {
    let guard = TargetProtectionGuard::load(Path::new(&target.skills_dir)).map_err(|err| {
        conflict_single(
            dest_path,
            format!("{err:#}"),
            format!(
                "Refusing to deploy '{}' to '{}': target protection metadata could not be verified ({err:#})",
                skill.name, target.display_name
            ),
        )
    })?;

    if let Some(reason) = guard.protected_reason(relative_path, dest_path, Some(&skill.name)) {
        return Err(conflict_single(
            dest_path,
            reason,
            format!(
                "Refusing to deploy '{}' over protected entry '{}' ({reason})",
                skill.name, relative_path
            ),
        ));
    }

    let central_fm_name = skill_metadata::parse_skill_md(central_dir).name;
    if let Some(ref fm) = central_fm_name {
        if let Some(reason) = guard.protected_reason(relative_path, dest_path, Some(fm)) {
            return Err(conflict_single(
                dest_path,
                reason,
                format!(
                    "Refusing to deploy '{}' (frontmatter name '{fm}') over protected entry '{}' ({reason})",
                    skill.name, relative_path
                ),
            ));
        }
    }

    Ok(())
}

// ── standalone target deploy / undeploy (AgentInstance, SharedDir, ProjectDir, LinkedWorkspace) ──

struct StandaloneDeployPlan {
    central_dir: PathBuf,
    relative_path: String,
    dest_path: PathBuf,
    desired_mode: sync_engine::SyncMode,
    fallback: sync_engine::LinkFallback,
    owned_dep: Option<DeploymentRecord>,
    replace_policy_mode: Option<String>,
    already_current: bool,
    identity_warnings: Vec<IdentityCollisionWarningDto>,
}

fn plan_standalone_deploy(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    opts: &TargetDeployOptions,
) -> Result<StandaloneDeployPlan, AppError> {
    if !target.enabled {
        return Err(AppError::invalid_input(format!(
            "Deployment target '{}' is disabled",
            target.display_name
        )));
    }

    let central_dir = safety::validated_library_dir(&skill.name, &skill.central_path)
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;

    let (desired_mode, fallback) = resolve_standalone_sync_mode(store, target, opts)?;

    let target_deployments = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?;
    let existing_for_skill = target_deployments
        .iter()
        .find(|d| d.skill_id == skill.id && d.enabled)
        .or_else(|| target_deployments.iter().find(|d| d.skill_id == skill.id));

    let relative_path = build_dest_relative_path(
        target,
        &central_dir,
        skill,
        existing_for_skill,
        opts.category_rel_dir.as_deref(),
    )?;

    let raw_dest_path = safety::join_rel_segments(Path::new(&target.skills_dir), &relative_path);
    let raw_dest_str = raw_dest_path.to_string_lossy().to_string();
    let dest_path = safety::validated_target_path(target, &relative_path, &raw_dest_str)
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;

    let identity_warnings = skill_identity::check_target_deploy_collisions_for_target(
        store,
        skill,
        target,
        &relative_path,
    )?;

    check_target_protection_guard(target, &relative_path, &dest_path, &central_dir, skill)?;

    let case_insensitive = target_registry::dir_uses_case_insensitive_fs(&target.skills_dir);
    let skills_root = Path::new(&target.skills_dir);

    let mut owned_dep: Option<DeploymentRecord> = None;
    for dep in &target_deployments {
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

    let disk_state = sync_engine::classify_target(&dest_path, Some(&central_dir))
        .map_err(|e| AppError::io(format!("{e:#}")))?;

    let (replace_policy_mode, already_current) = match &owned_dep {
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
            (None, false)
        }
        Some(existing_dep) => {
            evaluate_existing_deployment_overwrite(
                existing_dep,
                target,
                skill,
                &dest_path,
                disk_state,
                desired_mode,
                fallback,
                opts.force_overwrite_diverged,
            )?
        }
    };

    Ok(StandaloneDeployPlan {
        central_dir,
        relative_path,
        dest_path,
        desired_mode,
        fallback,
        owned_dep,
        replace_policy_mode,
        already_current,
        identity_warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_existing_deployment_overwrite(
    existing_dep: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
    dest_path: &Path,
    disk_state: sync_engine::TargetState,
    desired_mode: sync_engine::SyncMode,
    fallback: sync_engine::LinkFallback,
    force_overwrite_diverged: bool,
) -> Result<(Option<String>, bool), AppError> {
    if existing_dep.mode == "copy" {
        let sync_status = target_sync::classify_deployment_sync_records(existing_dep, target, skill)
            .map_err(|e| AppError::io(format!("{e:#}")))?;

        match sync_status.state {
            TargetSyncState::ForeignReplaced => {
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
                        sync_status.state.as_str()
                    ),
                    format!(
                        "Refusing to overwrite '{}' ({}) without force_overwrite_diverged: target copy has unpushed edits",
                        dest_path.display(),
                        sync_status.state.as_str()
                    ),
                ));
            }
            TargetSyncState::InSync
                if desired_mode == sync_engine::SyncMode::Copy
                    && existing_dep.enabled
                    && existing_dep.status == "ok"
                    && sync_status.has_base_tree =>
            {
                return Ok((Some(existing_dep.mode.clone()), true));
            }
            _ => return Ok((Some(existing_dep.mode.clone()), false)),
        }
    }

    // Recorded symlink / junction deployment.
    match disk_state {
        sync_engine::TargetState::RealDir
        | sync_engine::TargetState::RealFile
        | sync_engine::TargetState::ForeignLink => {
            return Err(conflict_single(
                dest_path,
                "does not match its recorded symlink deployment",
                format!(
                    "Refusing to overwrite '{}': recorded symlink was replaced by a foreign entry",
                    dest_path.display()
                ),
            ));
        }
        sync_engine::TargetState::LinkToSource => {
            let skipped_junction = fallback == sync_engine::LinkFallback::Copy
                && sync_engine::entry_kind(dest_path)
                    .map_err(|e| AppError::io(format!("{e:#}")))?
                    == sync_engine::EntryKind::Junction;
            let already_current = !skipped_junction
                && desired_mode == sync_engine::SyncMode::Symlink
                && existing_dep.enabled
                && existing_dep.status == "ok";
            Ok((Some(existing_dep.mode.clone()), already_current))
        }
        sync_engine::TargetState::Absent => Ok((Some(existing_dep.mode.clone()), false)),
    }
}

/// Shared deploy implementation for standalone target directories (`AgentInstance`,
/// `SharedDir`, `ProjectDir`, and `LinkedWorkspace`).
pub(crate) fn deploy_to_standalone_target_dir(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    opts: TargetDeployOptions,
) -> Result<TargetDeployOutcome, AppError> {
    if opts.dry_run {
        let plan = plan_standalone_deploy(store, skill, target, &opts)?;
        return Ok(TargetDeployOutcome {
            ok: true,
            dry_run: true,
            changed: !plan.already_current,
            skill_id: skill.id.clone(),
            skill_name: skill.name.clone(),
            target_id: target.id.clone(),
            target_display_name: target.display_name.clone(),
            target_kind: target.kind,
            deployment_id: plan.owned_dep.as_ref().map(|d| d.id.clone()),
            relative_path: plan.relative_path,
            target_path: plan.dest_path.to_string_lossy().to_string(),
            mode: plan.desired_mode.as_str().to_string(),
            deployed_tree_oid: plan
                .owned_dep
                .as_ref()
                .and_then(|d| d.deployed_tree_oid.clone()),
            identity_warnings: plan.identity_warnings,
        });
    }

    let _lock = TargetMutationLock::acquire(&target.id, "deploy skill to target")
        .map_err(|e| AppError::io(format!("{e:#}")))?;

    // Re-plan under `TargetMutationLock` to close any check-then-act race.
    let plan = plan_standalone_deploy(store, skill, target, &opts)?;

    if plan.already_current {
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

    let policy = match plan.replace_policy_mode.as_deref() {
        Some(mode) => sync_engine::ReplacePolicy::Recorded { mode },
        None => sync_engine::ReplacePolicy::NoClobber,
    };

    file_watcher::mute_self_writes(&plan.dest_path);
    let deployed = sync_engine::deploy_skill_with_fallback(
        &plan.central_dir,
        &plan.dest_path,
        plan.desired_mode,
        policy,
        plan.fallback,
    )
    .map_err(map_deploy_err)?;

    let deployment_id = plan
        .owned_dep
        .as_ref()
        .map(|d| d.id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let now = chrono::Utc::now().timestamp_millis();
    let source_hash = content_hash::hash_directory(&plan.central_dir)
        .ok()
        .or_else(|| skill.content_hash.clone());

    let saved = persist_standalone_deployment(
        store,
        &deployment_id,
        skill,
        target,
        &plan.relative_path,
        &plan.dest_path,
        &deployed,
        source_hash,
        now,
    )?;

    retire_stale_target_entries(store, target, &plan.relative_path)?;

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

#[allow(clippy::too_many_arguments)]
fn persist_standalone_deployment(
    store: &SkillStore,
    deployment_id: &str,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    relative_path: &str,
    dest_path: &Path,
    deployed: &sync_engine::Deployment,
    source_hash: Option<String>,
    now: i64,
) -> Result<DeploymentRecord, AppError> {
    let mut record = DeploymentRecord {
        id: deployment_id.to_string(),
        skill_id: skill.id.clone(),
        target_id: target.id.clone(),
        relative_path: relative_path.to_string(),
        target_path: dest_path.to_string_lossy().to_string(),
        mode: deployed.mode.as_str().to_string(),
        enabled: true,
        status: "ok".to_string(),
        synced_at: Some(now),
        last_error: None,
        source_hash,
        deployed_tree_oid: None,
    };

    if deployed.mode == sync_engine::SyncMode::Copy {
        let tree_oid = match deployed.written_tree_oid.clone() {
            Some(oid) => Some(oid),
            None if can_use_base_store() => Some(
                baseline::write_managed_deployment_tree(dest_path)
                    .map_err(|e| AppError::io(format!("{e:#}")))?,
            ),
            None => None,
        };

        let ref_pin = match tree_oid.as_deref() {
            Some(oid) => Some(
                baseline::CommittedRefPin::pin(deployment_id, oid)
                    .map_err(|e| AppError::io(format!("{e:#}")))?,
            ),
            None => None,
        };

        record.deployed_tree_oid = tree_oid.clone();
        let saved = store.upsert_deployment(&record).map_err(AppError::db)?;

        if let Some(pin) = ref_pin {
            if saved.id == deployment_id {
                pin.finalize();
            } else {
                let _ = pin.rollback();
                if let Some(oid) = tree_oid.as_deref() {
                    baseline::pin_deployment_tree(&saved.id, oid)
                        .map_err(|e| AppError::io(format!("{e:#}")))?;
                }
            }
        }
        return Ok(saved);
    }

    let saved = store.upsert_deployment(&record).map_err(AppError::db)?;
    if can_use_base_store() {
        baseline::forget_deployment_tree(&saved.id);
    }
    Ok(saved)
}

fn retire_stale_target_entries(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
    relative_path: &str,
) -> Result<(), AppError> {
    let case_insensitive = target_registry::dir_uses_case_insensitive_fs(&target.skills_dir);
    let skills_root = Path::new(&target.skills_dir);
    let entries = store
        .list_target_entries(Some(&target.id))
        .map_err(AppError::db)?;

    for entry in entries {
        if target_registry::same_target_relative_path(
            Some(skills_root),
            &entry.relative_path,
            relative_path,
            case_insensitive,
        ) {
            store.delete_target_entry(&entry.id).map_err(AppError::db)?;
        }
    }
    Ok(())
}

struct StandaloneUndeployPlan {
    dep: DeploymentRecord,
    dest_path: PathBuf,
    disk_state: sync_engine::TargetState,
}

fn plan_standalone_undeploy(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    opts: &TargetUndeployOptions,
) -> Result<Option<StandaloneUndeployPlan>, AppError> {
    let deployments = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?;
    let Some(dep) = deployments
        .iter()
        .find(|d| d.skill_id == skill.id && d.enabled)
        .or_else(|| deployments.iter().find(|d| d.skill_id == skill.id))
        .cloned()
    else {
        return Ok(None);
    };

    ensure_wsl_running_app_err(&dep.target_path)?;

    let dest_path = safety::validated_target_path(target, &dep.relative_path, &dep.target_path)
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;

    let central_dir = PathBuf::from(&skill.central_path);
    let disk_state = sync_engine::classify_target(&dest_path, Some(&central_dir))
        .map_err(|e| AppError::io(format!("{e:#}")))?;

    if disk_state != sync_engine::TargetState::Absent {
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

        verify_undeploy_disk_ownership(&dep, target, skill, &dest_path, disk_state, opts)?;
    }

    Ok(Some(StandaloneUndeployPlan {
        dep,
        dest_path,
        disk_state,
    }))
}

fn verify_undeploy_disk_ownership(
    dep: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
    dest_path: &Path,
    disk_state: sync_engine::TargetState,
    opts: &TargetUndeployOptions,
) -> Result<(), AppError> {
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
        return Ok(());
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

    let obs = target_sync::observe_deployment_for_redundancy(dep, target, skill)
        .map_err(|e| AppError::io(format!("{e:#}")))?;

    let has_unpushed_edits = matches!(
        obs.status.state,
        TargetSyncState::TargetEdited
            | TargetSyncState::Diverged
            | TargetSyncState::DivergedNoBase
    );
    if !opts.allow_discard_unpushed_copy_edits
        && (has_unpushed_edits || obs.has_local_only_files || !obs.protected_entries.is_empty())
    {
        let mut reasons = Vec::new();
        if has_unpushed_edits {
            reasons.push(format!("unpushed copy edits ({})", obs.status.state.as_str()));
        }
        if obs.has_local_only_files {
            reasons.push(format!(
                "target-only ignored files ({})",
                obs.local_only_files.join(", ")
            ));
        }
        if !obs.protected_entries.is_empty() {
            reasons.push(format!(
                "protected entries ({})",
                obs.protected_entries.join(", ")
            ));
        }
        let reason_text = reasons.join("; ");
        return Err(conflict_single(
            dest_path,
            reason_text.clone(),
            format!(
                "Refusing to undeploy '{}': {reason_text} (pass allow_discard_unpushed_copy_edits=true to discard)",
                dest_path.display()
            ),
        ));
    }

    Ok(())
}

/// Shared undeploy implementation for standalone target directories (`AgentInstance`,
/// `SharedDir`, `ProjectDir`, and `LinkedWorkspace`).
pub(crate) fn undeploy_from_standalone_target_dir(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    opts: TargetUndeployOptions,
) -> Result<TargetUndeployOutcome, AppError> {
    if opts.dry_run {
        let Some(plan) = plan_standalone_undeploy(store, skill, target, &opts)? else {
            return Ok(noop_undeploy_outcome(skill, target, true));
        };
        return Ok(TargetUndeployOutcome {
            ok: true,
            dry_run: true,
            changed: true,
            removed_from_disk: plan.disk_state != sync_engine::TargetState::Absent,
            removed_db_record: true,
            skill_id: skill.id.clone(),
            skill_name: skill.name.clone(),
            target_id: target.id.clone(),
            target_display_name: target.display_name.clone(),
            target_kind: target.kind,
            deployment_id: Some(plan.dep.id),
            relative_path: Some(plan.dep.relative_path),
            target_path: Some(plan.dest_path.to_string_lossy().to_string()),
        });
    }

    let _lock = TargetMutationLock::acquire(&target.id, "undeploy skill from target")
        .map_err(|e| AppError::io(format!("{e:#}")))?;

    let Some(plan) = plan_standalone_undeploy(store, skill, target, &opts)? else {
        return Ok(noop_undeploy_outcome(skill, target, false));
    };

    let removed_from_disk = if plan.disk_state != sync_engine::TargetState::Absent {
        file_watcher::mute_self_writes(&plan.dest_path);
        sync_engine::remove_classified_target(&plan.dest_path, plan.disk_state)
            .map_err(|e| AppError::io(format!("{e:#}")))?;
        true
    } else {
        false
    };

    store
        .delete_deployment(&plan.dep.id)
        .map_err(AppError::db)?;
    if can_use_base_store() {
        baseline::forget_deployment_tree(&plan.dep.id);
    }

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
        deployment_id: Some(plan.dep.id),
        relative_path: Some(plan.dep.relative_path),
        target_path: Some(plan.dest_path.to_string_lossy().to_string()),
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

// ── GlobalAgent delegation ──

fn deploy_to_global_agent(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    opts: TargetDeployOptions,
) -> Result<TargetDeployOutcome, AppError> {
    if opts
        .category_rel_dir
        .as_deref()
        .is_some_and(|c| !c.trim().is_empty())
    {
        return Err(AppError::invalid_input(
            "category_rel_dir is not supported when deploying via a GlobalAgent target",
        ));
    }

    let tool = target.agent_key.as_str();
    let adapter = tool_adapters::find_adapter_with_store(store, tool)
        .ok_or_else(|| AppError::not_found(format!("Unknown tool: {tool}")))?;
    if !adapter.is_installed() {
        return Err(AppError::not_found(format!(
            "{} is not installed",
            adapter.display_name
        )));
    }
    if tool_service::get_disabled_tools(store).contains(&tool.to_string()) {
        return Err(AppError::invalid_input(format!(
            "{} is disabled",
            adapter.display_name
        )));
    }

    let central_dir = safety::validated_library_dir(&skill.name, &skill.central_path)
        .map_err(|e| AppError::invalid_input(format!("{e:#}")))?;

    let configured_mode = store.get_setting("sync_mode").map_err(AppError::db)?;
    let global_mode = sync_engine::sync_mode_for_tool(tool, configured_mode.as_deref());
    if let Some(raw_override) = opts.mode_override.as_deref() {
        let requested = parse_explicit_mode(raw_override)?;
        if requested != global_mode {
            return Err(AppError::invalid_input(format!(
                "GlobalAgent target '{}' uses the global sync_mode ('{}'); change sync_mode setting rather than passing mode_override='{}'",
                target.display_name,
                global_mode.as_str(),
                requested.as_str()
            )));
        }
    }

    let existing_targets = store.get_targets_for_skill(&skill.id).map_err(AppError::db)?;
    let existing_row = existing_targets.iter().find(|t| t.tool == tool);
    let dest_path = existing_row
        .map(|row| PathBuf::from(&row.target_path))
        .unwrap_or_else(|| {
            adapter
                .skills_dir()
                .join(sync_engine::target_dir_name(&central_dir, &skill.name))
        });
    let dest_str = dest_path.to_string_lossy().to_string();
    ensure_wsl_running_app_err(&dest_str)?;

    let relative_path = target_registry::derive_relative_path(&target.skills_dir, &dest_str);
    let identity_warnings = skill_identity::check_target_deploy_collisions_for_target(
        store,
        skill,
        target,
        &relative_path,
    )?;

    if opts.dry_run {
        let policy = match existing_row {
            Some(row) => sync_engine::ReplacePolicy::Recorded {
                mode: row.mode.as_str(),
            },
            None => sync_engine::ReplacePolicy::NoClobber,
        };
        sync_engine::preflight_replace(&central_dir, &dest_path, global_mode, policy)
            .map_err(map_deploy_err)?;

        let current = scenario_service::recorded_target_is_current(
            existing_row,
            &central_dir,
            &dest_path,
            global_mode,
            skill.content_hash.as_deref(),
        );
        return Ok(TargetDeployOutcome {
            ok: true,
            dry_run: true,
            changed: !current,
            skill_id: skill.id.clone(),
            skill_name: skill.name.clone(),
            target_id: target.id.clone(),
            target_display_name: target.display_name.clone(),
            target_kind: target.kind,
            deployment_id: existing_row.map(|r| r.id.clone()),
            relative_path,
            target_path: dest_str,
            mode: global_mode.as_str().to_string(),
            deployed_tree_oid: None,
            identity_warnings,
        });
    }

    scenario_service::sync_single_skill_to_tool(
        store,
        &skill.id,
        tool,
        scenario_service::DeployIntent::Managed,
    )?;
    scenario_service::set_active_preset_tool_toggles(
        store,
        &[skill.id.clone()],
        &[tool.to_string()],
        true,
    )?;

    let dep = store
        .list_deployments_for_skill(&skill.id)
        .map_err(AppError::db)?
        .into_iter()
        .find(|d| d.target_id == target.id);

    Ok(TargetDeployOutcome {
        ok: true,
        dry_run: false,
        changed: true,
        skill_id: skill.id.clone(),
        skill_name: skill.name.clone(),
        target_id: target.id.clone(),
        target_display_name: target.display_name.clone(),
        target_kind: target.kind,
        deployment_id: dep.as_ref().map(|d| d.id.clone()),
        relative_path: dep
            .as_ref()
            .map(|d| d.relative_path.clone())
            .unwrap_or(relative_path),
        target_path: dep
            .as_ref()
            .map(|d| d.target_path.clone())
            .unwrap_or(dest_str),
        mode: dep
            .as_ref()
            .map(|d| d.mode.clone())
            .unwrap_or_else(|| global_mode.as_str().to_string()),
        deployed_tree_oid: dep.and_then(|d| d.deployed_tree_oid),
        identity_warnings,
    })
}

fn undeploy_from_global_agent(
    store: &SkillStore,
    skill: &SkillRecord,
    target: &DeploymentTargetRecord,
    opts: TargetUndeployOptions,
) -> Result<TargetUndeployOutcome, AppError> {
    let tool = target.agent_key.as_str();
    let existing_targets = store.get_targets_for_skill(&skill.id).map_err(AppError::db)?;
    let existing_dep = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?
        .into_iter()
        .find(|d| d.skill_id == skill.id);
    let existing_legacy = existing_targets.into_iter().find(|t| t.tool == tool);

    if existing_dep.is_none() && existing_legacy.is_none() {
        return Ok(noop_undeploy_outcome(skill, target, opts.dry_run));
    }

    let (dep_id, target_path_str, mode, rel_path) = match (&existing_dep, &existing_legacy) {
        (Some(dep), _) => (
            dep.id.clone(),
            dep.target_path.clone(),
            dep.mode.clone(),
            dep.relative_path.clone(),
        ),
        (None, Some(leg)) => (
            leg.id.clone(),
            leg.target_path.clone(),
            leg.mode.clone(),
            target_registry::derive_relative_path(&target.skills_dir, &leg.target_path),
        ),
        (None, None) => unreachable!(),
    };

    ensure_wsl_running_app_err(&target_path_str)?;
    let dest_path = PathBuf::from(&target_path_str);
    let central_dir = PathBuf::from(&skill.central_path);

    // Survivor check: keep the physical directory when another global tool still
    // points at the same directory entry (`commands/sync.rs` contract).
    let mut memo: HashMap<PathBuf, PathBuf> = HashMap::new();
    let key = scenario_service::ownership_key(&dest_path, &mut memo);
    let still_referenced = store
        .get_all_targets()
        .map_err(AppError::db)?
        .into_iter()
        .any(|other| {
            !(other.skill_id == skill.id && other.tool == tool)
                && scenario_service::ownership_key(Path::new(&other.target_path), &mut memo) == key
        });

    let disk_state = if still_referenced {
        sync_engine::TargetState::Absent
    } else {
        sync_engine::classify_target(&dest_path, Some(&central_dir))
            .map_err(|e| AppError::io(format!("{e:#}")))?
    };

    if !still_referenced && disk_state != sync_engine::TargetState::Absent {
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

        if let Some(ref dep) = existing_dep {
            verify_undeploy_disk_ownership(dep, target, skill, &dest_path, disk_state, &opts)?;
        } else if matches!(mode.as_str(), "symlink" | "junction")
            && disk_state != sync_engine::TargetState::LinkToSource
        {
            return Err(conflict_single(
                &dest_path,
                "replaced by a foreign link or real entry",
                format!(
                    "Refusing to remove '{}': recorded symlink was replaced on disk",
                    dest_path.display()
                ),
            ));
        }
    }

    if opts.dry_run {
        return Ok(TargetUndeployOutcome {
            ok: true,
            dry_run: true,
            changed: true,
            removed_from_disk: !still_referenced
                && disk_state != sync_engine::TargetState::Absent,
            removed_db_record: true,
            skill_id: skill.id.clone(),
            skill_name: skill.name.clone(),
            target_id: target.id.clone(),
            target_display_name: target.display_name.clone(),
            target_kind: target.kind,
            deployment_id: Some(dep_id),
            relative_path: Some(rel_path),
            target_path: Some(target_path_str),
        });
    }

    let removed_from_disk = if !still_referenced && disk_state != sync_engine::TargetState::Absent {
        file_watcher::mute_self_writes(&dest_path);
        sync_engine::remove_classified_target(&dest_path, disk_state)
            .map_err(|e| AppError::io(format!("{e:#}")))?;
        true
    } else {
        false
    };

    store
        .delete_target(&skill.id, tool)
        .map_err(AppError::db)?;
    if can_use_base_store() {
        baseline::forget_deployment_tree(&dep_id);
    }
    scenario_service::set_active_preset_tool_toggles(
        store,
        &[skill.id.clone()],
        &[tool.to_string()],
        false,
    )?;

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
        deployment_id: Some(dep_id),
        relative_path: Some(rel_path),
        target_path: Some(target_path_str),
    })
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
        let rec = DeploymentTargetRecord {
            id: id.to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("profile:dev".to_string()),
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
}
