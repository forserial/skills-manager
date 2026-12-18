//! Tauri commands and reusable `*_internal` helpers for two-way copy sync,
//! 3-way target/library merge, and opt-in symlink conversion (`sm-w5y.4`).
//!
//! Ready for `W2-C` to wire into `lib.rs` and `skills-manager-cli.rs`.

use std::sync::Arc;
use tauri::State;

use crate::core::error::AppError;
use crate::core::skill_store::SkillStore;
use crate::core::target_sync::{
    self, ConvertToSymlinkResult, DeploymentSyncStatus, LinkIdenticalReport, TargetFileResolution,
    TargetMergeOutcome, TargetSkillDiffDto, TargetSyncOutcome,
};

fn internal(err: anyhow::Error) -> AppError {
    AppError::internal(format!("{err:#}"))
}

pub fn classify_deployment_sync_internal(
    store: &SkillStore,
    deployment_id: &str,
) -> Result<DeploymentSyncStatus, AppError> {
    target_sync::classify_deployment_sync(store, deployment_id).map_err(internal)
}

#[tauri::command]
pub async fn classify_deployment_sync(
    deployment_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<DeploymentSyncStatus, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        classify_deployment_sync_internal(&store, &deployment_id)
    })
    .await?
}

pub fn classify_target_deployments_internal(
    store: &SkillStore,
    target_id: &str,
) -> Result<Vec<DeploymentSyncStatus>, AppError> {
    target_sync::classify_target_deployments(store, target_id).map_err(internal)
}

#[tauri::command]
pub async fn classify_target_deployments(
    target_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<DeploymentSyncStatus>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        classify_target_deployments_internal(&store, &target_id)
    })
    .await?
}

pub fn pull_from_target_internal(
    store: &SkillStore,
    deployment_id: &str,
    force: bool,
    dry_run: bool,
) -> Result<TargetSyncOutcome, AppError> {
    target_sync::pull_from_target(store, deployment_id, force, dry_run).map_err(internal)
}

#[tauri::command]
pub async fn pull_from_target(
    deployment_id: String,
    force: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetSyncOutcome, AppError> {
    let store = store.inner().clone();
    let force = force.unwrap_or(false);
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        pull_from_target_internal(&store, &deployment_id, force, dry_run)
    })
    .await?
}

pub fn push_to_target_internal(
    store: &SkillStore,
    deployment_id: &str,
    force: bool,
    dry_run: bool,
) -> Result<TargetSyncOutcome, AppError> {
    target_sync::push_to_target(store, deployment_id, force, dry_run).map_err(internal)
}

#[tauri::command]
pub async fn push_to_target(
    deployment_id: String,
    force: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetSyncOutcome, AppError> {
    let store = store.inner().clone();
    let force = force.unwrap_or(false);
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        push_to_target_internal(&store, &deployment_id, force, dry_run)
    })
    .await?
}

pub fn merge_with_target_internal(
    store: &SkillStore,
    deployment_id: &str,
    resolutions: Option<Vec<TargetFileResolution>>,
    expected_witness: Option<&str>,
    dry_run: bool,
) -> Result<TargetMergeOutcome, AppError> {
    target_sync::merge_with_target(store, deployment_id, resolutions, expected_witness, dry_run)
        .map_err(internal)
}

#[tauri::command]
pub async fn merge_with_target(
    deployment_id: String,
    resolutions: Option<Vec<TargetFileResolution>>,
    expected_witness: Option<String>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetMergeOutcome, AppError> {
    let store = store.inner().clone();
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        merge_with_target_internal(
            &store,
            &deployment_id,
            resolutions,
            expected_witness.as_deref(),
            dry_run,
        )
    })
    .await?
}

pub fn get_target_entry_or_deployment_diff_internal(
    store: &SkillStore,
    deployment_id: Option<&str>,
    inbox_entry_id: Option<&str>,
) -> Result<TargetSkillDiffDto, AppError> {
    target_sync::get_target_entry_or_deployment_diff(store, deployment_id, inbox_entry_id)
        .map_err(internal)
}

#[tauri::command]
pub async fn get_target_entry_or_deployment_diff(
    deployment_id: Option<String>,
    inbox_entry_id: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetSkillDiffDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        get_target_entry_or_deployment_diff_internal(
            &store,
            deployment_id.as_deref(),
            inbox_entry_id.as_deref(),
        )
    })
    .await?
}

pub fn convert_copy_to_symlink_internal(
    store: &SkillStore,
    deployment_id: &str,
    dry_run: bool,
) -> Result<ConvertToSymlinkResult, AppError> {
    target_sync::convert_copy_to_symlink(store, deployment_id, dry_run).map_err(internal)
}

#[tauri::command]
pub async fn convert_copy_to_symlink(
    deployment_id: String,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ConvertToSymlinkResult, AppError> {
    let store = store.inner().clone();
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        convert_copy_to_symlink_internal(&store, &deployment_id, dry_run)
    })
    .await?
}

pub fn link_identical_for_target_internal(
    store: &SkillStore,
    target_id: Option<&str>,
    dry_run: bool,
) -> Result<LinkIdenticalReport, AppError> {
    target_sync::link_identical_for_target(store, target_id, dry_run).map_err(internal)
}

#[tauri::command]
pub async fn link_identical_for_target(
    target_id: Option<String>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<LinkIdenticalReport, AppError> {
    let store = store.inner().clone();
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        link_identical_for_target_internal(&store, target_id.as_deref(), dry_run)
    })
    .await?
}
