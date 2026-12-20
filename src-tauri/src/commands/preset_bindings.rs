//! Tauri IPC commands for device-local preset-to-target bindings, per-target
//! skill exclusions, live drift inspection, Effective Load impact preview,
//! safe additive reconciliation, and opt-in binding suggestions (`B-5`).

use serde::Serialize;
use std::sync::Arc;
use tauri::State;

use crate::core::{
    error::AppError,
    preset_bindings::{
        self, SuggestedTargetPresetBinding, TargetPresetBindingRecord, TargetPresetDriftReport,
        TargetPresetExclusionRecord, TargetReconcileImpactPreview, TargetReconcileOptions,
        TargetReconcileResult, UnbindPresetResult,
    },
    skill_store::SkillStore,
};

fn refresh_tray_menu_best_effort(app: &tauri::AppHandle) {
    if let Err(err) = crate::refresh_tray_menu(app) {
        log::warn!("Failed to refresh tray menu after preset binding mutation: {err}");
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BindPresetToTargetResponse {
    pub binding: TargetPresetBindingRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconcile: Option<TargetReconcileResult>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetTargetSkillExclusionResponse {
    pub target_id: String,
    pub skill_id: String,
    pub excluded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconcile: Option<TargetReconcileResult>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SuggestTargetBindingsResponse {
    pub suggestions: Vec<SuggestedTargetPresetBinding>,
    pub applied_bindings: usize,
    pub applied_exclusions: usize,
}

// ── Blocking Helpers (directly testable without a live Tauri AppHandle) ──

pub(crate) fn list_target_preset_bindings_blocking(
    store: &SkillStore,
    target_id: Option<&str>,
    preset_id: Option<&str>,
) -> Result<Vec<TargetPresetBindingRecord>, AppError> {
    preset_bindings::list_target_preset_bindings(store, target_id, preset_id)
}

pub(crate) fn list_target_skill_exclusions_blocking(
    store: &SkillStore,
    target_id: Option<&str>,
    skill_id: Option<&str>,
) -> Result<Vec<TargetPresetExclusionRecord>, AppError> {
    let mut rows = preset_bindings::list_target_preset_exclusions(store, target_id)?;
    if let Some(sid) = skill_id {
        rows.retain(|row| row.skill_id == sid);
    }
    Ok(rows)
}

pub(crate) fn bind_preset_to_target_blocking(
    store: &SkillStore,
    target_id: &str,
    preset_id: &str,
    reconcile_now: bool,
) -> Result<BindPresetToTargetResponse, AppError> {
    let binding = preset_bindings::bind_preset_to_target(store, target_id, preset_id)?;
    let reconcile = if reconcile_now {
        Some(preset_bindings::reconcile_target_presets(
            store,
            target_id,
            TargetReconcileOptions::default(),
        )?)
    } else {
        None
    };
    Ok(BindPresetToTargetResponse { binding, reconcile })
}

pub(crate) fn unbind_preset_from_target_blocking(
    store: &SkillStore,
    target_id: &str,
    preset_id: &str,
    keep_deployed: bool,
    allow_discard_copy_edits: bool,
    dry_run: bool,
) -> Result<UnbindPresetResult, AppError> {
    preset_bindings::unbind_preset_from_target(
        store,
        target_id,
        preset_id,
        keep_deployed,
        allow_discard_copy_edits,
        dry_run,
    )
}

pub(crate) fn set_target_skill_exclusion_blocking(
    store: &SkillStore,
    target_id: &str,
    skill_id: &str,
    excluded: bool,
    reason: Option<&str>,
    reconcile_now: bool,
) -> Result<SetTargetSkillExclusionResponse, AppError> {
    preset_bindings::set_target_skill_exclusion(store, target_id, skill_id, excluded, reason)?;
    let reconcile = if reconcile_now {
        Some(preset_bindings::reconcile_target_presets(
            store,
            target_id,
            TargetReconcileOptions::default(),
        )?)
    } else {
        None
    };
    Ok(SetTargetSkillExclusionResponse {
        target_id: target_id.to_string(),
        skill_id: skill_id.to_string(),
        excluded,
        reconcile,
    })
}

pub(crate) fn preview_target_preset_reconcile_blocking(
    store: &SkillStore,
    target_id: &str,
    prune_extras: bool,
    include_surface_impact: bool,
) -> Result<TargetReconcileImpactPreview, AppError> {
    if include_surface_impact {
        return preset_bindings::preview_target_reconcile_impact(store, target_id, prune_extras);
    }

    let drift = preset_bindings::evaluate_target_preset_drift(store, target_id)?;
    let dry = preset_bindings::reconcile_target_presets(
        store,
        target_id,
        TargetReconcileOptions {
            prune_extras,
            allow_discard_copy_edits: false,
            dry_run: true,
        },
    )?;

    if dry.status == "target_disabled" || dry.status == "target_offline" {
        return Ok(TargetReconcileImpactPreview {
            target_id: dry.target_id,
            target_status: dry.status,
            target_status_reason: dry.status_reason,
            drift,
            planned_additions: Vec::new(),
            planned_removals: Vec::new(),
            planned_removal_paths: Vec::new(),
            blocked_additions: Vec::new(),
            blocked_removals: Vec::new(),
            surface_impacts: Vec::new(),
            surface_errors: Vec::new(),
            identity_warnings: Vec::new(),
        });
    }

    let planned_additions = dry.deployed.iter().map(|i| i.skill_id.clone()).collect();
    let mut planned_removals = Vec::new();
    let mut planned_removal_paths = Vec::new();
    let mut seen_removals = std::collections::HashSet::new();
    for item in dry.undeployed.iter().chain(dry.pruned.iter()) {
        if seen_removals.insert(item.skill_id.clone()) {
            planned_removals.push(item.skill_id.clone());
        }
        if let Some(ref p) = item.target_path {
            planned_removal_paths.push(p.clone());
        }
    }
    let mut blocked_additions = Vec::new();
    let mut blocked_removals = Vec::new();
    for item in dry.blocked.into_iter().chain(dry.failed.into_iter()) {
        if item.deployment_id.is_some() {
            blocked_removals.push(item);
        } else {
            blocked_additions.push(item);
        }
    }

    Ok(TargetReconcileImpactPreview {
        target_id: dry.target_id,
        target_status: "ready".to_string(),
        target_status_reason: None,
        drift,
        planned_additions,
        planned_removals,
        planned_removal_paths,
        blocked_additions,
        blocked_removals,
        surface_impacts: Vec::new(),
        surface_errors: Vec::new(),
        identity_warnings: dry.identity_warnings,
    })
}

pub(crate) fn suggest_target_preset_bindings_blocking(
    store: &SkillStore,
    target_id: Option<&str>,
    apply: bool,
) -> Result<SuggestTargetBindingsResponse, AppError> {
    let suggestions = preset_bindings::suggest_target_preset_bindings(store, target_id)?;
    let mut applied_bindings = 0usize;
    let mut applied_exclusions = 0usize;
    if apply {
        for suggestion in &suggestions {
            preset_bindings::bind_preset_to_target(
                store,
                &suggestion.target_id,
                &suggestion.preset_id,
            )?;
            applied_bindings += 1;
            for skill_id in &suggestion.suggested_exclusions {
                preset_bindings::set_target_skill_exclusion(
                    store,
                    &suggestion.target_id,
                    skill_id,
                    true,
                    Some("suggested from existing target deployments"),
                )?;
                applied_exclusions += 1;
            }
        }
    }
    Ok(SuggestTargetBindingsResponse {
        suggestions,
        applied_bindings,
        applied_exclusions,
    })
}

// ── Tauri IPC Commands ──

#[tauri::command]
pub async fn list_target_preset_bindings(
    target_id: Option<String>,
    preset_id: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<TargetPresetBindingRecord>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        list_target_preset_bindings_blocking(&store, target_id.as_deref(), preset_id.as_deref())
    })
    .await?
}

#[tauri::command]
pub async fn list_target_skill_exclusions(
    target_id: Option<String>,
    skill_id: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<TargetPresetExclusionRecord>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        list_target_skill_exclusions_blocking(&store, target_id.as_deref(), skill_id.as_deref())
    })
    .await?
}

