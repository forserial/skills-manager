//! Tauri IPC commands for device-local preset-to-target bindings, per-target
//! skill exclusions, live drift inspection, Effective Load impact preview,
//! safe additive reconciliation, and opt-in binding suggestions (`B-5`).

use serde::Serialize;
use std::sync::Arc;
use tauri::State;

use crate::core::{
    error::AppError,
    preset_bindings::{
        self, ApplyTargetBindingSuggestionsResponse, SelectedTargetBindingSuggestionInput,
        SuggestedTargetPresetBinding, TargetPresetBindingRecord, TargetPresetDriftReport,
        TargetPresetExclusionRecord, TargetReconcileImpactPreview, TargetReconcileOptions,
        TargetReconcileResult, UnbindPresetResult,
    },
    skill_identity,
    skill_store::SkillStore,
    target_registry::hermes_profiles,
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
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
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
        })
    })
}

pub(crate) fn unbind_preset_from_target_blocking(
    store: &SkillStore,
    target_id: &str,
    preset_id: &str,
    keep_deployed: Option<bool>,
    allow_discard_copy_edits: bool,
    dry_run: bool,
) -> Result<UnbindPresetResult, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            // Match CLI smart-unbind default (`false`: undeploy exclusive skills while
            // preserving shared skills unless `keep_deployed: Some(true)` is requested,
            // `CODEX-W9-W2-12`).
            preset_bindings::unbind_preset_from_target(
                store,
                target_id,
                preset_id,
                keep_deployed.unwrap_or(false),
                allow_discard_copy_edits,
                dry_run,
            )
        })
    })
}

pub(crate) fn set_target_skill_exclusion_blocking(
    store: &SkillStore,
    target_id: &str,
    skill_id: &str,
    excluded: bool,
    reason: Option<&str>,
    reconcile_now: bool,
) -> Result<SetTargetSkillExclusionResponse, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            preset_bindings::set_target_skill_exclusion(
                store, target_id, skill_id, excluded, reason,
            )?;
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
        })
    })
}

pub(crate) fn preview_target_preset_reconcile_blocking(
    store: &SkillStore,
    target_id: &str,
    prune_extras: bool,
    include_surface_impact: bool,
) -> Result<TargetReconcileImpactPreview, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            preset_bindings::preview_target_reconcile_impact_with_options(
                store,
                target_id,
                prune_extras,
                include_surface_impact,
            )
        })
    })
}

pub(crate) fn suggest_target_preset_bindings_blocking(
    store: &SkillStore,
    target_id: Option<&str>,
    apply: bool,
) -> Result<SuggestTargetBindingsResponse, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if apply {
            let applied =
                preset_bindings::apply_suggested_target_preset_bindings(store, target_id)?;
            return Ok(SuggestTargetBindingsResponse {
                suggestions: applied.suggestions,
                applied_bindings: applied.applied_bindings,
                applied_exclusions: applied.applied_exclusions,
            });
        }
        let suggestions = preset_bindings::suggest_target_preset_bindings(store, target_id)?;
        Ok(SuggestTargetBindingsResponse {
            suggestions,
            applied_bindings: 0,
            applied_exclusions: 0,
        })
    })
}

pub(crate) fn apply_selected_target_binding_suggestions_blocking(
    store: &SkillStore,
    selections: &[SelectedTargetBindingSuggestionInput],
) -> Result<ApplyTargetBindingSuggestionsResponse, AppError> {
    preset_bindings::apply_selected_target_binding_suggestions(store, selections)
}

