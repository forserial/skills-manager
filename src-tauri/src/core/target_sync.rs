//! Per-deployment base tree tracking, symmetric 3-way target/library sync,
//! and opt-in copy-to-symlink conversion (`sm-w5y.4`).
//!
//! Replaces mtime-based sync guessing with exact 5-state classification using
//! per-deployment Git trees pinned in `cache_dir()/baselines.git` under
//! `refs/deployments/<deployment_id>`. All 3-way merges reuse
//! `core::skill_update_merge::{plan_manifests, build, merge_text, exposure}`
//! and never write conflict markers to disk.

mod safety;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::core::audit_log::AuditDraft;
use crate::core::baseline::{
    self, ignore_manifest_of, is_checkpoint_source, record_checkpoint_unlocked,
    validate_manifest_rel_path, BaselineFile, DeploymentTreeData, IgnoreFile,
};
use crate::core::change_notes::MAX_NOTE_CHARS;
use crate::core::repo_lock::RepoLock;
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::skill_update_merge::exposure::{
    ensure_replacement_keeps_local_only, ensure_update_keeps_local_only, CheckFiles, Written,
};
use crate::core::skill_update_merge::{
    self, BaseContent, ConflictKind, FileAction, MergeConflict, MergePlan,
};
use crate::core::target_registry::{
    self, DeploymentRecord, DeploymentTargetRecord, OwnershipClass, UserDisposition,
};
use crate::core::{content_hash, file_watcher, sync_engine};

use safety::{
    apply_file_executable_bit, capture_dir_manifest, carry_over_local_only_files,
    copy_content_and_ignores, ensure_no_protected_entries, ensure_no_symlink_ancestors,
    inspect_protected_entries, manifest_from_tree_data, manifests_equal, place_new_dir_checked,
    preserve_shared_dir_modes, swap_dir_checked, swap_dir_with_symlink_checked,
    two_phase_swap_dirs_checked, unsupported_symlink_target_reason, validated_library_dir,
    validated_target_path, DirManifest, FullInventory, StagedTargetSync, TargetProtectionGuard,
};

// ── public DTOs ──

/// Exact sync classification of one deployment against its central library copy
/// and its last-synced `deployed_tree_oid` base tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetSyncState {
    /// Symlink or junction resolving to the skill's central library directory.
    LinkedInSync,
    /// Copy whose live content, `.gitignore` rules, and (on Unix) exec bits match central.
    InSync,
    /// Central matches `base`; target copy has edits -> safe fast-forward pull.
    TargetEdited,
    /// Target copy matches `base`; central has edits -> safe fast-forward push.
    LibraryAhead,
    /// Both central and target changed relative to `base` -> 3-way merge.
    Diverged,
    /// Copy differs from central and no valid `deployed_tree_oid` base tree is available.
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
        auto_merged_files: Vec<String>,
        conflicts: Vec<TargetMergeConflictDto>,
    },
    Merged {
        deployment_id: String,
        skill_id: String,
        skill_name: String,
        target_id: String,
        dry_run: bool,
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

// ── exact 5-state sync classification ──

/// Classify the exact sync state of a single deployment by ID (read-only).
pub fn classify_deployment_sync(
    store: &SkillStore,
    deployment_id: &str,
) -> Result<DeploymentSyncStatus> {
    let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
    classify_deployment_sync_records(&deployment, &target, &skill)
}

/// Classify all tracked deployments under `target_id` (read-only).
pub fn classify_target_deployments(
    store: &SkillStore,
    target_id: &str,
) -> Result<Vec<DeploymentSyncStatus>> {
    let target = store
        .get_deployment_target(target_id)?
        .with_context(|| format!("deployment target not found: {target_id}"))?;
    let deployments = store.list_deployments_for_target(target_id)?;
    let mut statuses = Vec::with_capacity(deployments.len());
    for deployment in deployments {
        let skill = store
            .get_skill_by_id(&deployment.skill_id)?
            .with_context(|| format!("skill not found for deployment {}: {}", deployment.id, deployment.skill_id))?;
        statuses.push(classify_deployment_sync_records(&deployment, &target, &skill)?);
    }
    Ok(statuses)
}

/// Classify a `(deployment, target, skill)` triple without mutating disk or SQLite.
pub fn classify_deployment_sync_records(
    deployment: &DeploymentRecord,
    target: &DeploymentTargetRecord,
    skill: &SkillRecord,
) -> Result<DeploymentSyncStatus> {
    let central_dir = validated_library_dir(&skill.name, &skill.central_path)?;
    let target_dir =
        validated_target_path(target, &deployment.relative_path, &deployment.target_path)?;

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
        return Ok(status);
    }

    match disk_state {
        sync_engine::TargetState::Absent => {
            status.state = TargetSyncState::Missing;
            return Ok(status);
        }
        sync_engine::TargetState::LinkToSource
        | sync_engine::TargetState::ForeignLink
        | sync_engine::TargetState::RealFile => {
            status.state = TargetSyncState::ForeignReplaced;
            return Ok(status);
        }
        sync_engine::TargetState::RealDir => {}
    }

    let center_manifest = capture_dir_manifest(&central_dir)?;
    let target_manifest = capture_dir_manifest(&target_dir)?;
    let base_tree = match deployment.deployed_tree_oid.as_deref() {
        Some(oid) => baseline::read_deployment_tree(oid)?,
        None => None,
    };
    status.has_base_tree = base_tree.is_some();

    if manifests_equal(&center_manifest, &target_manifest) {
        status.state = TargetSyncState::InSync;
        status.clean_auto_mergeable = true;
        return Ok(status);
    }

    let differing = safety::diff_manifests(&center_manifest, &target_manifest);
    let Some(base_tree) = base_tree else {
        status.state = TargetSyncState::DivergedNoBase;
        status.differing_files = differing;
        return Ok(status);
    };

    let base_manifest = manifest_from_tree_data(&base_tree);
    let center_same_as_base = manifests_equal(&center_manifest, &base_manifest);
    let target_same_as_base = manifests_equal(&target_manifest, &base_manifest);

    if center_same_as_base && !target_same_as_base {
        status.state = TargetSyncState::TargetEdited;
        status.differing_files = differing;
        status.target_changed_files = safety::diff_manifests(&base_manifest, &target_manifest);
        status.clean_auto_mergeable = true;
        return Ok(status);
    }

    if target_same_as_base && !center_same_as_base {
        status.state = TargetSyncState::LibraryAhead;
        status.differing_files = differing;
        status.library_changed_files = safety::diff_manifests(&base_manifest, &center_manifest);
        status.clean_auto_mergeable = true;
        return Ok(status);
    }

    // Both sides changed relative to base: run an in-memory 3-way merge check
    // to compute exact conflict paths without writing anything to disk.
    let conflicts = preview_merge_conflicts(
        &base_tree,
        &base_manifest,
        &center_manifest,
        &target_manifest,
        &central_dir,
        &target_dir,
    )?;

    status.state = TargetSyncState::Diverged;
    status.differing_files = differing;
    status.library_changed_files = safety::diff_manifests(&base_manifest, &center_manifest);
    status.target_changed_files = safety::diff_manifests(&base_manifest, &target_manifest);
    status.clean_auto_mergeable = conflicts.is_empty();
    status.conflicting_files = conflicts;
    Ok(status)
}