#[tauri::command]
pub async fn bind_preset_to_target(
    app: tauri::AppHandle,
    target_id: String,
    preset_id: String,
    reconcile_now: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<BindPresetToTargetResponse, AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        bind_preset_to_target_blocking(
            &store,
            &target_id,
            &preset_id,
            reconcile_now.unwrap_or(false),
        )
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn unbind_preset_from_target(
    app: tauri::AppHandle,
    target_id: String,
    preset_id: String,
    keep_deployed: Option<bool>,
    allow_discard_copy_edits: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<UnbindPresetResult, AppError> {
    let store = store.inner().clone();
    let is_dry = dry_run.unwrap_or(false);
    let result = tauri::async_runtime::spawn_blocking(move || {
        unbind_preset_from_target_blocking(
            &store,
            &target_id,
            &preset_id,
            keep_deployed.unwrap_or(true),
            allow_discard_copy_edits.unwrap_or(false),
            is_dry,
        )
    })
    .await?;
    if result.is_ok() && !is_dry {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn set_target_skill_exclusion(
    app: tauri::AppHandle,
    target_id: String,
    skill_id: String,
    excluded: bool,
    reason: Option<String>,
    reconcile_now: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<SetTargetSkillExclusionResponse, AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        set_target_skill_exclusion_blocking(
            &store,
            &target_id,
            &skill_id,
            excluded,
            reason.as_deref(),
            reconcile_now.unwrap_or(false),
        )
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn get_target_preset_drift(
    target_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetPresetDriftReport, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        preset_bindings::evaluate_target_preset_drift(&store, &target_id)
    })
    .await?
}

#[tauri::command]
pub async fn get_all_target_preset_drifts(
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<TargetPresetDriftReport>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        preset_bindings::evaluate_all_target_preset_drifts(&store)
    })
    .await?
}

#[tauri::command]
pub async fn preview_target_preset_reconcile(
    target_id: String,
    prune_extras: Option<bool>,
    include_surface_impact: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetReconcileImpactPreview, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        preview_target_preset_reconcile_blocking(
            &store,
            &target_id,
            prune_extras.unwrap_or(false),
            include_surface_impact.unwrap_or(true),
        )
    })
    .await?
}

