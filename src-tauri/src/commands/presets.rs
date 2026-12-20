use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;
use tauri::State;

use crate::core::{
    error::AppError,
    preset_bindings,
    preset_composition::{
        self, ExtractCorePresetOptions, ExtractCorePresetResult, PresetDeleteImpact,
        PresetGraphSnapshot, PresetProvenanceSkill, PresetSummaryRef,
    },
    scenario_service::{self, BatchApplyMode},
    skill_store::{ScenarioRecord, SkillStore},
    sync_metadata::{self, PresetEdit},
    timing::should_log_first_or_slow,
    tool_adapters,
};

fn refresh_tray_menu_best_effort(app: &tauri::AppHandle) {
    if let Err(err) = crate::refresh_tray_menu(app) {
        log::warn!("Failed to refresh tray menu after preset mutation: {err}");
    }
}

/// Sync a skill's files to all enabled tool adapter directories for the given preset.
/// Only performs sync if the preset is the currently active one.
pub(crate) fn sync_skill_to_active_preset(
    store: &SkillStore,
    scenario_id: &str,
    skill_id: &str,
) -> Result<(), AppError> {
    scenario_service::sync_skill_to_active_scenario(store, scenario_id, skill_id)
}

#[derive(Debug, Clone, Serialize)]
pub struct PresetDto {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub sort_order: i32,
    /// Preserved for backwards compatibility (equals `direct_skill_count`).
    pub skill_count: i64,
    pub direct_skill_count: usize,
    pub effective_skill_count: usize,
    pub included_preset_ids: Vec<String>,
    pub included_by_preset_ids: Vec<String>,
    pub bound_target_count: usize,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PresetBoundTargetDriftSummary {
    pub target_id: String,
    pub target_display_name: String,
    pub target_kind: String,
    pub reachability: String,
    pub in_sync_count: usize,
    pub missing_count: usize,
    pub excluded_present_count: usize,
    pub blocked_count: usize,
    pub ad_hoc_extra_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PresetCompositionDetailDto {
    pub preset_id: String,
    pub preset_name: String,
    pub direct_skill_ids: Vec<String>,
    pub effective_skill_ids: Vec<String>,
    pub inherited_skills: Vec<PresetProvenanceSkill>,
    /// `skill_id ->` all owning preset IDs (direct + included descendant owners)
    /// that supply the skill in this preset's composition graph.
    pub supplying_preset_ids_by_skill: BTreeMap<String, Vec<String>>,
    pub included_presets: Vec<PresetSummaryRef>,
    pub included_by_presets: Vec<PresetSummaryRef>,
    pub bound_targets: Vec<PresetBoundTargetDriftSummary>,
}

static GET_PRESETS_FIRST_CALL: AtomicBool = AtomicBool::new(true);

fn preset_dto_from_snapshot(
    scenario: ScenarioRecord,
    graph: &PresetGraphSnapshot,
    bound_target_counts: &HashMap<String, usize>,
) -> PresetDto {
    let direct_skill_count = graph
        .direct_skills
        .get(&scenario.id)
        .map(Vec::len)
        .unwrap_or(0);
    let resolved = graph.resolve_single(&scenario.id).ok();
    let effective_skill_count = resolved
        .as_ref()
        .map(|r| r.effective_skill_ids.len())
        .unwrap_or(direct_skill_count);
    let included_preset_ids = resolved
        .as_ref()
        .map(|r| r.included_preset_ids.clone())
        .unwrap_or_default();
    let included_by_preset_ids = resolved
        .as_ref()
        .map(|r| r.included_by_preset_ids.clone())
        .unwrap_or_default();
    let bound_target_count = bound_target_counts.get(&scenario.id).copied().unwrap_or(0);
    PresetDto {
        id: scenario.id,
        name: scenario.name,
        description: scenario.description,
        icon: scenario.icon,
        sort_order: scenario.sort_order,
        skill_count: direct_skill_count as i64,
        direct_skill_count,
        effective_skill_count,
        included_preset_ids,
        included_by_preset_ids,
        bound_target_count,
        created_at: scenario.created_at,
        updated_at: scenario.updated_at,
    }
}

fn preset_dto(store: &SkillStore, scenario: ScenarioRecord) -> PresetDto {
    if let Ok(graph) = PresetGraphSnapshot::load(store) {
        let bound_target_count = preset_bindings::list_target_preset_bindings(
            store,
            None,
            Some(&scenario.id),
        )
        .map(|rows| rows.len())
        .unwrap_or(0);
        let mut counts = HashMap::new();
        counts.insert(scenario.id.clone(), bound_target_count);
        return preset_dto_from_snapshot(scenario, &graph, &counts);
    }
    let skill_count = store.count_skills_for_scenario(&scenario.id).unwrap_or(0);
    PresetDto {
        id: scenario.id,
        name: scenario.name,
        description: scenario.description,
        icon: scenario.icon,
        sort_order: scenario.sort_order,
        skill_count,
        direct_skill_count: skill_count.max(0) as usize,
        effective_skill_count: skill_count.max(0) as usize,
        included_preset_ids: Vec::new(),
        included_by_preset_ids: Vec::new(),
        bound_target_count: 0,
        created_at: scenario.created_at,
        updated_at: scenario.updated_at,
    }
}

pub(crate) fn list_presets_blocking(store: &SkillStore) -> Result<Vec<PresetDto>, AppError> {
    let items = preset_composition::load_preset_list_snapshot(store)?;
    Ok(items
        .into_iter()
        .map(|item| PresetDto {
            id: item.scenario.id,
            name: item.scenario.name,
            description: item.scenario.description,
            icon: item.scenario.icon,
            sort_order: item.scenario.sort_order,
            skill_count: item.direct_skill_count as i64,
            direct_skill_count: item.direct_skill_count,
            effective_skill_count: item.effective_skill_count,
            included_preset_ids: item.included_preset_ids,
            included_by_preset_ids: item.included_by_preset_ids,
            bound_target_count: item.bound_target_count,
            created_at: item.scenario.created_at,
            updated_at: item.scenario.updated_at,
        })
        .collect())
}

#[tauri::command]
pub async fn get_presets(store: State<'_, Arc<SkillStore>>) -> Result<Vec<PresetDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let start = Instant::now();
        let result = list_presets_blocking(&store)?;
        let count = result.len();
        let elapsed_ms = start.elapsed().as_millis();
        if should_log_first_or_slow(&GET_PRESETS_FIRST_CALL, elapsed_ms, 100) {
            log::info!("get_presets: {count} presets in {elapsed_ms} ms");
        }
        Ok(result)
    })
    .await?
}