fn preview_merge_conflicts(
    base_tree: &DeploymentTreeData,
    base_manifest: &DirManifest,
    center_manifest: &DirManifest,
    target_manifest: &DirManifest,
    central_dir: &Path,
    target_dir: &Path,
) -> Result<Vec<String>> {
    let content_plan = skill_update_merge::plan_manifests(
        &base_manifest.content,
        &center_manifest.content,
        &target_manifest.content,
        |path| both_files_are_text(central_dir, target_dir, path),
    )?;
    let ignore_plan = skill_update_merge::plan_manifests(
        &base_manifest.ignores,
        &center_manifest.ignores,
        &target_manifest.ignores,
        |path| both_files_are_text(central_dir, target_dir, path),
    )?;

    let mut conflicts = BTreeSet::new();
    for entry in content_plan.entries.iter().chain(ignore_plan.entries.iter()) {
        match entry.action {
            FileAction::Hold(_) => {
                conflicts.insert(entry.path.clone());
            }
            FileAction::Merge => {
                let Some(base_blob) = base_tree.blobs.get(&entry.path) else {
                    conflicts.insert(entry.path.clone());
                    continue;
                };
                let lib_bytes = std::fs::read(central_dir.join(&entry.path))?;
                let tgt_bytes = std::fs::read(target_dir.join(&entry.path))?;
                if skill_update_merge::merge_text(&base_blob.bytes, &lib_bytes, &tgt_bytes)?
                    .is_none()
                {
                    conflicts.insert(entry.path.clone());
                }
            }
            _ => {}
        }
    }

    Ok(conflicts.into_iter().collect())
}

// ── pull_from_target ──