#[tauri::command]
pub async fn reconcile_target_presets(
    app: tauri::AppHandle,
    target_id: String,
    prune_extras: Option<bool>,
    allow_discard_copy_edits: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetReconcileResult, AppError> {
    let store = store.inner().clone();
    let is_dry = dry_run.unwrap_or(false);
    let result = tauri::async_runtime::spawn_blocking(move || {
        preset_bindings::reconcile_target_presets(
            &store,
            &target_id,
            TargetReconcileOptions {
                prune_extras: prune_extras.unwrap_or(false),
                allow_discard_copy_edits: allow_discard_copy_edits.unwrap_or(false),
                dry_run: is_dry,
            },
        )
    })
    .await?;
    if result.is_ok() && !is_dry {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn reconcile_all_target_presets(
    app: tauri::AppHandle,
    preset_id: Option<String>,
    prune_extras: Option<bool>,
    allow_discard_copy_edits: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<TargetReconcileResult>, AppError> {
    let store = store.inner().clone();
    let is_dry = dry_run.unwrap_or(false);
    let result = tauri::async_runtime::spawn_blocking(move || {
        preset_bindings::reconcile_all_bound_targets(
            &store,
            preset_id.as_deref(),
            TargetReconcileOptions {
                prune_extras: prune_extras.unwrap_or(false),
                allow_discard_copy_edits: allow_discard_copy_edits.unwrap_or(false),
                dry_run: is_dry,
            },
        )
    })
    .await?;
    if result.is_ok() && !is_dry {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn suggest_target_preset_bindings(
    app: tauri::AppHandle,
    target_id: Option<String>,
    apply: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<SuggestTargetBindingsResponse, AppError> {
    let store = store.inner().clone();
    let do_apply = apply.unwrap_or(false);
    let result = tauri::async_runtime::spawn_blocking(move || {
        suggest_target_preset_bindings_blocking(&store, target_id.as_deref(), do_apply)
    })
    .await?;
    if result.is_ok() && do_apply {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::skill_store::{ScenarioRecord, SkillRecord};
    use crate::core::target_registry::{self, DeploymentTargetRecord, TargetKind};
    use std::fs;
    use std::sync::MutexGuard;
    use tempfile::TempDir;

    struct TestOverridesGuard {
        _lock: MutexGuard<'static, ()>,
    }

    impl TestOverridesGuard {
        fn acquire() -> Self {
            Self {
                _lock: central_repo::test_base_dir_lock(),
            }
        }
    }

    impl Drop for TestOverridesGuard {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            central_repo::set_test_config_path_override(None);
        }
    }

    struct IpcBindingsFixture {
        store: SkillStore,
        tmp: TempDir,
        _guard: TestOverridesGuard,
    }

    impl IpcBindingsFixture {
        fn new() -> Self {
            let guard = TestOverridesGuard::acquire();
            let tmp = tempfile::tempdir().unwrap();
            central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
            central_repo::set_test_config_path_override(Some(tmp.path().join("config/repo.json")));
            central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
            fs::create_dir_all(central_repo::skills_dir()).unwrap();
            let store = SkillStore::new(&central_repo::db_path()).unwrap();
            store.set_setting("sync_mode", "copy").unwrap();
            Self {
                store,
                tmp,
                _guard: guard,
            }
        }

        fn add_skill(&self, id: &str) {
            let dir = central_repo::skills_dir().join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("---\nname: {id}\n---\n")).unwrap();
            let hash = crate::core::content_hash::hash_directory(&dir).ok();
            self.store
                .insert_skill(&SkillRecord {
                    id: id.into(),
                    name: id.into(),
                    description: Some(format!("Skill {id}")),
                    source_type: "local".into(),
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
                    status: "ok".into(),
                    update_status: "local_only".into(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        }

        fn add_preset(&self, id: &str, name: &str, skills: &[&str]) {
            self.store
                .insert_scenario(&ScenarioRecord {
                    id: id.into(),
                    name: name.into(),
                    description: None,
                    icon: None,
                    sort_order: 0,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            for s in skills {
                self.store.add_skill_to_scenario(id, s).unwrap();
            }
        }

        fn register_target(&self, key: &str) -> (DeploymentTargetRecord, std::path::PathBuf) {
            let dir = self.tmp.path().join("targets").join(key);
            fs::create_dir_all(&dir).unwrap();
            let mut customs: Vec<crate::core::tool_adapters::CustomToolDef> = self
                .store
                .get_setting("custom_tools")
                .unwrap()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            customs.push(crate::core::tool_adapters::CustomToolDef {
                key: key.into(),
                display_name: key.into(),
                skills_dir: dir.to_string_lossy().to_string(),
                project_relative_skills_dir: None,
                category: Default::default(),
                icon: None,
            });
            self.store
                .set_setting("custom_tools", &serde_json::to_string(&customs).unwrap())
                .unwrap();
            let rec = DeploymentTargetRecord {
                id: target_registry::global_target_id(key),
                kind: TargetKind::GlobalAgent,
                agent_key: key.into(),
                instance_key: None,
                project_id: None,
                display_name: key.into(),
                skills_dir: dir.to_string_lossy().to_string(),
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
            self.store.upsert_deployment_target(&rec).unwrap();
            (rec, dir)
        }
    }

    #[test]
    fn ipc_bindings_bind_reconcile_exclude_preview_unbind_and_suggest_round_trip() {
        let fx = IpcBindingsFixture::new();
        for sid in ["s-1", "s-2", "s-3", "s-4", "s-5"] {
            fx.add_skill(sid);
        }
        fx.add_preset("p-base", "Base", &["s-1", "s-2", "s-3", "s-4", "s-5"]);
        let (target, dir) = fx.register_target("ipc_agent");

        // Bind with reconcile_now = true deploys all 5 skills immediately.
        let bound = bind_preset_to_target_blocking(&fx.store, &target.id, "p-base", true).unwrap();
        assert_eq!(bound.binding.preset_id, "p-base");
        let rec = bound.reconcile.expect("reconcile_now result");
        assert!(rec.ok && rec.deployed.len() == 5);
        for sid in ["s-1", "s-2", "s-3", "s-4", "s-5"] {
            assert!(dir.join(sid).join("SKILL.md").is_file());
        }

        // Exclude s-5 with reconcile_now = true removes only s-5 and records exclusion.
        let excl = set_target_skill_exclusion_blocking(
            &fx.store,
            &target.id,
            "s-5",
            true,
            Some("not needed"),
            true,
        )
        .unwrap();
        assert!(excl.excluded);
        assert!(!dir.join("s-5").exists());
        assert!(dir.join("s-1/SKILL.md").is_file());
        let excl_rows =
            list_target_skill_exclusions_blocking(&fx.store, Some(&target.id), Some("s-5"))
                .unwrap();
        assert_eq!(excl_rows.len(), 1);
        assert_eq!(excl_rows[0].reason.as_deref(), Some("not needed"));

        // Preview without surface impact works cleanly and reports in-sync state.
        let preview =
            preview_target_preset_reconcile_blocking(&fx.store, &target.id, false, false).unwrap();
        assert_eq!(preview.target_status, "ready");
        assert!(preview.planned_additions.is_empty());
        assert!(preview.planned_removals.is_empty());

        // Unbind with keep_deployed = true leaves 4/5 (80%) on disk, then
        // suggest_bindings recovers `p-base` minus `s-5`!
        let unbind =
            unbind_preset_from_target_blocking(&fx.store, &target.id, "p-base", true, false, false)
                .unwrap();
        assert!(unbind.ok && !unbind.binding_retained);
        assert!(dir.join("s-1/SKILL.md").is_file());

        // Clear manual exclusion and run suggest + apply.
        set_target_skill_exclusion_blocking(&fx.store, &target.id, "s-5", false, None, false)
            .unwrap();
        let suggested =
            suggest_target_preset_bindings_blocking(&fx.store, Some(&target.id), true).unwrap();
        assert_eq!(suggested.suggestions.len(), 1);
        assert_eq!(suggested.suggestions[0].preset_id, "p-base");
        assert_eq!(suggested.suggestions[0].suggested_exclusions, vec!["s-5"]);
        assert!(suggested.applied_bindings >= 1);
        assert_eq!(suggested.applied_exclusions, 1);
        assert_eq!(
            list_target_preset_bindings_blocking(&fx.store, Some(&target.id), None)
                .unwrap()
                .len(),
            1
        );
    }
}
