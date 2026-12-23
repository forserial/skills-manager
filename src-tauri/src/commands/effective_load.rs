//! Tauri commands and reusable `*_internal` helpers for Effective Load
//! evaluation, surface read-set overrides, and Track 2 delta previews
//! (`B-1`, `B-2`, `sm-7h8.4`).
//!
//! Ready for `W2-C` to wire into `lib.rs` and `skills-manager-cli.rs`.

use std::sync::Arc;
use tauri::State;

use crate::core::agent_surfaces::{self, AgentSurfaceSpec, SurfaceOverridesMap};
use crate::core::effective_load::{
    self, CompareEffectiveSkillPathsDto, EffectiveLoadDeltaDto, EffectiveLoadOptions,
    EffectiveLoadReportDto, EffectiveLoadSimulationInput,
};
use crate::core::error::AppError;
use crate::core::skill_store::SkillStore;
use crate::core::target_registry::hermes_profiles;

fn map_surface_error(err: anyhow::Error) -> AppError {
    let msg = format!("{err:#}");
    if msg.starts_with("Invalid ") || msg.contains("Invalid JSON") {
        AppError::invalid_input(msg)
    } else {
        AppError::internal(msg)
    }
}

pub fn list_effective_load_surfaces_internal(
    store: &SkillStore,
    include_hidden: bool,
) -> Result<Vec<AgentSurfaceSpec>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        agent_surfaces::list_agent_surfaces(store, include_hidden).map_err(map_surface_error)
    })
}

#[tauri::command]
pub async fn list_effective_load_surfaces(
    include_hidden: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<AgentSurfaceSpec>, AppError> {
    let store = store.inner().clone();
    let include_hidden = include_hidden.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        list_effective_load_surfaces_internal(&store, include_hidden)
    })
    .await?
}

pub fn evaluate_effective_load_surface_internal(
    store: &SkillStore,
    surface_id: &str,
    project_id: Option<&str>,
    include_vendor_tiers: bool,
) -> Result<EffectiveLoadReportDto, AppError> {
    let opts = EffectiveLoadOptions {
        project_id: project_id.map(str::to_string),
        include_vendor_tiers,
    };
    effective_load::evaluate_surface(store, surface_id, &opts)
}

#[tauri::command]
pub async fn evaluate_effective_load_surface(
    surface_id: String,
    project_id: Option<String>,
    include_vendor_tiers: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<EffectiveLoadReportDto, AppError> {
    let store = store.inner().clone();
    let include_vendor_tiers = include_vendor_tiers.unwrap_or(true);
    tauri::async_runtime::spawn_blocking(move || {
        evaluate_effective_load_surface_internal(
            &store,
            &surface_id,
            project_id.as_deref(),
            include_vendor_tiers,
        )
    })
    .await?
}

pub fn evaluate_all_effective_load_surfaces_internal(
    store: &SkillStore,
    project_id: Option<&str>,
    include_vendor_tiers: bool,
) -> Result<Vec<EffectiveLoadReportDto>, AppError> {
    let opts = EffectiveLoadOptions {
        project_id: project_id.map(str::to_string),
        include_vendor_tiers,
    };
    effective_load::evaluate_all_surfaces(store, &opts)
}

#[tauri::command]
pub async fn evaluate_all_effective_load_surfaces(
    project_id: Option<String>,
    include_vendor_tiers: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<EffectiveLoadReportDto>, AppError> {
    let store = store.inner().clone();
    let include_vendor_tiers = include_vendor_tiers.unwrap_or(true);
    tauri::async_runtime::spawn_blocking(move || {
        evaluate_all_effective_load_surfaces_internal(
            &store,
            project_id.as_deref(),
            include_vendor_tiers,
        )
    })
    .await?
}

pub fn preview_effective_load_delta_internal(
    store: &SkillStore,
    surface_id: &str,
    project_id: Option<&str>,
    include_vendor_tiers: bool,
    delta: &EffectiveLoadSimulationInput,
) -> Result<EffectiveLoadDeltaDto, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let base = evaluate_effective_load_surface_internal(
            store,
            surface_id,
            project_id,
            include_vendor_tiers,
        )?;
        effective_load::preview_surface_with_delta(&base, delta)
    })
}

#[tauri::command]
pub async fn preview_effective_load_delta(
    surface_id: String,
    project_id: Option<String>,
    include_vendor_tiers: Option<bool>,
    delta: EffectiveLoadSimulationInput,
    store: State<'_, Arc<SkillStore>>,
) -> Result<EffectiveLoadDeltaDto, AppError> {
    let store = store.inner().clone();
    let include_vendor_tiers = include_vendor_tiers.unwrap_or(true);
    tauri::async_runtime::spawn_blocking(move || {
        preview_effective_load_delta_internal(
            &store,
            &surface_id,
            project_id.as_deref(),
            include_vendor_tiers,
            &delta,
        )
    })
    .await?
}

