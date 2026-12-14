//! The Health panel's commands (sm-2eo.7). Fork-only.
//!
//! The panel renders the same report as `skills-manager-cli health`. Its
//! actions use the existing commands (`update_skill`, `keep_skill_as_local`,
//! `pin_skill`), except pointing a skill at another Git source, which only the
//! CLI's `skills set-source` offered so far.
use std::sync::Arc;

use tauri::State;

use crate::commands::skills::{set_git_source_internal, SetSourceResult};
use crate::core::error::AppError;
use crate::core::health_report::{self, HealthReport};
use crate::core::skill_store::SkillStore;

/// The report from what is on record. No network.
#[tauri::command]
pub async fn get_health_report(
    store: State<'_, Arc<SkillStore>>,
) -> Result<HealthReport, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || health_report::build(&store)).await?
}

/// Check the skill sources and the backup remote, then report.
#[tauri::command]
pub async fn check_health(store: State<'_, Arc<SkillStore>>) -> Result<HealthReport, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || health_report::check_and_build(&store)).await?
}

/// Point a skill at another Git source, in place, as `skills set-source`
/// does. Without `replace_library_copy` it refuses when the new source's
/// files differ from the library copy, so nothing that may exist nowhere else
/// is replaced unasked.
#[tauri::command]
pub async fn set_skill_git_source(
    skill_id: String,
    git_url: String,
    subpath: Option<String>,
    branch: Option<String>,
    replace_library_copy: bool,
    store: State<'_, Arc<SkillStore>>,
) -> Result<SetSourceResult, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let proxy_url = store.proxy_url();
        set_git_source_internal(
            &store,
            &skill_id,
            git_url.trim(),
            subpath
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty()),
            branch
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty()),
            proxy_url.as_deref(),
            replace_library_copy,
            false,
        )
    })
    .await?
}