#[tauri::command]
pub async fn get_active_preset(
    store: State<'_, Arc<SkillStore>>,
) -> Result<Option<PresetDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let active_id = store.get_active_scenario_id().map_err(AppError::db)?;

        if let Some(id) = active_id {
            let scenarios = store.get_all_scenarios().map_err(AppError::db)?;
            if let Some(s) = scenarios.into_iter().find(|s| s.id == id) {
                return Ok(Some(preset_dto(&store, s)));
            }
        }
        Ok(None)
    })
    .await?
}

#[tauri::command]
pub async fn create_preset(
    app: tauri::AppHandle,
    name: String,
    description: Option<String>,
    icon: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<PresetDto, AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        create_preset_blocking(&store, &name, description.as_deref(), icon.as_deref())
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

/// All the `create_preset` command does besides refreshing the tray. Tests
/// call this rather than [`create_preset_internal`], so a command that starts
/// activating a preset or changing deployments again fails them (sm-1me).
fn create_preset_blocking(
    store: &SkillStore,
    name: &str,
    description: Option<&str>,
    icon: Option<&str>,
) -> Result<PresetDto, AppError> {
    create_preset_internal(store, name, description, icon)
        .map(|scenario| preset_dto(store, scenario))
}

pub fn create_preset_internal(
    store: &SkillStore,
    name: &str,
    description: Option<&str>,
    icon: Option<&str>,
) -> Result<ScenarioRecord, AppError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::invalid_input("Preset name cannot be empty"));
    }

    let now = chrono::Utc::now().timestamp_millis();
    let id = uuid::Uuid::new_v4().to_string();
    let record = ScenarioRecord {
        id: id.clone(),
        name: name.to_string(),
        description: description
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        icon: icon
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        sort_order: 999,
        created_at: now,
        updated_at: now,
    };

    sync_metadata::with_repo_lock("create preset", || {
        store.insert_scenario(&record)?;
        sync_metadata::write_preset_edit_unlocked(store, PresetEdit::Preset(&record.id))
    })
    .map_err(AppError::db)?;
    Ok(record)
}

#[tauri::command]
pub async fn update_preset(
    app: tauri::AppHandle,
    id: String,
    name: String,
    description: Option<String>,
    icon: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        update_preset_internal(&store, &id, &name, description.as_deref(), icon.as_deref())
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

pub fn update_preset_internal(
    store: &SkillStore,
    id: &str,
    name: &str,
    description: Option<&str>,
    icon: Option<&str>,
) -> Result<(), AppError> {
    scenario_service::ensure_scenario_exists(store, id)?;
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::invalid_input("Preset name cannot be empty"));
    }
    let description = description.map(str::trim).filter(|value| !value.is_empty());
    let icon = icon.map(str::trim).filter(|value| !value.is_empty());
    sync_metadata::with_repo_lock("update preset", || {
        store.update_scenario(id, name, description, icon)?;
        sync_metadata::write_preset_edit_unlocked(store, PresetEdit::Preset(id))
    })
    .map_err(AppError::db)
}