pub fn save_surface_readset_overrides_checked_internal(
    store: &SkillStore,
    overrides: &SurfaceOverridesMap,
    check_expected_raw: bool,
    expected_raw_json: Option<&str>,
) -> Result<Vec<AgentSurfaceSpec>, AppError> {
    agent_surfaces::save_surface_overrides_checked(
        store,
        overrides,
        check_expected_raw,
        expected_raw_json,
    )?;
    agent_surfaces::list_agent_surfaces(store, true).map_err(map_surface_error)
}

pub fn save_surface_readset_overrides_internal(
    store: &SkillStore,
    overrides: &SurfaceOverridesMap,
) -> Result<Vec<AgentSurfaceSpec>, AppError> {
    save_surface_readset_overrides_checked_internal(store, overrides, false, None)
}

#[tauri::command]
pub async fn save_surface_readset_overrides(
    overrides: SurfaceOverridesMap,
    check_expected_raw: Option<bool>,
    expected_raw_json: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<AgentSurfaceSpec>, AppError> {
    let store = store.inner().clone();
    let check_expected = check_expected_raw.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        save_surface_readset_overrides_checked_internal(
            &store,
            &overrides,
            check_expected,
            expected_raw_json.as_deref(),
        )
    })
    .await?
}

pub fn reset_surface_readset_override_internal(
    store: &SkillStore,
    surface_id: Option<&str>,
) -> Result<Vec<AgentSurfaceSpec>, AppError> {
    agent_surfaces::reset_surface_overrides(store, surface_id).map_err(map_surface_error)?;
    agent_surfaces::list_agent_surfaces(store, true).map_err(map_surface_error)
}

#[tauri::command]
pub async fn reset_surface_readset_override(
    surface_id: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<AgentSurfaceSpec>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        reset_surface_readset_override_internal(&store, surface_id.as_deref())
    })
    .await?
}

pub fn compare_effective_skill_paths_internal(
    left_path: &str,
    right_path: &str,
) -> Result<CompareEffectiveSkillPathsDto, AppError> {
    effective_load::compare_effective_skill_paths(left_path, right_path)
}