/// Pull changes from a copy-mode deployment target into the central library.
///
/// Allowed without `force` when the deployment is `TargetEdited` (fast-forward)
/// or `InSync` (no-op, healing `deployed_tree_oid` when missing). Requires
/// `force == true` for `LibraryAhead`, `Diverged`, or `DivergedNoBase`.
pub fn pull_from_target(
    store: &SkillStore,
    deployment_id: &str,
    force: bool,
    dry_run: bool,
) -> Result<TargetSyncOutcome> {
    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("pull skill from deployment target")?)
    };

    let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
    ensure_copy_deployment(&deployment, "Pull from target")?;
    ensure_no_pending_sync_conflict(store, &skill, "Pull from target")?;

    let central_dir = validated_library_dir(&skill.name, &skill.central_path)?;
    let target_dir =
        validated_target_path(&target, &deployment.relative_path, &deployment.target_path)?;
    let status = classify_deployment_sync_records(&deployment, &target, &skill)?;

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
            let tree_oid = if !dry_run && !status.has_base_tree {
                Some(heal_in_sync_deployment_tree(
                    store,
                    &deployment,
                    &central_dir,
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

    ensure_no_protected_entries("Pull from target", &central_dir)?;
    let pre_central_inventory = FullInventory::capture(&central_dir)?;
    let pre_central_hash = content_hash::hash_directory(&central_dir)?;
    let pre_central_ignores = ignore_manifest_of(&central_dir)?;
    let base_tree = deployment
        .deployed_tree_oid
        .as_deref()
        .and_then(|oid| baseline::read_deployment_tree(oid).ok().flatten());
    let base_ignore_files = base_tree.as_ref().map(ignore_files_from_tree);
    let base_content_manifest = base_tree.as_ref().map(|t| t.content_manifest.as_slice());

    let stage = if dry_run {
        StagedTargetSync::new_private_outside()?
    } else {
        StagedTargetSync::new_sibling(&central_dir)?
    };
    let staged = stage.contents();
    copy_content_and_ignores(&target_dir, &staged)?;
    let preserved_local_only =
        carry_over_local_only_files(&central_dir, &staged, base_content_manifest)?;
    preserve_shared_dir_modes(&central_dir, &staged)?;

    ensure_replacement_keeps_local_only(
        "Pull from target",
        &central_dir,
        &staged,
        base_ignore_files.as_deref(),
        base_content_manifest,
        CheckFiles::ReplacedOrDeleted,
    )?;

    let post_ignores = ignore_manifest_of(&staged)?;
    let staged_hash = content_hash::hash_directory(&staged)?;
    let sibling_plan = plan_sibling_copy_refreshes(
        store,
        &skill.id,
        &deployment.id,
        &central_dir,
        &staged,
        &pre_central_hash,
        &pre_central_ignores,
        &staged_hash,
        &post_ignores,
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

    let _ = validated_library_dir(&skill.name, &skill.central_path)?;
    if pre_central_ignores != post_ignores {
        baseline::remember_replaced_ignore_files(&skill.id, &pre_central_ignores, &post_ignores)?;
    }

    swap_dir_checked(&staged, &central_dir, &pre_central_inventory, "Pull from target")?;
    drop(stage);

    let live_hash = content_hash::hash_directory(&central_dir)?;
    let live_ignores = ignore_manifest_of(&central_dir)?;
    refresh_skill_content_hash(store, &skill, &live_hash)?;

    // Snapshot the written target copy as the new shared base tree OID.
    let tree_oid = baseline::snapshot_deployment_tree(&deployment.id, &target_dir)?;
    let updated_dep = DeploymentRecord {
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        status: "ok".to_string(),
        last_error: None,
        source_hash: Some(live_hash.clone()),
        deployed_tree_oid: Some(tree_oid.clone()),
        ..deployment.clone()
    };
    store.upsert_deployment(&updated_dep)?;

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
        &deployment.id,
        &central_dir,
        &pre_central_hash,
        &pre_central_ignores,
        &live_hash,
        &live_ignores,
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
/// or `InSync` (no-op, healing `deployed_tree_oid` when missing). Requires
/// `force == true` for `TargetEdited`, `Diverged`, or `DivergedNoBase`.
pub fn push_to_target(
    store: &SkillStore,
    deployment_id: &str,
    force: bool,
    dry_run: bool,
) -> Result<TargetSyncOutcome> {
    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("push skill to deployment target")?)
    };

    let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
    ensure_copy_deployment(&deployment, "Push to target")?;

    let central_dir = validated_library_dir(&skill.name, &skill.central_path)?;
    let target_dir =
        validated_target_path(&target, &deployment.relative_path, &deployment.target_path)?;
    let status = classify_deployment_sync_records(&deployment, &target, &skill)?;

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
            let tree_oid = if !dry_run && !status.has_base_tree {
                Some(heal_in_sync_deployment_tree(
                    store,
                    &deployment,
                    &target_dir,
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

    let target_exists = status.state != TargetSyncState::Missing;
    let pre_target_inventory = if target_exists {
        ensure_no_protected_entries("Push to target", &target_dir)?;
        Some(FullInventory::capture(&target_dir)?)
    } else {
        None
    };

    let base_tree = deployment
        .deployed_tree_oid
        .as_deref()
        .and_then(|oid| baseline::read_deployment_tree(oid).ok().flatten());
    let base_ignore_files = base_tree.as_ref().map(ignore_files_from_tree);
    let base_content_manifest = base_tree.as_ref().map(|t| t.content_manifest.as_slice());

    let stage = if dry_run {
        StagedTargetSync::new_private_outside()?
    } else {
        // Ensure parent category folders exist for missing targets before creating sibling stage.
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
    copy_content_and_ignores(&central_dir, &staged)?;

    let preserved_local_only = if target_exists {
        let kept = carry_over_local_only_files(&target_dir, &staged, base_content_manifest)?;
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
        capture_dir_manifest(&central_dir)?
            .content
            .into_iter()
            .map(|f| f.path)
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

    let _ = validated_target_path(&target, &deployment.relative_path, &deployment.target_path)?;
    match pre_target_inventory {
        Some(ref inventory) => {
            swap_dir_checked(&staged, &target_dir, inventory, "Push to target")?;
        }
        None => {
            place_new_dir_checked(&staged, &target_dir, "Push to target")?;
        }
    }
    drop(stage);

    let source_hash = content_hash::hash_directory(&central_dir)?;
    let tree_oid = baseline::snapshot_deployment_tree(&deployment.id, &target_dir)?;
    let updated_dep = DeploymentRecord {
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        status: "ok".to_string(),
        last_error: None,
        source_hash: Some(source_hash),
        deployed_tree_oid: Some(tree_oid.clone()),
        ..deployment.clone()
    };
    store.upsert_deployment(&updated_dep)?;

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
    dry_run: bool,
) -> Result<TargetMergeOutcome> {
    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("merge skill with deployment target")?)
    };

    let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
    ensure_copy_deployment(&deployment, "Merge with target")?;
    ensure_no_pending_sync_conflict(store, &skill, "Merge with target")?;

    let central_dir = validated_library_dir(&skill.name, &skill.central_path)?;
    let target_dir =
        validated_target_path(&target, &deployment.relative_path, &deployment.target_path)?;
    let status = classify_deployment_sync_records(&deployment, &target, &skill)?;

    match status.state {
        TargetSyncState::Missing | TargetSyncState::ForeignReplaced | TargetSyncState::LinkedInSync => {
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
            let tree_oid = if !dry_run && !status.has_base_tree {
                Some(heal_in_sync_deployment_tree(
                    store,
                    &deployment,
                    &central_dir,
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

    let base_tree = deployment
        .deployed_tree_oid
        .as_deref()
        .map(baseline::read_deployment_tree)
        .transpose()?
        .flatten()
        .with_context(|| {
            format!(
                "cannot 3-way merge {}: base tree {:?} is missing from local base store",
                skill.name, deployment.deployed_tree_oid
            )
        })?;

    let resolution_map = validate_resolutions(resolutions.as_deref())?;

    // Check protected metadata & capture pre-stage inventories for BOTH sides
    // before running the merge so concurrent writes are caught cleanly.
    ensure_no_protected_entries("Merge with target (library)", &central_dir)?;
    ensure_no_protected_entries("Merge with target (target)", &target_dir)?;
    let pre_central_inventory = FullInventory::capture(&central_dir)?;
    let pre_target_inventory = FullInventory::capture(&target_dir)?;
    let pre_central_hash = content_hash::hash_directory(&central_dir)?;
    let pre_central_ignores = ignore_manifest_of(&central_dir)?;

    let base_manifest = manifest_from_tree_data(&base_tree);
    let center_manifest = capture_dir_manifest(&central_dir)?;
    let target_manifest = capture_dir_manifest(&target_dir)?;

    let content_plan = skill_update_merge::plan_manifests(
        &base_manifest.content,
        &center_manifest.content,
        &target_manifest.content,
        |path| both_files_are_text(&central_dir, &target_dir, path),
    )?;
    let ignore_plan = skill_update_merge::plan_manifests(
        &base_manifest.ignores,
        &center_manifest.ignores,
        &target_manifest.ignores,
        |path| both_files_are_text(&central_dir, &target_dir, path),
    )?;

    let merge_stage = StagedTargetSync::new_private_outside()?;
    let merged_dir = merge_stage.contents();

    let mut base_files_map = HashMap::new();
    for path in content_plan.paths_with(FileAction::Merge) {
        if let Some(blob) = base_tree.blobs.get(&path) {
            base_files_map.insert(path, blob.bytes.clone());
        }
    }
    let build_result = skill_update_merge::build(
        &content_plan,
        &BaseContent::Files(base_files_map),
        &central_dir,
        &target_dir,
        &merged_dir,
    )?;

    let ignore_result = apply_ignore_merge_plan(
        &ignore_plan,
        &base_tree,
        &central_dir,
        &target_dir,
        &merged_dir,
    )?;

    // Preserve Unix executable-bit changes made on either side.
    apply_merged_exec_bits(
        &content_plan,
        &base_manifest,
        &center_manifest,
        &target_manifest,
        &merged_dir,
    )?;

    let mut auto_merged_files = build_result.merged;
    auto_merged_files.extend(ignore_result.merged);
    auto_merged_files.sort();

    let mut kept_library_files = content_plan.paths_with(FileAction::KeepLocal);
    kept_library_files.extend(ignore_result.kept_library);
    kept_library_files.sort();

    let mut took_target_files = content_plan.paths_with(FileAction::TakeUpstream);
    took_target_files.extend(ignore_result.took_target);
    took_target_files.sort();

    let mut all_conflicts = build_result.conflicts;
    all_conflicts.extend(ignore_result.conflicts);
    all_conflicts.sort_by(|a, b| a.path.cmp(&b.path));

    let conflict_paths: HashSet<&str> = all_conflicts.iter().map(|c| c.path.as_str()).collect();
    for supplied_path in resolution_map.keys() {
        if !conflict_paths.contains(supplied_path.as_str()) {
            bail!(
                "resolution path {supplied_path:?} is not a conflicting file in this merge"
            );
        }
    }

    let mut resolved_files = Vec::new();
    let mut unresolved_dtos = Vec::new();

    for conflict in &all_conflicts {
        match resolution_map.get(&conflict.path) {
            Some(choice) => {
                apply_target_resolution(
                    &conflict.path,
                    choice,
                    &central_dir,
                    &target_dir,
                    &merged_dir,
                )?;
                resolved_files.push(conflict.path.clone());
            }
            None => {
                unresolved_dtos.push(build_conflict_dto(
                    conflict,
                    &base_tree,
                    &central_dir,
                    &target_dir,
                )?);
            }
        }
    }

    if !unresolved_dtos.is_empty() {
        return Ok(TargetMergeOutcome::Conflicts {
            deployment_id: deployment.id,
            skill_id: skill.id,
            skill_name: skill.name,
            target_id: target.id,
            dry_run,
            auto_merged_files,
            conflicts: unresolved_dtos,
        });
    }

    // Build per-side final staged candidates (each side preserves its own
    // non-colliding local-only ignored files and directory modes).
    let base_ignore_files = ignore_files_from_tree(&base_tree);
    let base_content_manifest = base_tree.content_manifest.as_slice();

    let central_stage = if dry_run {
        StagedTargetSync::new_private_outside()?
    } else {
        StagedTargetSync::new_sibling(&central_dir)?
    };
    let central_staged = central_stage.contents();
    copy_content_and_ignores(&merged_dir, &central_staged)?;
    let preserved_library_local_only =
        carry_over_local_only_files(&central_dir, &central_staged, Some(base_content_manifest))?;
    preserve_shared_dir_modes(&central_dir, &central_staged)?;
    ensure_update_keeps_local_only(
        &central_dir,
        &target_dir,
        Written::Tree(&central_staged),
        Some(base_content_manifest),
    )
    .context("Merge with target (library)")?;

    let target_stage = if dry_run {
        StagedTargetSync::new_private_outside()?
    } else {
        StagedTargetSync::new_sibling(&target_dir)?
    };
    let target_staged = target_stage.contents();
    copy_content_and_ignores(&merged_dir, &target_staged)?;
    let preserved_target_local_only =
        carry_over_local_only_files(&target_dir, &target_staged, Some(base_content_manifest))?;
    preserve_shared_dir_modes(&target_dir, &target_staged)?;
    ensure_update_keeps_local_only(
        &target_dir,
        &central_dir,
        Written::Tree(&target_staged),
        Some(base_content_manifest),
    )
    .context("Merge with target (target)")?;

    let post_ignores = ignore_manifest_of(&central_staged)?;
    let staged_hash = content_hash::hash_directory(&central_staged)?;
    let sibling_plan = plan_sibling_copy_refreshes(
        store,
        &skill.id,
        &deployment.id,
        &central_dir,
        &central_staged,
        &pre_central_hash,
        &pre_central_ignores,
        &staged_hash,
        &post_ignores,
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
            state_before: status.state,
            deployed_tree_oid: None,
            auto_merged_files,
            resolved_files,
            kept_library_files,
            took_target_files,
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
    if pre_central_ignores != post_ignores {
        baseline::remember_replaced_ignore_files(&skill.id, &pre_central_ignores, &post_ignores)?;
    }

    two_phase_swap_dirs_checked(
        &central_staged,
        &central_dir,
        &pre_central_inventory,
        &target_staged,
        &target_dir,
        &pre_target_inventory,
        "Merge with target",
    )?;
    drop(central_stage);
    drop(target_stage);

    let live_hash = content_hash::hash_directory(&central_dir)?;
    let live_ignores = ignore_manifest_of(&central_dir)?;
    refresh_skill_content_hash(store, &skill, &live_hash)?;

    let tree_oid = baseline::snapshot_deployment_tree(&deployment.id, &merged_dir)?;
    drop(merge_stage);

    let updated_dep = DeploymentRecord {
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        status: "ok".to_string(),
        last_error: None,
        source_hash: Some(live_hash.clone()),
        deployed_tree_oid: Some(tree_oid.clone()),
        ..deployment.clone()
    };
    store.upsert_deployment(&updated_dep)?;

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
        &deployment.id,
        &central_dir,
        &pre_central_hash,
        &pre_central_ignores,
        &live_hash,
        &live_ignores,
        Some(&base_ignore_files),
        Some(base_content_manifest),
    )?;

    store.log_audit(
        AuditDraft::new("target_merge")
            .skill(skill.id.clone(), skill.name.clone())
            .detail(format!(
                "merged with {} ({} auto-merged, {} resolved)",
                target.display_name,
                auto_merged_files.len(),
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
        state_before: status.state,
        deployed_tree_oid: Some(tree_oid),
        auto_merged_files,
        resolved_files,
        kept_library_files,
        took_target_files,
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
/// non-`InSync` copies, and copies containing protected `.git` / symlink metadata.
pub fn convert_copy_to_symlink(
    store: &SkillStore,
    deployment_id: &str,
    dry_run: bool,
) -> Result<ConvertToSymlinkResult> {
    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("convert copy deployment to symlink")?)
    };

    let (deployment, target, skill) = load_deployment_context(store, deployment_id)?;
    let central_dir = validated_library_dir(&skill.name, &skill.central_path)?;
    let target_dir =
        validated_target_path(&target, &deployment.relative_path, &deployment.target_path)?;

    if let Some(reason) = unsupported_symlink_target_reason(store, &target) {
        bail!("cannot convert {} to symlink: {reason}", skill.name);
    }

    let status = classify_deployment_sync_records(&deployment, &target, &skill)?;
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

    ensure_no_protected_entries("Convert to symlink", &target_dir)?;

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

    let pre_target_inventory = FullInventory::capture(&target_dir)?;
    #[cfg(test)]
    safety::invoke_before_publish_hook(&target_dir);

    let _ = validated_target_path(&target, &deployment.relative_path, &deployment.target_path)?;
    let fallback = sync_engine::link_fallback_for_tool(&target.agent_key);
    swap_dir_with_symlink_checked(&central_dir, &target_dir, &pre_target_inventory, fallback)?;

    let updated = DeploymentRecord {
        mode: "symlink".to_string(),
        status: "ok".to_string(),
        last_error: None,
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        deployed_tree_oid: None,
        ..deployment.clone()
    };
    store.upsert_deployment(&updated)?;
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
///
/// - When `target_id` is `Some(id)`, operates on that target.
/// - When `target_id` is `None`, operates on every enabled target with
///   `auto_link_identical == true`.
/// - Never converts WSL UNC targets, Antigravity project dirs, `.bundled_manifest`
///   entries, `.hub/lock.json` entries, diverged copies, or copies with `.git` /
///   protected metadata.
pub fn link_identical_for_target(
    store: &SkillStore,
    target_id: Option<&str>,
    dry_run: bool,
) -> Result<LinkIdenticalReport> {
    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("link identical target skills")?)
    };

    let targets: Vec<DeploymentTargetRecord> = match target_id {
        Some(id) => vec![store
            .get_deployment_target(id)?
            .with_context(|| format!("deployment target not found: {id}"))?],
        None => store
            .list_deployment_targets()?
            .into_iter()
            .filter(|t| t.enabled && t.auto_link_identical)
            .collect(),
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

        let mut handled_rel_paths = HashSet::new();
        let fallback = sync_engine::link_fallback_for_tool(&target.agent_key);

        // Pass 1: tracked `copy` deployments.
        let deployments = store.list_deployments_for_target(&target.id)?;
        for dep in deployments {
            let norm_rel = target_registry::normalize_relative_path(&dep.relative_path);
            handled_rel_paths.insert(norm_rel.to_lowercase());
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

            let (central_dir, target_dir) = match (
                validated_library_dir(&skill.name, &skill.central_path),
                validated_target_path(target, &dep.relative_path, &dep.target_path),
            ) {
                (Ok(c), Ok(t)) => (c, t),
                (Err(err), _) | (_, Err(err)) => {
                    report.failed.push(LinkIdenticalItem {
                        target_id: target.id.clone(),
                        target_display_name: target.display_name.clone(),
                        relative_path: dep.relative_path.clone(),
                        target_path: dep.target_path.clone(),
                        skill_id: Some(skill.id.clone()),
                        skill_name: Some(skill.name.clone()),
                        deployment_id: Some(dep.id.clone()),
                        entry_id: None,
                        reason: Some(format!("{err:#}")),
                    });
                    continue;
                }
            };

            let base_item = |reason: Option<String>| LinkIdenticalItem {
                target_id: target.id.clone(),
                target_display_name: target.display_name.clone(),
                relative_path: dep.relative_path.clone(),
                target_path: target_dir.to_string_lossy().to_string(),
                skill_id: Some(skill.id.clone()),
                skill_name: Some(skill.name.clone()),
                deployment_id: Some(dep.id.clone()),
                entry_id: None,
                reason,
            };

            if let Some(reason) =
                guard.protected_reason(&dep.relative_path, &target_dir, Some(&skill.name))
            {
                report
                    .skipped_bundled_or_hub
                    .push(base_item(Some(reason.to_string())));
                continue;
            }

            let status = match classify_deployment_sync_records(&dep, target, &skill) {
                Ok(status) => status,
                Err(err) => {
                    report.failed.push(base_item(Some(format!("{err:#}"))));
                    continue;
                }
            };
            if status.state != TargetSyncState::InSync {
                report
                    .skipped_diverged
                    .push(base_item(Some(format!("state is {:?}", status.state))));
                continue;
            }

            match inspect_protected_entries(&target_dir) {
                Ok(protected) if !protected.is_empty() => {
                    report.skipped_diverged.push(base_item(Some(format!(
                        "contains protected entries: {}",
                        protected.join(", ")
                    ))));
                    continue;
                }
                Err(err) => {
                    report.failed.push(base_item(Some(format!("{err:#}"))));
                    continue;
                }
                Ok(_) => {}
            }

            if dry_run {
                if let Err(err) = sync_engine::ensure_dst_not_inside_src(&central_dir, &target_dir)
                {
                    report.failed.push(base_item(Some(format!("{err:#}"))));
                } else {
                    report.linked.push(base_item(None));
                }
                continue;
            }

            let applied = (|| -> Result<()> {
                let pre_inventory = FullInventory::capture(&target_dir)?;
                swap_dir_with_symlink_checked(&central_dir, &target_dir, &pre_inventory, fallback)?;
                let updated = DeploymentRecord {
                    mode: "symlink".to_string(),
                    status: "ok".to_string(),
                    last_error: None,
                    synced_at: Some(chrono::Utc::now().timestamp_millis()),
                    deployed_tree_oid: None,
                    ..dep.clone()
                };
                store.upsert_deployment(&updated)?;
                baseline::forget_deployment_tree(&dep.id);
                Ok(())
            })();

            match applied {
                Ok(()) => report.linked.push(base_item(None)),
                Err(err) => report.failed.push(base_item(Some(format!("{err:#}")))),
            }
        }

        // Pass 2: unmanaged `target_entries` classified as `LibraryMatch` + `Inbox`.
        let entries = store.list_target_entries(Some(&target.id))?;
        for entry in entries {
            if entry.ownership_class != OwnershipClass::LibraryMatch
                || entry.user_disposition != UserDisposition::Inbox
            {
                continue;
            }
            let norm_rel = target_registry::normalize_relative_path(&entry.relative_path);
            if handled_rel_paths.contains(&norm_rel.to_lowercase()) {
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

            match inspect_protected_entries(&target_dir) {
                Ok(protected) if !protected.is_empty() => {
                    report.skipped_diverged.push(base_item(
                        None,
                        Some(format!(
                            "contains protected entries: {}",
                            protected.join(", ")
                        )),
                    ));
                    continue;
                }
                Err(err) => {
                    report.failed.push(base_item(None, Some(format!("{err:#}"))));
                    continue;
                }
                Ok(_) => {}
            }

            let identical = match (
                capture_dir_manifest(&central_dir),
                capture_dir_manifest(&target_dir),
            ) {
                (Ok(center_m), Ok(target_m)) => manifests_equal(&center_m, &target_m),
                (Err(err), _) | (_, Err(err)) => {
                    report.failed.push(base_item(None, Some(format!("{err:#}"))));
                    continue;
                }
            };
            if !identical {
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

            let applied = (|| -> Result<String> {
                let pre_inventory = FullInventory::capture(&target_dir)?;
                swap_dir_with_symlink_checked(&central_dir, &target_dir, &pre_inventory, fallback)?;
                let now = chrono::Utc::now().timestamp_millis();
                let source_hash = content_hash::hash_directory(&central_dir).ok();
                let saved = store.upsert_deployment(&DeploymentRecord {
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
                })?;
                store.delete_target_entry(&entry.id)?;
                Ok(saved.id)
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

// ── internal helpers: merge, sibling refresh & metadata ──

struct IgnoreMergeOutcome {
    merged: Vec<String>,
    kept_library: Vec<String>,
    took_target: Vec<String>,
    conflicts: Vec<MergeConflict>,
}

fn apply_ignore_merge_plan(
    plan: &MergePlan,
    base_tree: &DeploymentTreeData,
    central_dir: &Path,
    target_dir: &Path,
    merged_dir: &Path,
) -> Result<IgnoreMergeOutcome> {
    let mut out = IgnoreMergeOutcome {
        merged: Vec::new(),
        kept_library: Vec::new(),
        took_target: Vec::new(),
        conflicts: Vec::new(),
    };

    for entry in &plan.entries {
        let path = entry.path.as_str();
        match entry.action {
            FileAction::Keep | FileAction::TakeEither => {
                skill_update_merge::copy_file(&central_dir.join(path), &merged_dir.join(path))?;
            }
            FileAction::KeepLocal => {
                skill_update_merge::copy_file(&central_dir.join(path), &merged_dir.join(path))?;
                out.kept_library.push(path.to_string());
            }
            FileAction::TakeUpstream => {
                out.took_target.push(path.to_string());
            }
            FileAction::Delete | FileAction::BothDeleted => {}
            FileAction::StaysDeleted => {
                skill_update_merge::remove_file(merged_dir, path)?;
            }
            FileAction::Merge => {
                let kind = match base_tree.blobs.get(path) {
                    Some(base_blob) => {
                        let lib_bytes = std::fs::read(central_dir.join(path))?;
                        let tgt_bytes = std::fs::read(target_dir.join(path))?;
                        match skill_update_merge::merge_text(
                            &base_blob.bytes,
                            &lib_bytes,
                            &tgt_bytes,
                        )? {
                            Some(merged) => {
                                let merged = if skill_update_merge::uses_crlf(&lib_bytes) {
                                    skill_update_merge::to_crlf(&merged)
                                } else {
                                    merged
                                };
                                skill_update_merge::write_file(&merged_dir.join(path), &merged)?;
                                out.merged.push(path.to_string());
                                continue;
                            }
                            None => ConflictKind::Text,
                        }
                    }
                    None => ConflictKind::BaseUnavailable,
                };
                out.conflicts.push(MergeConflict {
                    path: path.to_string(),
                    kind,
                    local_sha256: optional_raw_sha256(central_dir, path)?,
                    upstream_sha256: optional_raw_sha256(target_dir, path)?,
                });
            }
            FileAction::Hold(kind) => {
                out.conflicts.push(MergeConflict {
                    path: path.to_string(),
                    kind,
                    local_sha256: optional_raw_sha256(central_dir, path)?,
                    upstream_sha256: optional_raw_sha256(target_dir, path)?,
                });
            }
        }
    }

    Ok(out)
}

fn apply_merged_exec_bits(
    plan: &MergePlan,
    base_manifest: &DirManifest,
    center_manifest: &DirManifest,
    target_manifest: &DirManifest,
    merged_dir: &Path,
) -> Result<()> {
    if !cfg!(unix) {
        return Ok(());
    }
    for entry in &plan.entries {
        if entry.action.is_absent() {
            continue;
        }
        let dest = merged_dir.join(&entry.path);
        if !dest.is_file() {
            continue;
        }
        let base_exec = base_manifest.executables.get(&entry.path).copied();
        let center_exec = center_manifest.executables.get(&entry.path).copied();
        let target_exec = target_manifest.executables.get(&entry.path).copied();
        let desired = match (base_exec, center_exec, target_exec) {
            (Some(b), Some(c), Some(t)) if c == b && t != b => Some(t),
            (Some(b), Some(c), Some(t)) if t == b && c != b => Some(c),
            (_, Some(c), _) => Some(c),
            (_, None, Some(t)) => Some(t),
            _ => None,
        };
        if let Some(exec) = desired {
            apply_file_executable_bit(&dest, exec)?;
        }
    }
    Ok(())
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

fn apply_target_resolution(
    path: &str,
    choice: &TargetResolutionChoice,
    central_dir: &Path,
    target_dir: &Path,
    merged_dir: &Path,
) -> Result<()> {
    validate_manifest_rel_path(path)?;
    let dest = merged_dir.join(path);
    match choice {
        TargetResolutionChoice::KeepLibrary => {
            let src = central_dir.join(path);
            if src.is_file() {
                skill_update_merge::copy_file(&src, &dest)?;
            } else {
                skill_update_merge::remove_file(merged_dir, path)?;
            }
        }
        TargetResolutionChoice::KeepTarget => {
            let src = target_dir.join(path);
            if src.is_file() {
                skill_update_merge::copy_file(&src, &dest)?;
            } else {
                skill_update_merge::remove_file(merged_dir, path)?;
            }
        }
        TargetResolutionChoice::CustomContent { content } => {
            if skill_update_merge::has_conflict_markers(content.as_bytes()) {
                bail!("custom resolution for {path:?} still contains conflict markers");
            }
            skill_update_merge::write_file(&dest, content.as_bytes())?;
        }
    }
    Ok(())
}

fn build_conflict_dto(
    conflict: &MergeConflict,
    base_tree: &DeploymentTreeData,
    central_dir: &Path,
    target_dir: &Path,
) -> Result<TargetMergeConflictDto> {
    let base_bytes = base_tree.blobs.get(&conflict.path).map(|b| b.bytes.as_slice());
    let lib_bytes = read_optional_bytes(&central_dir.join(&conflict.path))?;
    let tgt_bytes = read_optional_bytes(&target_dir.join(&conflict.path))?;

    let is_binary = conflict.kind == ConflictKind::Binary
        || base_bytes.is_some_and(|b| !skill_update_merge::is_text(b))
        || lib_bytes
            .as_deref()
            .is_some_and(|b| !skill_update_merge::is_text(b))
        || tgt_bytes
            .as_deref()
            .is_some_and(|b| !skill_update_merge::is_text(b));

    let to_text = |bytes: Option<&[u8]>| -> Option<String> {
        if is_binary {
            return None;
        }
        bytes.and_then(|b| std::str::from_utf8(b).ok().map(str::to_string))
    };

    Ok(TargetMergeConflictDto {
        path: conflict.path.clone(),
        kind: conflict.kind,
        description: conflict.kind.describe().to_string(),
        base_content: to_text(base_bytes),
        library_content: to_text(lib_bytes.as_deref()),
        target_content: to_text(tgt_bytes.as_deref()),
        is_binary,
    })
}

struct SiblingCopyPlan {
    clean_to_refresh: Vec<(DeploymentRecord, PathBuf)>,
    skipped_paths: Vec<String>,
}

impl SiblingCopyPlan {
    fn planned_paths(&self) -> Vec<String> {
        self.clean_to_refresh
            .iter()
            .map(|(dep, _)| dep.target_path.clone())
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
    pre_lib_hash: &str,
    pre_lib_ignores: &[BaselineFile],
    post_lib_hash: &str,
    post_lib_ignores: &[BaselineFile],
    base_ignore_files: Option<&[IgnoreFile]>,
    base_content_manifest: Option<&[BaselineFile]>,
) -> Result<SiblingCopyPlan> {
    let deployments = store.list_deployments_for_skill(skill_id)?;
    let replaced_ignores = baseline::replaced_ignore_files(skill_id).unwrap_or_default();
    let mut clean_to_refresh = Vec::new();
    let mut skipped_paths = Vec::new();

    for dep in deployments {
        if dep.id == origin_deployment_id || dep.mode != "copy" || !dep.enabled {
            continue;
        }
        let Some(target) = store.get_deployment_target(&dep.target_id)? else {
            skipped_paths.push(dep.target_path.clone());
            continue;
        };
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
        match disk_state {
            sync_engine::TargetState::RealDir => {
                if inspect_protected_entries(&target_dir).map_or(true, |p| !p.is_empty()) {
                    skipped_paths.push(dep.target_path.clone());
                    continue;
                }
                let Ok(copy_hash) = content_hash::hash_directory(&target_dir) else {
                    skipped_paths.push(dep.target_path.clone());
                    continue;
                };
                let Ok(copy_ignores) = ignore_manifest_of(&target_dir) else {
                    skipped_paths.push(dep.target_path.clone());
                    continue;
                };
                if copy_hash == post_lib_hash && copy_ignores == post_lib_ignores {
                    continue;
                }
                let content_clean = copy_hash == pre_lib_hash
                    || dep
                        .source_hash
                        .as_deref()
                        .is_some_and(|h| h == copy_hash);
                let ignores_clean = copy_ignores == pre_lib_ignores
                    || copy_ignores == post_lib_ignores
                    || replaced_ignores.iter().any(|old| old == &copy_ignores);
                if !content_clean || !ignores_clean {
                    skipped_paths.push(dep.target_path.clone());
                    continue;
                }

                let exposure_ok = ensure_replacement_keeps_local_only(
                    "Refresh sibling copy",
                    &target_dir,
                    candidate_library,
                    base_ignore_files,
                    base_content_manifest,
                    CheckFiles::ReplacedOrDeleted,
                )
                .is_ok();
                if !exposure_ok {
                    skipped_paths.push(dep.target_path.clone());
                    continue;
                }

                clean_to_refresh.push((dep, target_dir));
            }
            _ => {
                skipped_paths.push(dep.target_path.clone());
            }
        }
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
    origin_deployment_id: &str,
    central_dir: &Path,
    pre_lib_hash: &str,
    pre_lib_ignores: &[BaselineFile],
    live_hash: &str,
    live_ignores: &[BaselineFile],
    base_ignore_files: Option<&[IgnoreFile]>,
    base_content_manifest: Option<&[BaselineFile]>,
) -> Result<(Vec<String>, Vec<String>)> {
    let plan = plan_sibling_copy_refreshes(
        store,
        skill_id,
        origin_deployment_id,
        central_dir,
        central_dir,
        pre_lib_hash,
        pre_lib_ignores,
        live_hash,
        live_ignores,
        base_ignore_files,
        base_content_manifest,
    )?;

    let mut refreshed = Vec::new();
    let mut skipped = plan.skipped_paths;

    for (dep, target_dir) in plan.clean_to_refresh {
        let applied = (|| -> Result<()> {
            ensure_no_protected_entries("Refresh sibling copy", &target_dir)?;
            let pre_inventory = FullInventory::capture(&target_dir)?;
            let stage = StagedTargetSync::new_sibling(&target_dir)?;
            let staged = stage.contents();
            copy_content_and_ignores(central_dir, &staged)?;
            let _ = carry_over_local_only_files(&target_dir, &staged, base_content_manifest)?;
            preserve_shared_dir_modes(&target_dir, &staged)?;
            ensure_replacement_keeps_local_only(
                "Refresh sibling copy",
                &target_dir,
                &staged,
                base_ignore_files,
                base_content_manifest,
                CheckFiles::ReplacedOrDeleted,
            )?;
            swap_dir_checked(&staged, &target_dir, &pre_inventory, "Refresh sibling copy")?;
            drop(stage);

            let tree_oid = baseline::snapshot_deployment_tree(&dep.id, &target_dir)?;
            let updated = DeploymentRecord {
                synced_at: Some(chrono::Utc::now().timestamp_millis()),
                status: "ok".to_string(),
                last_error: None,
                source_hash: Some(live_hash.to_string()),
                deployed_tree_oid: Some(tree_oid),
                ..dep.clone()
            };
            store.upsert_deployment(&updated)?;
            Ok(())
        })();

        match applied {
            Ok(()) => refreshed.push(dep.target_path),
            Err(err) => {
                log::warn!(
                    "skipped sibling copy refresh for {}: {err:#}",
                    dep.target_path
                );
                skipped.push(dep.target_path);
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
    dir: &Path,
) -> Result<String> {
    let tree_oid = baseline::snapshot_deployment_tree(&deployment.id, dir)?;
    let source_hash = content_hash::hash_directory(dir).ok();
    let updated = DeploymentRecord {
        synced_at: Some(chrono::Utc::now().timestamp_millis()),
        status: "ok".to_string(),
        last_error: None,
        source_hash: source_hash.or_else(|| deployment.source_hash.clone()),
        deployed_tree_oid: Some(tree_oid.clone()),
        ..deployment.clone()
    };
    store.upsert_deployment(&updated)?;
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

fn ignore_files_from_tree(tree: &DeploymentTreeData) -> Vec<IgnoreFile> {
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

fn both_files_are_text(central_dir: &Path, target_dir: &Path, rel: &str) -> Result<bool> {
    let lib = std::fs::read(central_dir.join(rel))
        .with_context(|| format!("failed to read {}", central_dir.join(rel).display()))?;
    let tgt = std::fs::read(target_dir.join(rel))
        .with_context(|| format!("failed to read {}", target_dir.join(rel).display()))?;
    Ok(skill_update_merge::is_text(&lib) && skill_update_merge::is_text(&tgt))
}

fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn optional_raw_sha256(dir: &Path, rel: &str) -> Result<Option<String>> {
    Ok(read_optional_bytes(&dir.join(rel))?.map(|bytes| skill_update_merge::raw_sha256(&bytes)))
}

fn truncate_note(note: &str) -> String {
    let collapsed = note.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_NOTE_CHARS).collect()
}

#[cfg(test)]
mod tests;