#[tauri::command]
pub async fn delete_preset(
    app: tauri::AppHandle,
    id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let result =
        tauri::async_runtime::spawn_blocking(move || delete_preset_blocking(&store, &id)).await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

/// All the `delete_preset` command does besides refreshing the tray; tested
/// for the same reason as [`create_preset_blocking`].
fn delete_preset_blocking(store: &SkillStore, id: &str) -> Result<(), AppError> {
    delete_preset_internal(store, id)
}

pub fn delete_preset_internal(store: &SkillStore, id: &str) -> Result<(), AppError> {
    scenario_service::ensure_scenario_exists(store, id)?;
    // The active mark's foreign key clears it along with the preset's row, and
    // only while it still names this preset. Deciding that from a read made
    // before the lock cleared the mark of a preset another client applied
    // meanwhile (sm-n9q).
    sync_metadata::with_repo_lock("delete preset", || {
        store.delete_scenario(id)?;
        sync_metadata::write_preset_edit_unlocked(store, PresetEdit::Deleted(id))
    })
    .map_err(AppError::db)
}

/// Apply a preset to the default targets (all enabled agent globals).
///
/// This is the explicit user-initiated action introduced in v1.16. It performs
/// the same disk-writing work as the legacy [`switch_preset`] command but is
/// only invoked when the user clicks "Apply to Default" — sidebar/command-palette
/// preset clicks no longer call this.
#[tauri::command]
pub async fn apply_preset_to_default(
    app: tauri::AppHandle,
    id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    apply_preset_to_default_impl(app, id, store.inner().clone()).await
}

/// Legacy command kept for the CLI and backward compatibility. New callers
/// should use [`apply_preset_to_default`] (or [`apply_preset_to_coding_agents`]
/// for the workspace-scoped variant the tray now uses).
#[tauri::command]
pub async fn switch_preset(
    app: tauri::AppHandle,
    id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    apply_preset_to_default_impl(app, id, store.inner().clone()).await
}

async fn apply_preset_to_default_impl(
    app: tauri::AppHandle,
    id: String,
    store: Arc<SkillStore>,
) -> Result<(), AppError> {
    let result = tauri::async_runtime::spawn_blocking(move || {
        scenario_service::apply_scenario_to_default(&store, &id)
    })
    .await?;
    // Refresh even on failure. `apply_scenario_to_default` commits the active
    // preset before syncing, and syncing now reports ownership refusals as an
    // error (#363) — so an error here still means the preset switched and most
    // skills deployed. Gating the refresh on success would leave the tray
    // showing the old preset while the app is on the new one. Failures that
    // happen before the switch make this a harmless no-op refresh.
    refresh_tray_menu_best_effort(&app);
    result.and_then(scenario_service::refusals_to_error)
}

#[tauri::command]
pub async fn add_skill_to_preset(
    app: tauri::AppHandle,
    skill_id: String,
    preset_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        set_preset_skills_internal(&store, &preset_id, &[skill_id], true)?;
        // Membership-only edit. We intentionally do NOT sync to disk here,
        // even when this preset happens to be the legacy `active_scenario_id`,
        // because in the post-v1.16 model presets are curation labels, not
        // implicit deployment switches. Users apply presets explicitly via
        // PresetBar / the tray, which is where the actual write happens.
        Ok(())
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn remove_skill_from_preset(
    app: tauri::AppHandle,
    skill_id: String,
    preset_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        set_preset_skills_internal(&store, &preset_id, &[skill_id], false)?;
        // Same rationale as add_skill_to_preset: editing preset membership
        // never wipes on-disk skill targets. To remove a skill from a coding
        // agent the caller goes through PresetBar / the tray (or the explicit
        // per-skill unsync command).
        Ok(())
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

/// Add or remove a pre-resolved set of skills from one preset under the repo
/// lock. Membership edits are curation-only and deliberately do not deploy.
pub fn set_preset_skills_internal(
    store: &SkillStore,
    preset_id: &str,
    skill_ids: &[String],
    add: bool,
) -> Result<(), AppError> {
    scenario_service::ensure_scenario_exists(store, preset_id)?;
    sync_metadata::with_repo_lock(
        if add {
            "add skills to preset"
        } else {
            "remove skills from preset"
        },
        || {
            for skill_id in skill_ids {
                if store.get_skill_by_id(skill_id)?.is_none() {
                    return Err(anyhow::anyhow!("Skill not found: {skill_id}"));
                }
                if add {
                    store.add_skill_to_scenario(preset_id, skill_id)?;
                } else {
                    store.remove_skill_from_scenario(preset_id, skill_id)?;
                }
            }
            let edit = PresetEdit::Members(preset_id, skill_ids);
            sync_metadata::write_preset_edit_unlocked(store, edit)
        },
    )
    .map_err(AppError::db)
}

#[tauri::command]
pub async fn reorder_presets(
    app: tauri::AppHandle,
    ids: Vec<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        sync_metadata::with_repo_lock("reorder scenarios", || {
            store.reorder_scenarios(&ids)?;
            sync_metadata::write_preset_edit_unlocked(&store, PresetEdit::Order)
        })
        .map_err(AppError::db)
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn get_preset_skill_order(
    preset_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<String>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        store
            .get_skill_ids_for_scenario(&preset_id)
            .map_err(AppError::db)
    })
    .await?
}

#[tauri::command]
pub async fn reorder_preset_skills(
    preset_id: String,
    skill_ids: Vec<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        sync_metadata::with_repo_lock("reorder scenario skills", || {
            store.reorder_scenario_skills(&preset_id, &skill_ids)?;
            let edit = PresetEdit::MemberOrder(&preset_id);
            sync_metadata::write_preset_edit_unlocked(&store, edit)
        })
        .map_err(AppError::db)
    })
    .await?
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresetApplyMode {
    Add,
    Remove,
}

impl From<PresetApplyMode> for BatchApplyMode {
    fn from(value: PresetApplyMode) -> Self {
        match value {
            PresetApplyMode::Add => BatchApplyMode::Add,
            PresetApplyMode::Remove => BatchApplyMode::Remove,
        }
    }
}

/// Apply (or remove) every skill in `preset_id` against every enabled coding
/// agent (`ToolCategory::Coding`). Mirrors the PresetBar behavior in the
/// global workspace view but covers all enabled coding agents at once.
///
/// Lobster agents are intentionally excluded — they have their own workspace
/// and their own preset bar.
#[tauri::command]
pub async fn apply_preset_to_coding_agents(
    app: tauri::AppHandle,
    preset_id: String,
    mode: PresetApplyMode,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        scenario_service::ensure_scenario_exists(&store, &preset_id)?;
        let skill_ids =
            crate::core::preset_composition::resolve_preset_effective_skills(&store, &preset_id)?;
        if skill_ids.is_empty() {
            return Ok(());
        }
        let tool_keys: Vec<String> = tool_adapters::enabled_installed_adapters(&store)
            .into_iter()
            .filter(|adapter| matches!(adapter.category, tool_adapters::ToolCategory::Coding))
            .map(|adapter| adapter.key)
            .collect();
        if tool_keys.is_empty() {
            return Ok(());
        }
        scenario_service::apply_skills_to_tools(&store, &skill_ids, &tool_keys, mode.into())
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

// ── Composable Preset DAG & Extract-Core IPC (`B-4`) ──

pub(crate) fn get_preset_composition_blocking(
    store: &SkillStore,
    preset_id: &str,
) -> Result<PresetCompositionDetailDto, AppError> {
    let graph = PresetGraphSnapshot::load(store)?;
    let resolved = graph.resolve_single(preset_id)?;
    let preset_name = graph.display_name(preset_id).to_string();

    let supplying_preset_ids_by_skill = graph.supplying_preset_ids_by_skill(preset_id);

    let included_presets: Vec<PresetSummaryRef> = resolved
        .included_preset_ids
        .iter()
        .map(|id| graph.summary(id))
        .collect();
    let included_by_presets: Vec<PresetSummaryRef> = resolved
        .included_by_preset_ids
        .iter()
        .map(|id| graph.summary(id))
        .collect();

    let bindings = preset_bindings::list_target_preset_bindings(store, None, Some(preset_id))?;
    let bound_target_ids: Vec<String> = bindings.into_iter().map(|b| b.target_id).collect();
    let drifts = preset_bindings::evaluate_target_preset_drifts_for_targets(store, &bound_target_ids)?;
    let bound_targets: Vec<PresetBoundTargetDriftSummary> = drifts
        .into_iter()
        .map(|drift| PresetBoundTargetDriftSummary {
            target_id: drift.target_id,
            target_display_name: drift.target_display_name,
            target_kind: drift.target_kind.as_str().to_string(),
            reachability: drift.reachability,
            in_sync_count: drift.in_sync_count,
            missing_count: drift.missing_count,
            excluded_present_count: drift.excluded_present_count,
            blocked_count: drift.blocked_disabled_count + drift.blocked_foreign_count,
            ad_hoc_extra_count: drift.ad_hoc_extra_count,
        })
        .collect();

    Ok(PresetCompositionDetailDto {
        preset_id: resolved.preset_id,
        preset_name,
        direct_skill_ids: resolved.direct_skill_ids,
        effective_skill_ids: resolved.effective_skill_ids,
        inherited_skills: resolved.inherited_skills,
        supplying_preset_ids_by_skill,
        included_presets,
        included_by_presets,
        bound_targets,
    })
}

#[tauri::command]
pub async fn get_preset_composition(
    preset_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<PresetCompositionDetailDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || get_preset_composition_blocking(&store, &preset_id))
        .await?
}

#[tauri::command]
pub async fn set_preset_includes(
    app: tauri::AppHandle,
    preset_id: String,
    included_preset_ids: Vec<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        preset_composition::set_preset_includes(&store, &preset_id, &included_preset_ids)
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn add_preset_include(
    app: tauri::AppHandle,
    preset_id: String,
    included_preset_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        preset_composition::add_preset_include(&store, &preset_id, &included_preset_id)
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn remove_preset_include(
    app: tauri::AppHandle,
    preset_id: String,
    included_preset_id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        preset_composition::remove_preset_include(&store, &preset_id, &included_preset_id)
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn preview_extract_core_preset(
    new_name: String,
    description: Option<String>,
    icon: Option<String>,
    source_preset_ids: Vec<String>,
    min_overlap: Option<usize>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ExtractCorePresetResult, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        preset_composition::extract_shared_core_preset(
            &store,
            &ExtractCorePresetOptions {
                name: new_name,
                description,
                icon,
                source_preset_ids,
                min_overlap,
                dry_run: true,
            },
        )
    })
    .await?
}

#[tauri::command]
pub async fn extract_core_preset(
    app: tauri::AppHandle,
    new_name: String,
    description: Option<String>,
    icon: Option<String>,
    source_preset_ids: Vec<String>,
    min_overlap: Option<usize>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<ExtractCorePresetResult, AppError> {
    let store = store.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        preset_composition::extract_shared_core_preset(
            &store,
            &ExtractCorePresetOptions {
                name: new_name,
                description,
                icon,
                source_preset_ids,
                min_overlap,
                dry_run: false,
            },
        )
    })
    .await?;
    if result.is_ok() {
        refresh_tray_menu_best_effort(&app);
    }
    result
}

#[tauri::command]
pub async fn preview_delete_preset(
    id: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<PresetDeleteImpact, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        preset_composition::preview_delete_preset_impact(&store, &id)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::repo_lock::RepoLock;
    use crate::core::scenario_service::sync_scenario_skills;
    #[cfg(unix)]
    use crate::core::scenario_service::{
        collect_scenario_sync_targets, sync_desired_targets, unsync_obsolete_scenario_targets,
    };
    use crate::core::skill_store::SkillRecord;
    use crate::core::sync_engine::{self, EntryKind};
    use crate::core::tool_adapters::{self, CustomToolDef};
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::MutexGuard;
    use std::time::{Duration, SystemTime};
    use tempfile::tempdir;
    use tempfile::TempDir;

    struct MetadataTestRepo {
        _lock: MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
    }

    impl Drop for MetadataTestRepo {
        fn drop(&mut self) {
            crate::core::central_repo::set_test_base_dir_override(None);
        }
    }

    fn metadata_test_repo() -> MetadataTestRepo {
        let lock = crate::core::central_repo::test_base_dir_lock();
        let tmp = tempdir().unwrap();
        let base = tmp.path().join("repo");
        crate::core::central_repo::set_test_base_dir_override(Some(base.clone()));
        fs::create_dir_all(crate::core::central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        MetadataTestRepo {
            _lock: lock,
            _tmp: tmp,
            store,
        }
    }

    fn sample_skill(id: &str, name: &str, central_path: &std::path::Path) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            source_type: "import".to_string(),
            source_ref: Some(central_path.to_string_lossy().to_string()),
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central_path.to_string_lossy().to_string(),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    fn sample_scenario(id: &str, name: &str) -> ScenarioRecord {
        ScenarioRecord {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            icon: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn write_skill_dir(base: &std::path::Path, name: &str) -> PathBuf {
        let dir = base.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
        dir
    }

    fn configure_single_custom_tool(store: &SkillStore, target_base: &std::path::Path) {
        let custom_tools = vec![CustomToolDef {
            key: "test_agent".to_string(),
            display_name: "Test Agent".to_string(),
            skills_dir: target_base.to_string_lossy().to_string(),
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
        let disabled_builtin_tools: Vec<String> = tool_adapters::default_tool_adapters()
            .into_iter()
            .map(|adapter| adapter.key)
            .collect();
        store
            .set_setting(
                "disabled_tools",
                &serde_json::to_string(&disabled_builtin_tools).unwrap(),
            )
            .unwrap();
    }

    #[test]
    fn organization_crud_does_not_switch_or_deploy_presets() {
        let repo = metadata_test_repo();
        repo.store
            .insert_scenario(&sample_scenario("current", "Current"))
            .unwrap();
        repo.store.set_active_scenario("current").unwrap();

        let created =
            create_preset_blocking(&repo.store, "  Web Dev  ", Some(" Frontend work "), None)
                .unwrap();
        assert_eq!(created.name, "Web Dev");
        assert_eq!(created.description.as_deref(), Some("Frontend work"));
        assert_eq!(
            repo.store.get_active_scenario_id().unwrap().as_deref(),
            Some("current")
        );
        assert!(repo.store.get_all_targets().unwrap().is_empty());

        delete_preset_blocking(&repo.store, &created.id).unwrap();
        assert_eq!(
            repo.store.get_active_scenario_id().unwrap().as_deref(),
            Some("current")
        );

        delete_preset_blocking(&repo.store, "current").unwrap();
        assert_eq!(repo.store.get_active_scenario_id().unwrap(), None);
        assert!(repo.store.get_all_targets().unwrap().is_empty());
    }

    /// The desktop app's create/delete used to undeploy the active preset's
    /// skills. Both now share the CLI's organization-only functions, so a
    /// skill already deployed from the active preset must stay deployed. The
    /// tests after [`deployment_for_crud`] check the same on every platform.
    #[cfg(unix)]
    #[test]
    fn organization_crud_keeps_existing_deployments() {
        let repo = metadata_test_repo();
        let agent_tmp = tempdir().unwrap();
        let target_base = agent_tmp.path().join("agent-skills");
        fs::create_dir_all(&target_base).unwrap();
        configure_single_custom_tool(&repo.store, &target_base);

        let skill_dir = write_skill_dir(&crate::core::central_repo::skills_dir(), "deployed");
        repo.store
            .insert_skill(&sample_skill("deployed", "deployed", &skill_dir))
            .unwrap();
        repo.store
            .insert_scenario(&sample_scenario("current", "Current"))
            .unwrap();
        repo.store
            .add_skill_to_scenario("current", "deployed")
            .unwrap();
        repo.store.set_active_scenario("current").unwrap();
        sync_scenario_skills(&repo.store, "current").unwrap();
        let target = target_base.join("deployed");
        assert_eq!(fs::read_link(&target).unwrap(), skill_dir);

        create_preset_blocking(&repo.store, "Web Dev", None, None).unwrap();
        assert_eq!(fs::read_link(&target).unwrap(), skill_dir);
        assert_eq!(repo.store.get_all_targets().unwrap().len(), 1);

        delete_preset_blocking(&repo.store, "current").unwrap();
        assert_eq!(fs::read_link(&target).unwrap(), skill_dir);
        assert_eq!(repo.store.get_all_targets().unwrap().len(), 1);
    }

    struct DeployedPreset {
        repo: MetadataTestRepo,
        _agent_tmp: TempDir,
        agent_dir: PathBuf,
    }

    /// The preset `active` with its one skill deployed, next to a preset
    /// `remaining` whose skill is not deployed anywhere.
    fn deployed_active_preset(sync_mode: &str) -> DeployedPreset {
        let repo = metadata_test_repo();
        let agent_tmp = tempdir().unwrap();
        let agent_dir = agent_tmp.path().join("agent-skills");
        fs::create_dir_all(&agent_dir).unwrap();
        configure_single_custom_tool(&repo.store, &agent_dir);
        repo.store.set_setting("sync_mode", sync_mode).unwrap();

        for (preset, skill) in [("active", "deployed"), ("remaining", "undeployed")] {
            let skill_dir = write_skill_dir(&crate::core::central_repo::skills_dir(), skill);
            repo.store
                .insert_skill(&sample_skill(skill, skill, &skill_dir))
                .unwrap();
            repo.store
                .insert_scenario(&sample_scenario(preset, preset))
                .unwrap();
            repo.store.add_skill_to_scenario(preset, skill).unwrap();
        }
        repo.store.set_active_scenario("active").unwrap();
        sync_scenario_skills(&repo.store, "active").unwrap();

        DeployedPreset {
            repo,
            _agent_tmp: agent_tmp,
            agent_dir,
        }
    }

    #[derive(Debug, PartialEq)]
    struct DeploymentSnapshot {
        records: serde_json::Value,
        entries: Vec<DeployedEntry>,
    }

    /// One entry of the agent's skills folder.
    #[derive(Debug, PartialEq)]
    struct DeployedEntry {
        name: String,
        /// `None` for a copy.
        link: Option<PathBuf>,
        skill_md: String,
        /// The file only the agent's copy holds. Through a link the library's
        /// folder shows, which has none.
        agent_notes: Option<String>,
        identity: EntryIdentity,
    }

    /// What an entry removed and written again would not keep, even with the
    /// same content: its times and, on unix, its inode.
    #[derive(Debug, PartialEq)]
    struct EntryIdentity {
        modified: SystemTime,
        created: Option<SystemTime>,
        #[cfg(unix)]
        inode: u64,
    }

    impl EntryIdentity {
        fn of(path: &Path) -> Self {
            let metadata = fs::symlink_metadata(path).unwrap();
            Self {
                modified: metadata.modified().unwrap(),
                created: metadata.created().ok(),
                #[cfg(unix)]
                inode: metadata.ino(),
            }
        }
    }

    impl DeployedPreset {
        fn snapshot(&self) -> DeploymentSnapshot {
            let mut entries: Vec<DeployedEntry> = fs::read_dir(&self.agent_dir)
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    DeployedEntry {
                        name: path.file_name().unwrap().to_string_lossy().into_owned(),
                        link: fs::read_link(&path).ok(),
                        skill_md: fs::read_to_string(path.join("SKILL.md")).unwrap(),
                        agent_notes: fs::read_to_string(path.join(AGENT_NOTES_FILE)).ok(),
                        identity: EntryIdentity::of(&path),
                    }
                })
                .collect();
            entries.sort_by(|a, b| a.name.cmp(&b.name));

            DeploymentSnapshot {
                records: serde_json::to_value(self.repo.store.get_all_targets().unwrap()).unwrap(),
                entries,
            }
        }
    }

    const AGENT_NOTES_FILE: &str = "agent-notes.md";
    const AGENT_NOTES: &str = "kept by the agent, not the library\n";

    /// [`deployed_active_preset`], checked to have made the kind of deployment
    /// this platform makes for `sync_mode`, with a file in the agent's copy
    /// that the library's copy does not have. On Windows a link is a junction:
    /// the symlink privilege is withheld, so every machine takes that fallback.
    fn deployment_for_crud(sync_mode: &str) -> DeployedPreset {
        #[cfg(windows)]
        let _junctions_only = sync_engine::withhold_symlink_privilege();
        let deployed = deployed_active_preset(sync_mode);
        let target = deployed.agent_dir.join("deployed");

        let expected_kind = match sync_mode {
            "copy" => EntryKind::Other,
            _ if cfg!(windows) => EntryKind::Junction,
            _ => EntryKind::Symlink,
        };
        assert_eq!(
            sync_engine::entry_kind(&target).unwrap(),
            expected_kind,
            "{sync_mode}"
        );
        let records = deployed.repo.store.get_all_targets().unwrap();
        let recorded_modes: Vec<String> = records.into_iter().map(|record| record.mode).collect();
        // A junction is recorded as a symlink.
        assert_eq!(recorded_modes, [sync_mode]);

        if expected_kind == EntryKind::Other {
            fs::write(target.join(AGENT_NOTES_FILE), AGENT_NOTES).unwrap();
        }
        // File times are only as fine as the clock's tick, about 16 ms on
        // Windows: past it, an entry written again carries a time of its own.
        std::thread::sleep(Duration::from_millis(50));
        deployed
    }

    /// Creating a preset in the app used to undeploy the active preset's
    /// skills and make the new preset active (before v1.48.1). The test calls
    /// the command's own body, so a command that does that again fails it
    /// (sm-1me).
    #[test]
    fn the_create_command_switches_no_preset_and_changes_no_deployment() {
        for sync_mode in ["symlink", "copy"] {
            let deployed = deployment_for_crud(sync_mode);
            let store = &deployed.repo.store;
            let before = deployed.snapshot();
            let has_agent_notes = before.entries[0].agent_notes.is_some();
            assert_eq!(has_agent_notes, sync_mode == "copy", "{before:?}");

            create_preset_blocking(store, "Web Dev", None, None).unwrap();

            assert_eq!(
                store.get_active_scenario_id().unwrap().as_deref(),
                Some("active"),
                "{sync_mode}"
            );
            assert_eq!(deployed.snapshot(), before, "{sync_mode}");
        }
    }

    /// Deleting the active preset in the app used to undeploy its skills, then
    /// activate and deploy the first remaining preset, whose skill is not
    /// deployed here (before v1.48.1). Tested like the create command
    /// (sm-1me).
    #[test]
    fn the_delete_command_switches_no_preset_and_changes_no_deployment() {
        for sync_mode in ["symlink", "copy"] {
            let deployed = deployment_for_crud(sync_mode);
            let store = &deployed.repo.store;
            let before = deployed.snapshot();
            let has_agent_notes = before.entries[0].agent_notes.is_some();
            assert_eq!(has_agent_notes, sync_mode == "copy", "{before:?}");
            let spare = create_preset_internal(store, "Spare", None, None).unwrap();

            delete_preset_blocking(store, &spare.id).unwrap();
            assert_eq!(
                store.get_active_scenario_id().unwrap().as_deref(),
                Some("active"),
                "{sync_mode}: after deleting another preset"
            );
            assert_eq!(
                deployed.snapshot(),
                before,
                "{sync_mode}: after deleting another preset"
            );

            delete_preset_blocking(store, "active").unwrap();
            assert_eq!(store.get_active_scenario_id().unwrap(), None, "{sync_mode}");
            assert_eq!(
                deployed.snapshot(),
                before,
                "{sync_mode}: after deleting the active one"
            );
        }
    }

    /// Deleting the active preset with no other client about still leaves no
    /// preset active, now through the mark's foreign key, and no deployment
    /// changes (sm-n9q).
    #[test]
    fn deleting_the_active_preset_leaves_none_active_and_deployments_alone() {
        let deployed = deployed_active_preset("copy");
        let store = &deployed.repo.store;
        let before = deployed.snapshot();

        delete_preset_internal(store, "active").unwrap();

        assert_eq!(store.get_active_scenario_id().unwrap(), None);
        assert_eq!(deployed.snapshot(), before);
    }

    /// A delete used to read whether its preset was active before it waited
    /// for the repository lock, and then clear the mark whatever it named. A
    /// preset another client applied in that wait lost its mark (sm-n9q).
    #[test]
    fn deleting_a_preset_keeps_the_one_another_client_applied_meanwhile() {
        let deployed = deployed_active_preset("copy");
        let store = &deployed.repo.store;
        let other_client = RepoLock::acquire_foreground("apply another preset").unwrap();

        std::thread::scope(|scope| {
            let delete = scope.spawn(|| delete_preset_internal(store, "active"));
            // Ample time for the delete to read the library and reach the lock.
            std::thread::sleep(Duration::from_millis(300));
            assert!(!delete.is_finished(), "the delete did not wait for the lock");

            scenario_service::apply_scenario_to_default(store, "remaining").unwrap();
            let applied = deployed.snapshot();
            drop(other_client);
            delete.join().unwrap().unwrap();

            assert_eq!(
                store.get_active_scenario_id().unwrap(),
                None,
                "v12 apply_scenario_to_default leaves active_scenario empty"
            );
            assert_eq!(deployed.snapshot(), applied);
        });
        assert!(store.get_all_scenarios().unwrap().iter().all(|preset| preset.id != "active"));
    }

    /// Every CLI command first runs `ensure_cli_scenario_state`, so this is the
    /// state `presets current` reports after the active preset was deleted.
    #[test]
    fn cli_reports_no_active_preset_after_the_active_one_is_deleted() {
        let deployed = deployed_active_preset("copy");
        let store = &deployed.repo.store;
        let before = deployed.snapshot();

        delete_preset_internal(store, "active").unwrap();
        scenario_service::ensure_cli_scenario_state(store).unwrap();

        assert_eq!(store.get_active_scenario_id().unwrap(), None);
        assert_eq!(deployed.snapshot(), before);
    }

    #[cfg(unix)]
    #[test]
    fn switching_scenarios_keeps_overlapping_skill_target() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        let source_base = tmp.path().join("central");
        let target_base = tmp.path().join("agent-skills");
        fs::create_dir_all(&source_base).unwrap();
        fs::create_dir_all(&target_base).unwrap();

        configure_single_custom_tool(&store, &target_base);

        store
            .insert_scenario(&sample_scenario("old", "Old"))
            .unwrap();
        store
            .insert_scenario(&sample_scenario("new", "New"))
            .unwrap();

        let shared_dir = write_skill_dir(&source_base, "shared");
        let old_only_dir = write_skill_dir(&source_base, "old-only");
        let new_only_dir = write_skill_dir(&source_base, "new-only");
        store
            .insert_skill(&sample_skill("shared", "shared", &shared_dir))
            .unwrap();
        store
            .insert_skill(&sample_skill("old-only", "old-only", &old_only_dir))
            .unwrap();
        store
            .insert_skill(&sample_skill("new-only", "new-only", &new_only_dir))
            .unwrap();

        store.add_skill_to_scenario("old", "shared").unwrap();
        store.add_skill_to_scenario("old", "old-only").unwrap();
        store.add_skill_to_scenario("new", "shared").unwrap();
        store.add_skill_to_scenario("new", "new-only").unwrap();

        store.set_active_scenario("old").unwrap();
        sync_scenario_skills(&store, "old").unwrap();

        let shared_target = target_base.join("shared");
        let old_only_target = target_base.join("old-only");
        let new_only_target = target_base.join("new-only");
        assert_eq!(fs::read_link(&shared_target).unwrap(), shared_dir);
        assert!(old_only_target.is_symlink());
        let shared_inode_before = fs::symlink_metadata(&shared_target).unwrap().ino();

        let desired_targets = collect_scenario_sync_targets(&store, "new").unwrap();
        unsync_obsolete_scenario_targets(&store, "old", &desired_targets).unwrap();
        store.set_active_scenario("new").unwrap();
        sync_desired_targets(&store, &desired_targets).unwrap();

        assert_eq!(fs::read_link(&shared_target).unwrap(), shared_dir);
        assert_eq!(
            fs::symlink_metadata(&shared_target).unwrap().ino(),
            shared_inode_before
        );
        assert!(!old_only_target.exists());
        assert_eq!(fs::read_link(&new_only_target).unwrap(), new_only_dir);

        let targets = store.get_all_targets().unwrap();
        assert_eq!(targets.len(), 2);
        assert!(targets
            .iter()
            .any(|target| target.skill_id == "shared" && target.tool == "test_agent"));
        assert!(targets
            .iter()
            .any(|target| target.skill_id == "new-only" && target.tool == "test_agent"));
    }

    #[test]
    fn scenario_sync_keeps_duplicate_skill_names_separate() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        let source_base = tmp.path().join("central");
        let target_base = tmp.path().join("agent-skills");
        fs::create_dir_all(&source_base).unwrap();
        fs::create_dir_all(&target_base).unwrap();
        configure_single_custom_tool(&store, &target_base);
        store.set_setting("sync_mode", "copy").unwrap();

        store
            .insert_scenario(&sample_scenario("active", "Active"))
            .unwrap();

        let first_dir = write_skill_dir(&source_base, "skill123");
        let second_dir = write_skill_dir(&source_base, "skill123-2");
        fs::write(first_dir.join("unique.txt"), "first").unwrap();
        fs::write(second_dir.join("unique.txt"), "second").unwrap();

        store
            .insert_skill(&sample_skill("first", "skill123", &first_dir))
            .unwrap();
        store
            .insert_skill(&sample_skill("second", "skill123", &second_dir))
            .unwrap();
        store.add_skill_to_scenario("active", "first").unwrap();
        store.add_skill_to_scenario("active", "second").unwrap();

        sync_scenario_skills(&store, "active").unwrap();

        assert_eq!(
            fs::read_to_string(target_base.join("skill123/unique.txt")).unwrap(),
            "first"
        );
        assert_eq!(
            fs::read_to_string(target_base.join("skill123-2/unique.txt")).unwrap(),
            "second"
        );
        let targets = store.get_all_targets().unwrap();
        assert!(targets.iter().any(|target| {
            target.skill_id == "first" && target.target_path.ends_with("skill123")
        }));
        assert!(targets.iter().any(|target| {
            target.skill_id == "second" && target.target_path.ends_with("skill123-2")
        }));
    }

    #[test]
    fn w2_list_presets_and_composition_and_delete_preview_and_extract_core_ipc() {
        let repo = metadata_test_repo();
        let skills_root = crate::core::central_repo::skills_dir();
        for s in ["s-shared", "s-a", "s-b"] {
            let dir = write_skill_dir(&skills_root, s);
            repo.store
                .insert_skill(&sample_skill(s, s, &dir))
                .unwrap();
        }
        repo.store
            .insert_scenario(&sample_scenario("p-a", "Persona A"))
            .unwrap();
        repo.store
            .insert_scenario(&sample_scenario("p-b", "Persona B"))
            .unwrap();
        repo.store.add_skill_to_scenario("p-a", "s-shared").unwrap();
        repo.store.add_skill_to_scenario("p-a", "s-a").unwrap();
        repo.store.add_skill_to_scenario("p-b", "s-shared").unwrap();
        repo.store.add_skill_to_scenario("p-b", "s-b").unwrap();

        let target_dir = repo._tmp.path().join("target-agent");
        fs::create_dir_all(&target_dir).unwrap();
        let target = crate::core::target_registry::DeploymentTargetRecord {
            id: crate::core::target_registry::global_target_id("ipc_preset_agent"),
            kind: crate::core::target_registry::TargetKind::GlobalAgent,
            agent_key: "ipc_preset_agent".into(),
            instance_key: None,
            project_id: None,
            display_name: "IPC Preset Agent".into(),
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
        repo.store.upsert_deployment_target(&target).unwrap();
        preset_bindings::bind_preset_to_target(&repo.store, &target.id, "p-a").unwrap();

        // Extract shared core via core helper (same as IPC `extract_core_preset`).
        let extracted = preset_composition::extract_shared_core_preset(
            &repo.store,
            &ExtractCorePresetOptions {
                name: "Core".into(),
                description: Some("Shared core".into()),
                icon: None,
                source_preset_ids: vec!["p-a".into(), "p-b".into()],
                min_overlap: None,
                dry_run: false,
            },
        )
        .unwrap();
        let core_id = extracted.created_preset_id.expect("created core preset id");

        // Enriched batch `list_presets_blocking` exposes direct/effective counts,
        // include edges, and bound_target_count in one batch snapshot.
        let presets = list_presets_blocking(&repo.store).unwrap();
        let pa = presets.iter().find(|p| p.id == "p-a").expect("p-a dto");
        assert_eq!(pa.direct_skill_count, 1);
        assert_eq!(pa.effective_skill_count, 2);
        assert_eq!(pa.skill_count, 1);
        assert_eq!(pa.included_preset_ids, vec![core_id.clone()]);
        assert_eq!(pa.bound_target_count, 1);

        let core_dto = presets.iter().find(|p| p.id == core_id).expect("core dto");
        assert_eq!(core_dto.direct_skill_count, 1);
        assert_eq!(core_dto.effective_skill_count, 1);
        assert_eq!(core_dto.included_by_preset_ids.len(), 2);

        // `get_preset_composition_blocking` returns inherited skills, suppliers,
        // included presets, and bound target drift summary.
        let detail = get_preset_composition_blocking(&repo.store, "p-a").unwrap();
        assert_eq!(detail.direct_skill_ids, vec!["s-a"]);
        assert_eq!(detail.effective_skill_ids.len(), 2);
        assert_eq!(detail.included_presets.len(), 1);
        assert_eq!(detail.included_presets[0].id, core_id);
        assert_eq!(detail.bound_targets.len(), 1);
        assert_eq!(detail.bound_targets[0].target_id, target.id);
        assert_eq!(detail.bound_targets[0].missing_count, 2);
        assert_eq!(
            detail.supplying_preset_ids_by_skill.get("s-shared"),
            Some(&vec![core_id.clone()])
        );

        // Delete preview reports impacted parents before deleting `core_id`.
        let del_preview =
            preset_composition::preview_delete_preset_impact(&repo.store, &core_id).unwrap();
        assert_eq!(del_preview.parent_presets.len(), 2);

        // Deleting `core_id` cleans up `fork-preset-includes` files cleanly.
        delete_preset_blocking(&repo.store, &core_id).unwrap();
        let after = get_preset_composition_blocking(&repo.store, "p-a").unwrap();
        assert!(after.included_presets.is_empty());
    }

    #[test]
    fn w2_r1_composition_supplying_presets_includes_direct_only_and_over_8_descendant_owners() {
        let repo = metadata_test_repo();
        let skills_root = crate::core::central_repo::skills_dir();
        for sid in ["s-direct-only", "s-common-10"] {
            let dir = write_skill_dir(&skills_root, sid);
            repo.store
                .insert_skill(&sample_skill(sid, sid, &dir))
                .unwrap();
        }

        repo.store
            .insert_scenario(&ScenarioRecord {
                id: "p-root".into(),
                name: "Root".into(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        repo.store
            .add_skill_to_scenario("p-root", "s-direct-only")
            .unwrap();

        let mut child_ids = Vec::new();
        for i in 0..10 {
            let cid = format!("p-child-{i:02}");
            repo.store
                .insert_scenario(&ScenarioRecord {
                    id: cid.clone(),
                    name: format!("Child {i:02}"),
                    description: None,
                    icon: None,
                    sort_order: (i + 1) as i32,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            repo.store
                .add_skill_to_scenario(&cid, "s-common-10")
                .unwrap();
            child_ids.push(cid);
        }
        preset_composition::set_preset_includes(&repo.store, "p-root", &child_ids).unwrap();

        let detail = get_preset_composition_blocking(&repo.store, "p-root").unwrap();
        // Direct-only skill must map to `[p-root]`!
        assert_eq!(
            detail.supplying_preset_ids_by_skill.get("s-direct-only"),
            Some(&vec!["p-root".to_string()])
        );
        // Skill owned by 10 children must list ALL 10 owners without 8-chain truncation,
        // while illustrative `via_chains` stays bounded at 8!
        assert_eq!(
            detail.supplying_preset_ids_by_skill.get("s-common-10"),
            Some(&child_ids)
        );
        let inherited_common = detail
            .inherited_skills
            .iter()
            .find(|item| item.skill_id == "s-common-10")
            .expect("inherited s-common-10");
        assert_eq!(inherited_common.via_chains.len(), 8);
    }
}