pub(crate) fn get_all_target_preset_drifts_blocking(
    store: &SkillStore,
    target_ids: Option<&[String]>,
) -> Result<Vec<TargetPresetDriftReport>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| match target_ids {
        Some(ids) => preset_bindings::evaluate_target_preset_drifts_for_targets(store, ids),
        None => preset_bindings::evaluate_all_target_preset_drifts(store),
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
            keep_deployed,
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
    target_ids: Option<Vec<String>>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<TargetPresetDriftReport>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        get_all_target_preset_drifts_blocking(&store, target_ids.as_deref())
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

#[tauri::command]
pub async fn apply_selected_target_binding_suggestions(
    app: tauri::AppHandle,
    selections: Vec<SelectedTargetBindingSuggestionInput>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ApplyTargetBindingSuggestionsResponse, AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        apply_selected_target_binding_suggestions_blocking(&store, &selections)
    })
    .await?;
    if let Ok(ref summary) = result {
        if summary.applied_bindings > 0 || summary.applied_exclusions > 0 {
            refresh_tray_menu_best_effort(&app);
        }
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

        // Unbind with keep_deployed = Some(true) leaves 4/5 (80%) on disk, then
        // suggest_bindings recovers `p-base` minus `s-5`!
        let unbind = unbind_preset_from_target_blocking(
            &fx.store,
            &target.id,
            "p-base",
            Some(true),
            false,
            false,
        )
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

    #[test]
    fn w2_r1_codex2_apply_suggested_bindings_is_atomic_on_exclusion_failure_and_retry_converges() {
        let fx = IpcBindingsFixture::new();
        for sid in ["s-1", "s-2", "s-3", "s-4", "s-5"] {
            fx.add_skill(sid);
        }
        fx.add_preset("p-base", "Base", &["s-1", "s-2", "s-3", "s-4", "s-5"]);
        let (target, _) = fx.register_target("ipc_atomic_agent");

        // Deploy 4/5 skills so suggestion will propose binding `p-base` + excluding `s-5`.
        for sid in ["s-1", "s-2", "s-3", "s-4"] {
            crate::core::target_deploy::deploy_skill_to_target(
                &fx.store,
                sid,
                &target.id,
                crate::core::target_deploy::TargetDeployOptions::default(),
            )
            .unwrap();
        }

        // Inject a real SQLite failure on exclusion insert: the transaction
        // MUST roll back the binding so no half-applied policy window exists!
        fx.store
            .in_write_transaction(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_excl_insert
                     BEFORE INSERT ON target_preset_exclusions
                     BEGIN
                         SELECT RAISE(ABORT, 'simulated exclusion failure');
                     END;",
                )
            })
            .unwrap();

        let err = suggest_target_preset_bindings_blocking(&fx.store, Some(&target.id), true)
            .unwrap_err();
        assert!(
            err.message.contains("simulated exclusion failure"),
            "unexpected error: {err}"
        );
        assert!(
            list_target_preset_bindings_blocking(&fx.store, Some(&target.id), None)
                .unwrap()
                .is_empty(),
            "failed exclusion must roll back the suggested binding cleanly"
        );
        assert!(
            list_target_skill_exclusions_blocking(&fx.store, Some(&target.id), None)
                .unwrap()
                .is_empty()
        );

        // Clear the fault and retry: converges cleanly to 1 binding + 1 exclusion!
        fx.store
            .in_write_transaction(|conn| conn.execute_batch("DROP TRIGGER fail_excl_insert;"))
            .unwrap();
        let retried =
            suggest_target_preset_bindings_blocking(&fx.store, Some(&target.id), true).unwrap();
        assert_eq!(retried.applied_bindings, 1);
        assert_eq!(retried.applied_exclusions, 1);
        assert_eq!(
            list_target_preset_bindings_blocking(&fx.store, Some(&target.id), None)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            list_target_skill_exclusions_blocking(&fx.store, Some(&target.id), Some("s-5"))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn w2_r1_preview_reconcile_matches_with_and_without_surface_impact_on_blocked_and_db_only_removals() {
        let fx = IpcBindingsFixture::new();
        for sid in ["s-missing", "s-blocked-dis", "s-blocked-for", "s-excl-phys", "s-excl-dbonly"] {
            fx.add_skill(sid);
        }
        fx.add_preset(
            "p-mix",
            "Mix",
            &[
                "s-missing",
                "s-blocked-dis",
                "s-blocked-for",
                "s-excl-phys",
                "s-excl-dbonly",
            ],
        );
        let (target, dir) = fx.register_target("ipc_preview_agent");

        // Deploy the two excluded skills, then remove `s-excl-dbonly` on disk so
        // its dry-run undeploy is a DB-only release (`removed_from_disk == false`).
        for sid in ["s-excl-phys", "s-excl-dbonly"] {
            crate::core::target_deploy::deploy_skill_to_target(
                &fx.store,
                sid,
                &target.id,
                crate::core::target_deploy::TargetDeployOptions::default(),
            )
            .unwrap();
        }
        fs::remove_dir_all(dir.join("s-excl-dbonly")).unwrap();

        // Seed a disabled deployment row and a foreign_replaced deployment row.
        let now = chrono::Utc::now().timestamp_millis();
        fx.store
            .in_write_transaction(|conn| {
                conn.execute(
                    "INSERT INTO deployments (id, skill_id, target_id, relative_path, target_path, mode, status, enabled, synced_at)
                     VALUES (?1, 's-blocked-dis', ?2, 's-blocked-dis', ?3, 'copy', 'ok', 0, ?4)",
                    rusqlite::params![
                        "dep-dis",
                        target.id,
                        dir.join("s-blocked-dis").to_string_lossy().to_string(),
                        now
                    ],
                )?;
                conn.execute(
                    "INSERT INTO deployments (id, skill_id, target_id, relative_path, target_path, mode, status, enabled, synced_at)
                     VALUES (?1, 's-blocked-for', ?2, 's-blocked-for', ?3, 'copy', 'foreign_replaced', 1, ?4)",
                    rusqlite::params![
                        "dep-for",
                        target.id,
                        dir.join("s-blocked-for").to_string_lossy().to_string(),
                        now
                    ],
                )?;
                Ok(())
            })
            .unwrap();

        bind_preset_to_target_blocking(&fx.store, &target.id, "p-mix", false).unwrap();
        set_target_skill_exclusion_blocking(&fx.store, &target.id, "s-excl-phys", true, None, false)
            .unwrap();
        set_target_skill_exclusion_blocking(
            &fx.store,
            &target.id,
            "s-excl-dbonly",
            true,
            None,
            false,
        )
        .unwrap();

        let light =
            preview_target_preset_reconcile_blocking(&fx.store, &target.id, false, false).unwrap();
        let full =
            preview_target_preset_reconcile_blocking(&fx.store, &target.id, false, true).unwrap();

        assert_eq!(light.target_status, full.target_status);
        assert_eq!(light.planned_additions, full.planned_additions);
        assert_eq!(light.planned_removals, full.planned_removals);
        assert_eq!(light.planned_removal_paths, full.planned_removal_paths);
        assert_eq!(light.blocked_additions.len(), full.blocked_additions.len());
        assert_eq!(light.blocked_removals.len(), full.blocked_removals.len());
        assert_eq!(light.identity_warnings, full.identity_warnings);
        // Only the physical removal path is reported; DB-only release is excluded;
        // blocked_disabled & blocked_foreign are NOT misclassified into blocked_removals!
        assert_eq!(light.planned_removal_paths.len(), 1);
        assert!(light.planned_removal_paths[0].contains("s-excl-phys"));
        assert!(light.blocked_removals.is_empty());
        assert!(light.surface_impacts.is_empty());
    }

    #[test]
    fn w2_r1_codex12_ipc_unbind_defaults_to_smart_unbind_false_and_preserves_shared() {
        let fx = IpcBindingsFixture::new();
        fx.add_skill("s-only-p1");
        fx.add_skill("s-shared");
        fx.add_preset("p1", "P1", &["s-only-p1", "s-shared"]);
        fx.add_preset("p2", "P2", &["s-shared"]);
        let (target, dir) = fx.register_target("ipc_unbind_default_agent");

        bind_preset_to_target_blocking(&fx.store, &target.id, "p1", false).unwrap();
        bind_preset_to_target_blocking(&fx.store, &target.id, "p2", true).unwrap();
        assert!(dir.join("s-only-p1/SKILL.md").is_file());
        assert!(dir.join("s-shared/SKILL.md").is_file());

        // Omitted `keep_deployed` (`None`) defaults to smart unbind (`false`):
        // undeploys exclusive `s-only-p1`, preserves shared `s-shared`!
        let smart = unbind_preset_from_target_blocking(
            &fx.store,
            &target.id,
            "p1",
            None,
            false,
            false,
        )
        .unwrap();
        assert!(smart.ok && !smart.keep_deployed);
        assert!(!dir.join("s-only-p1").exists());
        assert!(dir.join("s-shared/SKILL.md").is_file());
        assert_eq!(smart.preserved_shared_skill_ids, vec!["s-shared"]);

        // Re-bind & reconcile, then explicit `Some(true)` keeps `s-only-p1` on disk.
        bind_preset_to_target_blocking(&fx.store, &target.id, "p1", true).unwrap();
        assert!(dir.join("s-only-p1/SKILL.md").is_file());
        let kept = unbind_preset_from_target_blocking(
            &fx.store,
            &target.id,
            "p1",
            Some(true),
            false,
            false,
        )
        .unwrap();
        assert!(kept.ok && kept.keep_deployed);
        assert!(dir.join("s-only-p1/SKILL.md").is_file());
    }

    #[test]
    fn w3_r1_codex4_apply_selected_suggestions_is_atomic_per_target_and_continues_remaining_targets() {
        let fx = IpcBindingsFixture::new();
        for sid in ["s-1", "s-2", "s-3"] {
            fx.add_skill(sid);
        }
        fx.add_preset("p-base", "Base", &["s-1", "s-2", "s-3"]);
        let (target_a, _) = fx.register_target("sel_atomic_a");
        let (target_b, _) = fx.register_target("sel_atomic_b");
        let (target_c, _) = fx.register_target("sel_atomic_c");

        // Trigger fails exclusion insert specifically on target_c after binding insert succeeds.
        fx.store
            .in_write_transaction(|conn| {
                conn.execute_batch(&format!(
                    "CREATE TRIGGER fail_excl_target_c
                     BEFORE INSERT ON target_preset_exclusions
                     WHEN NEW.target_id = '{}'
                     BEGIN
                         SELECT RAISE(ABORT, 'simulated target_c exclusion abort');
                     END;",
                    target_c.id
                ))
            })
            .unwrap();

        let res = apply_selected_target_binding_suggestions_blocking(
            &fx.store,
            &[
                // Target A fails validation because `s-missing` does not exist: binding must roll back!
                SelectedTargetBindingSuggestionInput {
                    target_id: target_a.id.clone(),
                    preset_id: "p-base".into(),
                    excluded_skill_ids: vec!["s-missing".into()],
                },
                // Target B is completely valid: commits cleanly even though A and C fail!
                SelectedTargetBindingSuggestionInput {
                    target_id: target_b.id.clone(),
                    preset_id: "p-base".into(),
                    excluded_skill_ids: vec!["s-3".into()],
                },
                // Target C fails on SQLite exclusion trigger: binding must roll back!
                SelectedTargetBindingSuggestionInput {
                    target_id: target_c.id.clone(),
                    preset_id: "p-base".into(),
                    excluded_skill_ids: vec!["s-2".into()],
                },
            ],
        )
        .unwrap();

        assert!(!res.ok);
        assert_eq!(res.applied_targets, 1);
        assert_eq!(res.failed_targets, 2);
        assert_eq!(res.applied_bindings, 1);
        assert_eq!(res.applied_exclusions, 1);
        assert_eq!(res.results.len(), 3);

        assert_eq!(res.results[0].target_id, target_a.id);
        assert!(!res.results[0].ok);
        assert!(res.results[0].applied_preset_ids.is_empty());
        assert!(res.results[0].error.as_deref().unwrap_or("").contains("s-missing"));

        assert_eq!(res.results[1].target_id, target_b.id);
        assert!(res.results[1].ok);
        assert_eq!(res.results[1].applied_preset_ids, vec!["p-base"]);
        assert_eq!(res.results[1].applied_excluded_skill_ids, vec!["s-3"]);

        assert_eq!(res.results[2].target_id, target_c.id);
        assert!(!res.results[2].ok);
        assert!(res.results[2].applied_preset_ids.is_empty());
        assert!(res.results[2]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("simulated target_c exclusion abort"));

        // Verify SQLite state: ZERO bindings or exclusions persisted on A or C; B has both.
        assert!(list_target_preset_bindings_blocking(&fx.store, Some(&target_a.id), None)
            .unwrap()
            .is_empty());
        assert!(list_target_skill_exclusions_blocking(&fx.store, Some(&target_a.id), None)
            .unwrap()
            .is_empty());
        assert!(list_target_preset_bindings_blocking(&fx.store, Some(&target_c.id), None)
            .unwrap()
            .is_empty());
        assert!(list_target_skill_exclusions_blocking(&fx.store, Some(&target_c.id), None)
            .unwrap()
            .is_empty());

        assert_eq!(
            list_target_preset_bindings_blocking(&fx.store, Some(&target_b.id), None)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            list_target_skill_exclusions_blocking(&fx.store, Some(&target_b.id), Some("s-3"))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn w3_post_r2_item_f_get_all_drifts_with_target_ids_evaluates_bound_and_unbound_targets_in_one_batch(
    ) {
        let fx = IpcBindingsFixture::new();
        fx.add_skill("s-1");
        fx.add_skill("s-extra");
        fx.add_preset("p-base", "Base", &["s-1"]);

        let (bound_target, _) = fx.register_target("batch_bound");
        let (unbound_target, _) = fx.register_target("batch_unbound");

        bind_preset_to_target_blocking(&fx.store, &bound_target.id, "p-base", false).unwrap();

        // Deploy an ad-hoc skill on the unbound target so drift inspection has
        // real inventory to report even with zero bound presets.
        crate::core::target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-extra",
            &unbound_target.id,
            crate::core::target_deploy::TargetDeployOptions::default(),
        )
        .unwrap();

        // Default `None` returns only bound targets.
        let default_reports = get_all_target_preset_drifts_blocking(&fx.store, None).unwrap();
        assert_eq!(default_reports.len(), 1);
        assert_eq!(default_reports[0].target_id, bound_target.id);

        // Explicit `Some(&[...])` evaluates BOTH bound and unbound targets in one
        // shared graph snapshot and preserves real ad-hoc inventory.
        crate::core::preset_composition::reset_test_graph_load_count();
        let requested = vec![bound_target.id.clone(), unbound_target.id.clone()];
        let batched =
            get_all_target_preset_drifts_blocking(&fx.store, Some(&requested)).unwrap();
        assert_eq!(batched.len(), 2);
        assert_eq!(batched[0].target_id, bound_target.id);
        assert_eq!(batched[0].bound_presets.len(), 1);
        assert_eq!(batched[1].target_id, unbound_target.id);
        assert!(batched[1].bound_presets.is_empty());
        assert_eq!(batched[1].ad_hoc_extra_count, 1);
        assert_eq!(
            crate::core::preset_composition::test_graph_load_count(),
            1,
            "batched drift query must load PresetGraphSnapshot once across bound and unbound targets"
        );
    }

    #[test]
    fn tauri_preset_bindings_preview_and_drift_invoke_wsl_probe_at_most_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fx = IpcBindingsFixture::new();
        for sid in ["s-1", "s-2", "s-3"] {
            fx.add_skill(sid);
        }
        fx.add_preset("p-ipc", "IPC Preset", &["s-1", "s-2", "s-3"]);
        let (local_target, _) = fx.register_target("ipc_local");

        let wsl_a = DeploymentTargetRecord {
            id: "instance:hermes:wsl:freehand".into(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".into(),
            instance_key: Some("wsl:freehand".into()),
            project_id: None,
            display_name: "Hermes WSL A".into(),
            skills_dir: r"\\wsl.localhost\freehand\home\u\.hermes\skills".into(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".into()),
            auto_link_identical: false,
            discovery_source: "wsl_manual".into(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let wsl_b = DeploymentTargetRecord {
            id: "instance:hermes:wsl:ubuntu".into(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".into(),
            instance_key: Some("wsl:ubuntu".into()),
            project_id: None,
            display_name: "Hermes WSL B".into(),
            skills_dir: r"\\wsl.localhost\ubuntu\home\u\.hermes\skills".into(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".into()),
            auto_link_identical: false,
            discovery_source: "wsl_manual".into(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        fx.store.upsert_deployment_target(&wsl_a).unwrap();
        fx.store.upsert_deployment_target(&wsl_b).unwrap();

        bind_preset_to_target_blocking(&fx.store, &local_target.id, "p-ipc", false).unwrap();
        bind_preset_to_target_blocking(&fx.store, &wsl_a.id, "p-ipc", false).unwrap();
        bind_preset_to_target_blocking(&fx.store, &wsl_b.id, "p-ipc", false).unwrap();

        for sid in ["s-1", "s-2"] {
            crate::core::target_deploy::deploy_skill_to_target(
                &fx.store,
                sid,
                &local_target.id,
                crate::core::target_deploy::TargetDeployOptions::default(),
            )
            .unwrap();
            set_target_skill_exclusion_blocking(
                &fx.store,
                &local_target.id,
                sid,
                true,
                Some("exclude"),
                false,
            )
            .unwrap();
        }
        for idx in 0..4 {
            let sid = format!("wsl-ipc-{idx}");
            fx.add_skill(&sid);
            fx.store
                .upsert_deployment(&target_registry::DeploymentRecord {
                    id: format!("dep-ipc-wsl-{idx}"),
                    skill_id: sid.clone(),
                    target_id: wsl_a.id.clone(),
                    relative_path: sid.clone(),
                    target_path: format!(
                        r"\\wsl.localhost\freehand\home\u\.hermes\skills\{sid}"
                    ),
                    mode: "copy".into(),
                    enabled: true,
                    status: "ok".into(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();
        }

        let probe_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&probe_calls);
        let _runner = hermes_profiles::scoped_test_wsl_probe_runner(Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            hermes_profiles::WslRunningProbeResult::Confirmed(Vec::new())
        }));

        let drifts = get_all_target_preset_drifts_blocking(&fx.store, None).unwrap();
        assert_eq!(drifts.len(), 3);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "get_all_target_preset_drifts_blocking must invoke WSL probe once across both WSL targets"
        );

        let preview =
            preview_target_preset_reconcile_blocking(&fx.store, &local_target.id, false, true)
                .unwrap();
        assert_eq!(preview.planned_removals.len(), 2);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            2,
            "preview_target_preset_reconcile_blocking must invoke WSL probe once"
        );
    }
}
