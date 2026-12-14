//! Tauri commands for pins and the upstream commit list (sm-69q.5).
//!
//! Thin wrappers over `core::pinning`; every call runs on a blocking thread.

use std::sync::Arc;

use tauri::State;

use crate::core::audit_policy;
use crate::core::error::AppError;
use crate::core::pinning::{self, PinState, UpstreamCommits};
use crate::core::skill_store::SkillStore;

/// The skill's pin while it is pinned, else `null`.
#[tauri::command]
pub async fn get_skill_pin(skill_id: String) -> Result<Option<PinState>, AppError> {
    tauri::async_runtime::spawn_blocking(move || Ok(pinning::active(&skill_id))).await?
}

#[tauri::command]
pub async fn pin_skill(
    skill_id: String,
    note: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<PinState, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        pin_skill_internal(&store, &skill_id, note.as_deref())
    })
    .await?
}

#[tauri::command]
pub async fn unpin_skill(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<PinState, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || unpin_skill_internal(&store, &skill_id)).await?
}

/// Pin `skill_id`, for the app and `skills pin`. A hold the audit log had
/// for it is over: once the pin is lifted, the next hold is news (sm-2eo.2).
pub fn pin_skill_internal(
    store: &SkillStore,
    skill_id: &str,
    note: Option<&str>,
) -> Result<PinState, AppError> {
    let was_pinned = pinning::holds(skill_id);
    let state = pinning::pin(store, skill_id, note)?;
    end_hold_if_pin_changed(store, skill_id, was_pinned);
    Ok(state)
}

/// Unpin `skill_id`, for the app and `skills unpin`; see [`pin_skill_internal`].
pub fn unpin_skill_internal(store: &SkillStore, skill_id: &str) -> Result<PinState, AppError> {
    let was_pinned = pinning::holds(skill_id);
    let state = pinning::unpin(store, skill_id)?;
    end_hold_if_pin_changed(store, skill_id, was_pinned);
    Ok(state)
}

/// Only pinning or unpinning ends a hold: re-pinning a pinned skill to
/// change its note, or unpinning one that was not pinned, leaves it as one.
fn end_hold_if_pin_changed(store: &SkillStore, skill_id: &str, was_pinned: bool) {
    if pinning::holds(skill_id) != was_pinned {
        audit_policy::end_hold(store, skill_id);
    }
}

/// Upstream commits since the skill's baseline that touch its directory.
#[tauri::command]
pub async fn get_skill_upstream_commits(
    skill_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<UpstreamCommits, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        pinning::upstream_commits(&store, &skill_id, store.proxy_url().as_deref())
    })
    .await?
}