#[tauri::command]
pub async fn compare_effective_skill_paths(
    left_path: String,
    right_path: String,
) -> Result<CompareEffectiveSkillPathsDto, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        compare_effective_skill_paths_internal(&left_path, &right_path)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_surfaces::SurfaceOverrideConfig;
    use crate::core::central_repo::Scratch;
    use crate::core::effective_load::SimulatedSkillAddition;
    use crate::core::target_registry::SHARED_USER_AGENTS_TARGET_ID;

    #[test]
    fn command_helpers_list_evaluate_preview_and_override_round_trip() {
        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        let surfaces = list_effective_load_surfaces_internal(&store, false).unwrap();
        assert!(surfaces.iter().any(|s| s.surface_id == "antigravity_cli"));
        assert!(surfaces.iter().any(|s| s.surface_id == "gemini_cli"));

        let all_reports =
            evaluate_all_effective_load_surfaces_internal(&store, None, true).unwrap();
        assert_eq!(all_reports.len(), surfaces.len());

        // Save an override hiding antigravity_ide and verify it disappears from visible list.
        let mut overrides = SurfaceOverridesMap::new();
        overrides.insert(
            "antigravity_ide".to_string(),
            SurfaceOverrideConfig {
                hidden: Some(true),
                ceiling_tokens_override: Some(15_000),
                extra_read_roots: Vec::new(),
            },
        );
        let updated = save_surface_readset_overrides_internal(&store, &overrides).unwrap();
        assert!(updated
            .iter()
            .any(|s| s.surface_id == "antigravity_ide" && s.hidden));

        let visible_after = list_effective_load_surfaces_internal(&store, false).unwrap();
        assert!(!visible_after
            .iter()
            .any(|s| s.surface_id == "antigravity_ide"));

        // Delta preview via command helper works cleanly.
        let delta = preview_effective_load_delta_internal(
            &store,
            "gemini_cli",
            None,
            true,
            &EffectiveLoadSimulationInput {
                additions: vec![SimulatedSkillAddition {
                    target_id: Some(SHARED_USER_AGENTS_TARGET_ID.to_string()),
                    root_path: None,
                    skill_id: Some("sk-demo".to_string()),
                    slug: "demo-skill".to_string(),
                    frontmatter_name: Some("demo-skill".to_string()),
                    description_len: 50,
                    disable_model_invocation: false,
                }],
                removals: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(delta.newly_active.len(), 1);
        assert!(delta.token_delta > 0);

        // Reset restores antigravity_ide visibility and default 20k budget.
        let reset =
            reset_surface_readset_override_internal(&store, Some("antigravity_ide")).unwrap();
        let agy_ide = reset
            .iter()
            .find(|s| s.surface_id == "antigravity_ide")
            .unwrap();
        assert!(!agy_ide.hidden);
        assert_eq!(
            agy_ide.token_budget.as_ref().map(|b| b.ceiling_tokens),
            Some(20_000)
        );
    }

    #[test]
    fn w3_r2_save_surface_readset_overrides_enforces_atomic_cas() {
        use crate::core::agent_surfaces::SURFACE_READSET_OVERRIDES_SETTING_KEY;
        use crate::core::error::ErrorKind;

        let scratch = Scratch::new();
        let store = SkillStore::new(&scratch.path().join("skills.db")).unwrap();

        // 1. Initial save with expected_raw_json = None succeeds when setting is absent.
        let mut initial = SurfaceOverridesMap::new();
        initial.insert(
            "codex".to_string(),
            SurfaceOverrideConfig {
                hidden: None,
                ceiling_tokens_override: Some(1_000),
                extra_read_roots: Vec::new(),
            },
        );
        save_surface_readset_overrides_checked_internal(&store, &initial, true, None).unwrap();
        let raw_1000 = store
            .get_setting(SURFACE_READSET_OVERRIDES_SETTING_KEY)
            .unwrap()
            .expect("initial raw json");

        // 2. Another writer updates Codex ceiling to 9,000.
        let mut concurrent = SurfaceOverridesMap::new();
        concurrent.insert(
            "codex".to_string(),
            SurfaceOverrideConfig {
                hidden: None,
                ceiling_tokens_override: Some(9_000),
                extra_read_roots: Vec::new(),
            },
        );
        save_surface_readset_overrides_checked_internal(
            &store,
            &concurrent,
            true,
            Some(raw_1000.as_str()),
        )
        .unwrap();
        let raw_9000 = store
            .get_setting(SURFACE_READSET_OVERRIDES_SETTING_KEY)
            .unwrap()
            .expect("concurrent raw json");

        // 3. Stale writer holding `raw_1000` MUST be rejected without overwriting 9,000!
        let conflict = save_surface_readset_overrides_checked_internal(
            &store,
            &initial,
            true,
            Some(raw_1000.as_str()),
        )
        .expect_err("stale CAS snapshot must refuse overwrite");
        assert_eq!(conflict.kind, ErrorKind::TargetConflict);
        assert!(conflict.message.contains("modified concurrently"));
        assert_eq!(
            store
                .get_setting(SURFACE_READSET_OVERRIDES_SETTING_KEY)
                .unwrap()
                .as_deref(),
            Some(raw_9000.as_str()),
            "rejected CAS save must preserve the concurrent writer's value"
        );

        // 4. Reloaded writer holding `raw_9000` succeeds cleanly.
        let mut refreshed = concurrent.clone();
        refreshed.insert(
            "gemini_cli".to_string(),
            SurfaceOverrideConfig {
                hidden: Some(true),
                ceiling_tokens_override: None,
                extra_read_roots: Vec::new(),
            },
        );
        save_surface_readset_overrides_checked_internal(
            &store,
            &refreshed,
            true,
            Some(raw_9000.as_str()),
        )
        .unwrap();
        let loaded = agent_surfaces::load_surface_overrides(&store).unwrap();
        assert_eq!(loaded["codex"].ceiling_tokens_override, Some(9_000));
        assert_eq!(loaded["gemini_cli"].hidden, Some(true));
    }

    #[test]
    fn w3_r3_reset_surface_override_is_atomic_and_preserves_concurrent_sibling_write() {
        use crate::core::agent_surfaces::SURFACE_READSET_OVERRIDES_SETTING_KEY;
        use std::sync::mpsc;
        use std::time::Duration;

        let scratch = Scratch::new();
        let db_path = scratch.path().join("skills.db");
        let store = SkillStore::new(&db_path).unwrap();

        let mut initial = SurfaceOverridesMap::new();
        initial.insert(
            "codex".to_string(),
            SurfaceOverrideConfig {
                hidden: Some(true),
                ceiling_tokens_override: Some(1_000),
                extra_read_roots: Vec::new(),
            },
        );
        save_surface_readset_overrides_internal(&store, &initial).unwrap();

        // Hold a BEGIN IMMEDIATE write transaction on a second connection that adds
        // a sibling surface (`gemini_cli`) while `reset_surface_readset_override_internal`
        // runs concurrently to reset `codex`. Because reset runs inside `update_setting`
        // (`BEGIN IMMEDIATE`), it serializes behind the sibling write and preserves it.
        let (tx_locked, rx_locked) = mpsc::channel();
        let db_path_writer = db_path.clone();
        let writer = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&db_path_writer).unwrap();
            conn.busy_timeout(Duration::from_secs(5)).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
            tx_locked.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(80));
            let merged = serde_json::json!({
                "codex": { "hidden": true, "ceiling_tokens_override": 1000 },
                "gemini_cli": { "ceiling_tokens_override": 12000 }
            })
            .to_string();
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![SURFACE_READSET_OVERRIDES_SETTING_KEY, merged],
            )
            .unwrap();
            conn.execute_batch("COMMIT;").unwrap();
        });

        rx_locked.recv().unwrap();
        reset_surface_readset_override_internal(&store, Some("codex")).unwrap();
        writer.join().unwrap();

        let loaded = agent_surfaces::load_surface_overrides(&store).unwrap();
        assert!(
            !loaded.contains_key("codex"),
            "reset surface must be removed: {loaded:?}"
        );
        assert_eq!(
            loaded.get("gemini_cli").and_then(|c| c.ceiling_tokens_override),
            Some(12_000),
            "concurrent sibling override written under BEGIN IMMEDIATE must be preserved: {loaded:?}"
        );
    }
}
