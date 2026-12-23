//! Declarative Additive Preset-to-Target Bindings, Per-Target Exclusions,
//! Drift Evaluation, Safe Reconcile, Surface Impact Preview & Binding Suggestions
//! (`B-4`, `B-5`, `F9`, `F12`, `F13`).
//!
//! Strictly device-local in SQLite `v12` (`target_preset_bindings` and
//! `target_preset_exclusions`): never written into `.skills-manager/` Git backup.
//!
//! Desired set for any `deployment_targets.id` (`global:*`, `shared:user_agents`,
//! `instance:*`, `project:*`, `linked:*`):
//! `Desired(T) = (⋃_{P ∈ Bound(T)} Effective(P)) \ Excluded(T)`
//!
//! Reconcile is additive by default: deploys `Missing`, undeploys
//! `ExcludedPresent`, preserves `AdHocExtra`, `BlockedDisabled`, and
//! `BlockedForeign` untouched unless `prune_extras: true` is explicitly passed.
//! Desired-state writers, reconcile, and unbind serialize under `RepoLock`
//! before delegating disk writes to `core/target_deploy` (preserving the
//! canonical `RepoLock -> sorted TargetLockLease` lock order via `RepoLock`'s
//! same-thread foreground re-entry, `CODEX-W9-W1-2`).

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::agent_surfaces;
use super::audit_log::AuditDraft;
use super::effective_load::{
    self, EffectiveLoadDeltaDto, EffectiveLoadOptions, EffectiveLoadSimulationInput,
    SimulatedSkillAddition, SimulatedSkillRemoval,
};
use super::error::AppError;
use super::preset_composition::{self, sqlite_table_exists, PresetSummaryRef};
use super::repo_lock::RepoLock;
use super::skill_identity::{self, IdentityCollisionWarningDto};
use super::skill_metadata;
use super::skill_store::{SkillRecord, SkillStore};
use super::target_deploy::{self, TargetDeployOptions, TargetUndeployOptions};
use super::target_registry::{
    self, hermes_profiles, DeploymentRecord, DeploymentTargetRecord, TargetKind,
    SHARED_USER_AGENTS_TARGET_ID,
};

/// One row of `target_preset_bindings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetPresetBindingRecord {
    pub target_id: String,
    pub preset_id: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One row of `target_preset_exclusions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetPresetExclusionRecord {
    pub target_id: String,
    pub skill_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_at: i64,
}

/// Mutually exclusive drift classification for one skill on a deployment target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetSkillDriftStatus {
    /// In `Desired(T)` and actively deployed (`enabled = 1, status = 'ok'`).
    InSync,
    /// In `Desired(T)` and absent on `T` (or recorded `status = 'missing'`).
    Missing,
    /// In `Desired(T)` but currently disabled in `disabled_dir` (`deployments.enabled = 0`).
    BlockedDisabled,
    /// In `Desired(T)` but recorded `status = 'foreign_replaced'`.
    BlockedForeign,
    /// In `Excluded(T)` and currently deployed on `T` (reconcile undeploys it).
    ExcludedPresent,
    /// In `Excluded(T)` and absent on `T` (cleanly honored exclusion; 0 drift).
    ExcludedAbsent,
    /// Actively deployed on `T` outside `Desired(T) ∪ Excluded(T)` (preserved by default).
    AdHocExtra,
}

/// One skill row inside [`TargetPresetDriftReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetPresetDriftSkill {
    pub skill_id: String,
    pub skill_name: String,
    pub status: PresetSkillDriftStatus,
    /// Bounded acyclic provenance chain examples starting at bound preset(s).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supplied_by: Vec<Vec<PresetSummaryRef>>,
    /// Complete, uncapped list of bound preset IDs supplying this skill (`CODEX-W9-W1-13`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supplying_preset_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    /// All active (`enabled = 1, status = 'ok'`) placement IDs on this target (`CODEX-W9-W1-4`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_deployment_ids: Vec<String>,
    /// All active relative paths corresponding 1:1 with `active_deployment_ids`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_relative_paths: Vec<String>,
    /// All active target paths corresponding 1:1 with `active_deployment_ids`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_target_paths: Vec<String>,
}

/// Read-only live drift report for one `deployment_targets.id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetPresetDriftReport {
    pub target_id: String,
    pub target_display_name: String,
    pub target_kind: TargetKind,
    pub target_enabled: bool,
    /// `"online"` | `"offline"`.
    pub reachability: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reachability_reason: Option<String>,
    pub bound_presets: Vec<PresetSummaryRef>,
    pub desired_count: usize,
    pub in_sync_count: usize,
    pub missing_count: usize,
    pub blocked_disabled_count: usize,
    pub blocked_foreign_count: usize,
    pub excluded_present_count: usize,
    pub excluded_absent_count: usize,
    pub ad_hoc_extra_count: usize,
    /// True when at least one skill is `missing`, `excluded_present`,
    /// `blocked_disabled`, or `blocked_foreign`. `ad_hoc_extra` never sets this.
    pub is_drifted: bool,
    pub items: Vec<TargetPresetDriftSkill>,
}

/// Compact preset provenance attached to a skill deployed on a bound target
/// (consumed by Effective Load in Wave 2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSkillProvenance {
    pub preset_names: Vec<String>,
    pub is_ad_hoc_on_bound_target: bool,
}

/// Options controlling `reconcile_target_presets` and `reconcile_all_bound_targets`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetReconcileOptions {
    pub dry_run: bool,
    /// Opt-in: also undeploy `ad_hoc_extra` skills outside `Desired(T)`.
    pub prune_extras: bool,
    /// Opt-in: allow discarding unpushed edits in copy-mode deployments during
    /// excluded or pruned undeployments.
    pub allow_discard_copy_edits: bool,
}

/// One action taken (or blocked/failed) during preset reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetReconcileActionItem {
    pub skill_id: String,
    pub skill_name: String,
    /// `"deploy"` | `"undeploy_excluded"` | `"prune_extra"` | `"blocked_disabled"` |
    /// `"blocked_foreign"` | `"blocked_conflict"` | `"blocked_source_offline"` | `"failed"`.
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// True ONLY when `action == "blocked_conflict"` stems from unpushed copy-mode
    /// edits / local-only files that `allow_discard_copy_edits = true` can discard.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub discardable_copy_edits: bool,
}

/// Outcome of reconciling bound presets on one `deployment_targets.id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetReconcileResult {
    pub ok: bool,
    pub dry_run: bool,
    pub target_id: String,
    pub target_display_name: String,
    /// `"reconciled"` | `"in_sync"` | `"partial"` | `"target_disabled"` | `"target_offline"`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    pub deployed: Vec<TargetReconcileActionItem>,
    pub undeployed: Vec<TargetReconcileActionItem>,
    pub pruned: Vec<TargetReconcileActionItem>,
    pub blocked: Vec<TargetReconcileActionItem>,
    pub failed: Vec<TargetReconcileActionItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identity_warnings: Vec<IdentityCollisionWarningDto>,
}

/// Effective Load delta preview for one affected `AgentSurface`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceImpactPreviewItem {
    pub surface_id: String,
    pub display_name: String,
    pub delta: EffectiveLoadDeltaDto,
}

/// Surface evaluation or simulation failure recorded explicitly instead of being
/// silently omitted from preview results (`CODEX-W9-W1-7`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceImpactErrorItem {
    pub surface_id: String,
    pub display_name: String,
    pub reason: String,
}

/// Full pre-reconcile impact preview for one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetReconcileImpactPreview {
    pub target_id: String,
    /// `"ready"` | `"target_disabled"` | `"target_offline"`.
    pub target_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_status_reason: Option<String>,
    pub drift: TargetPresetDriftReport,
    pub planned_additions: Vec<String>,
    pub planned_removals: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_removal_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_additions: Vec<TargetReconcileActionItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_removals: Vec<TargetReconcileActionItem>,
    pub surface_impacts: Vec<SurfaceImpactPreviewItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub surface_errors: Vec<SurfaceImpactErrorItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identity_warnings: Vec<IdentityCollisionWarningDto>,
}

/// Outcome of `unbind_preset_from_target`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnbindPresetResult {
    pub ok: bool,
    pub dry_run: bool,
    pub target_id: String,
    pub preset_id: String,
    pub keep_deployed: bool,
    pub was_bound: bool,
    /// `"ok"` | `"not_bound"` | `"partial"` | `"target_disabled"` | `"target_offline"`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    /// True when the `target_preset_bindings` row was intentionally kept intact
    /// (on disabled/offline refusal or partial cleanup failure) so retry converges
    /// cleanly (`AGY-W9-W1-2`, `CODEX-W9-W1-5`).
    pub binding_retained: bool,
    pub undeployed_skill_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub undeployed_paths: Vec<String>,
    pub preserved_shared_skill_ids: Vec<String>,
    pub blocked: Vec<TargetReconcileActionItem>,
    pub failed: Vec<TargetReconcileActionItem>,
}

/// One candidate preset binding suggested from current live deployments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuggestedTargetPresetBinding {
    pub target_id: String,
    pub target_display_name: String,
    pub preset_id: String,
    pub preset_name: String,
    pub matched_count: usize,
    pub effective_count: usize,
    pub missing_skill_ids: Vec<String>,
    pub suggested_exclusions: Vec<String>,
    pub coverage_ratio: f64,
}

// ── SQLite CRUD for Bindings & Exclusions ──

pub fn list_target_preset_bindings(
    store: &SkillStore,
    target_id: Option<&str>,
    preset_id: Option<&str>,
) -> Result<Vec<TargetPresetBindingRecord>, AppError> {
    store
        .in_read_transaction(|conn| list_bindings_in_conn(conn, target_id, preset_id))
        .map_err(AppError::db)
}

fn list_bindings_in_conn(
    conn: &Connection,
    target_id: Option<&str>,
    preset_id: Option<&str>,
) -> rusqlite::Result<Vec<TargetPresetBindingRecord>> {
    if !sqlite_table_exists(conn, "target_preset_bindings")? {
        return Ok(Vec::new());
    }
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<TargetPresetBindingRecord> {
        Ok(TargetPresetBindingRecord {
            target_id: row.get(0)?,
            preset_id: row.get(1)?,
            created_at: row.get(2)?,
            updated_at: row.get(3)?,
        })
    };
    match (target_id, preset_id) {
        (Some(tid), Some(pid)) => {
            let mut stmt = conn.prepare(
                "SELECT target_id, preset_id, created_at, updated_at
                 FROM target_preset_bindings
                 WHERE target_id = ?1 AND preset_id = ?2
                 ORDER BY created_at ASC, preset_id ASC",
            )?;
            let rows = stmt.query_map(params![tid, pid], map_row)?;
            rows.collect()
        }
        (Some(tid), None) => {
            let mut stmt = conn.prepare(
                "SELECT target_id, preset_id, created_at, updated_at
                 FROM target_preset_bindings
                 WHERE target_id = ?1
                 ORDER BY created_at ASC, preset_id ASC",
            )?;
            let rows = stmt.query_map(params![tid], map_row)?;
            rows.collect()
        }
        (None, Some(pid)) => {
            let mut stmt = conn.prepare(
                "SELECT target_id, preset_id, created_at, updated_at
                 FROM target_preset_bindings
                 WHERE preset_id = ?1
                 ORDER BY target_id ASC",
            )?;
            let rows = stmt.query_map(params![pid], map_row)?;
            rows.collect()
        }
        (None, None) => {
            let mut stmt = conn.prepare(
                "SELECT target_id, preset_id, created_at, updated_at
                 FROM target_preset_bindings
                 ORDER BY target_id ASC, created_at ASC, preset_id ASC",
            )?;
            let rows = stmt.query_map([], map_row)?;
            rows.collect()
        }
    }
}

pub fn list_target_preset_exclusions(
    store: &SkillStore,
    target_id: Option<&str>,
) -> Result<Vec<TargetPresetExclusionRecord>, AppError> {
    store
        .in_read_transaction(|conn| list_exclusions_in_conn(conn, target_id))
        .map_err(AppError::db)
}

fn list_exclusions_in_conn(
    conn: &Connection,
    target_id: Option<&str>,
) -> rusqlite::Result<Vec<TargetPresetExclusionRecord>> {
    if !sqlite_table_exists(conn, "target_preset_exclusions")? {
        return Ok(Vec::new());
    }
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<TargetPresetExclusionRecord> {
        Ok(TargetPresetExclusionRecord {
            target_id: row.get(0)?,
            skill_id: row.get(1)?,
            reason: row.get(2)?,
            created_at: row.get(3)?,
        })
    };
    match target_id {
        Some(tid) => {
            let mut stmt = conn.prepare(
                "SELECT target_id, skill_id, reason, created_at
                 FROM target_preset_exclusions
                 WHERE target_id = ?1
                 ORDER BY created_at ASC, skill_id ASC",
            )?;
            let rows = stmt.query_map(params![tid], map_row)?;
            rows.collect()
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT target_id, skill_id, reason, created_at
                 FROM target_preset_exclusions
                 ORDER BY target_id ASC, created_at ASC, skill_id ASC",
            )?;
            let rows = stmt.query_map([], map_row)?;
            rows.collect()
        }
    }
}

fn ensure_target_exists_for_binding(
    store: &SkillStore,
    target_id: &str,
) -> Result<DeploymentTargetRecord, AppError> {
    if let Some(target) = store.get_deployment_target(target_id).map_err(AppError::db)? {
        return Ok(target);
    }
    if target_id == SHARED_USER_AGENTS_TARGET_ID {
        return target_registry::ensure_shared_user_agents_target(store)
            .map_err(|err| AppError::io(format!("{err:#}")));
    }
    Err(AppError::not_found(format!(
        "Deployment target not found: {target_id}"
    )))
}

fn ensure_preset_exists(store: &SkillStore, preset_id: &str) -> Result<(), AppError> {
    let exists = store
        .get_all_scenarios()
        .map_err(AppError::db)?
        .iter()
        .any(|s| s.id == preset_id);
    if !exists {
        return Err(AppError::not_found(format!(
            "Preset not found: {preset_id}"
        )));
    }
    Ok(())
}

/// Bind `preset_id` to `target_id` (device-local SQLite only; idempotent).
/// Serialized under `RepoLock` with reconcile/unbind (`CODEX-W9-W1-2`).
pub fn bind_preset_to_target(
    store: &SkillStore,
    target_id: &str,
    preset_id: &str,
) -> Result<TargetPresetBindingRecord, AppError> {
    let _repo_lock = RepoLock::acquire_foreground("bind preset to target")
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    let target = ensure_target_exists_for_binding(store, target_id)?;
    ensure_preset_exists(store, preset_id)?;

    let now = chrono::Utc::now().timestamp_millis();
    store
        .in_write_transaction(|conn| {
            conn.execute(
                "INSERT INTO target_preset_bindings (target_id, preset_id, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?3)
                 ON CONFLICT(target_id, preset_id) DO UPDATE SET updated_at = excluded.updated_at",
                params![target.id, preset_id, now],
            )?;
            conn.query_row(
                "SELECT target_id, preset_id, created_at, updated_at
                 FROM target_preset_bindings
                 WHERE target_id = ?1 AND preset_id = ?2",
                params![target.id, preset_id],
                |row| {
                    Ok(TargetPresetBindingRecord {
                        target_id: row.get(0)?,
                        preset_id: row.get(1)?,
                        created_at: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                },
            )
        })
        .map_err(AppError::db)
}

/// Add or remove a per-target skill exclusion (`"Default minus writing-for-agents"`).
/// Serialized under `RepoLock` with reconcile/unbind (`CODEX-W9-W1-2`).
pub fn set_target_skill_exclusion(
    store: &SkillStore,
    target_id: &str,
    skill_id: &str,
    excluded: bool,
    reason: Option<&str>,
) -> Result<Option<TargetPresetExclusionRecord>, AppError> {
    let _repo_lock = RepoLock::acquire_foreground("set target skill exclusion")
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    let target = ensure_target_exists_for_binding(store, target_id)?;
    if store
        .get_skill_by_id(skill_id)
        .map_err(AppError::db)?
        .is_none()
    {
        return Err(AppError::not_found(format!("Skill not found: {skill_id}")));
    }

    if !excluded {
        store
            .in_write_transaction(|conn| {
                conn.execute(
                    "DELETE FROM target_preset_exclusions WHERE target_id = ?1 AND skill_id = ?2",
                    params![target.id, skill_id],
                )?;
                Ok(())
            })
            .map_err(AppError::db)?;
        return Ok(None);
    }

    let cleaned_reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let now = chrono::Utc::now().timestamp_millis();
    let rec = store
        .in_write_transaction(|conn| {
            conn.execute(
                "INSERT INTO target_preset_exclusions (target_id, skill_id, reason, created_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(target_id, skill_id) DO UPDATE SET reason = excluded.reason",
                params![target.id, skill_id, cleaned_reason, now],
            )?;
            conn.query_row(
                "SELECT target_id, skill_id, reason, created_at
                 FROM target_preset_exclusions
                 WHERE target_id = ?1 AND skill_id = ?2",
                params![target.id, skill_id],
                |row| {
                    Ok(TargetPresetExclusionRecord {
                        target_id: row.get(0)?,
                        skill_id: row.get(1)?,
                        reason: row.get(2)?,
                        created_at: row.get(3)?,
                    })
                },
            )
        })
        .map_err(AppError::db)?;
    Ok(Some(rec))
}

/// Capture device-local `target_preset_exclusions` whose `skill_id` is being
/// remapped (`old_skill_id -> new_skill_id`) before `delete_skill` cascades them
/// away during first-connect clone / pull reindex (`CODEX-W9-W1-20`).
pub(crate) fn capture_remapped_target_exclusions_in_tx(
    store: &SkillStore,
    skill_id_remaps: &HashMap<String, String>,
) -> anyhow::Result<Vec<(String, String, Option<String>, i64)>> {
    store.in_write_transaction(|conn| {
        if !sqlite_table_exists(conn, "target_preset_exclusions")? {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT target_id, skill_id, reason, created_at FROM target_preset_exclusions",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (target_id, old_skill_id, reason, created_at) = row?;
            if let Some(new_skill_id) = skill_id_remaps.get(&old_skill_id) {
                out.push((target_id, new_skill_id.clone(), reason, created_at));
            }
        }
        Ok(out)
    })
}

/// Restore captured device-local `target_preset_exclusions` against surviving
/// skill IDs inside the active reindex transaction (`CODEX-W9-W1-20`).
pub(crate) fn restore_remapped_target_exclusions_in_tx(
    store: &SkillStore,
    rows: &[(String, String, Option<String>, i64)],
) -> anyhow::Result<()> {
    store.in_write_transaction(|conn| {
        if !sqlite_table_exists(conn, "target_preset_exclusions")? {
            return Ok(());
        }
        for (target_id, new_skill_id, reason, created_at) in rows {
            conn.execute(
                "INSERT OR IGNORE INTO target_preset_exclusions (target_id, skill_id, reason, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![target_id, new_skill_id, reason, created_at],
            )?;
        }
        Ok(())
    })
}

/// Capture device-local `target_preset_bindings` whose `preset_id` is being
/// remapped by name (`old_preset_id -> new_preset_id`) before
/// `replace_scenarios_from_metadata` cascades them away (`CODEX-W9-W1-20`).
pub(crate) fn capture_remapped_target_bindings_in_tx(
    store: &SkillStore,
    preset_id_remaps: &HashMap<String, String>,
) -> anyhow::Result<Vec<(String, String, i64, i64)>> {
    store.in_write_transaction(|conn| {
        if !sqlite_table_exists(conn, "target_preset_bindings")? {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT target_id, preset_id, created_at, updated_at FROM target_preset_bindings",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (target_id, old_preset_id, created_at, updated_at) = row?;
            if let Some(new_preset_id) = preset_id_remaps.get(&old_preset_id) {
                out.push((target_id, new_preset_id.clone(), created_at, updated_at));
            }
        }
        Ok(out)
    })
}

/// Restore captured device-local `target_preset_bindings` against surviving
/// preset IDs inside the active reindex transaction (`CODEX-W9-W1-20`).
pub(crate) fn restore_remapped_target_bindings_in_tx(
    store: &SkillStore,
    rows: &[(String, String, i64, i64)],
) -> anyhow::Result<()> {
    store.in_write_transaction(|conn| {
        if !sqlite_table_exists(conn, "target_preset_bindings")? {
            return Ok(());
        }
        for (target_id, new_preset_id, created_at, updated_at) in rows {
            conn.execute(
                "INSERT OR IGNORE INTO target_preset_bindings (target_id, preset_id, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![target_id, new_preset_id, created_at, updated_at],
            )?;
        }
        Ok(())
    })
}

// ── Read-Only Drift & Provenance Evaluation ──

/// Classify lexical non-waking reachability for a deployment target without
/// touching the filesystem or waking stopped WSL distributions.
fn target_non_waking_reachability(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
) -> (String, Option<String>) {
    let effective_dir = skill_identity::effective_target_skills_dir(store, target);
    if effective_dir.trim().is_empty() {
        return ("online".to_string(), None);
    }
    if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(&effective_dir) {
        return ("offline".to_string(), Some(reason));
    }
    ("online".to_string(), None)
}

#[derive(Debug, Clone)]
enum SkillDeploymentBucket<'a> {
    Active(&'a DeploymentRecord),
    ForeignReplaced(&'a DeploymentRecord),
    Disabled(&'a DeploymentRecord),
    Absent,
}

/// Collect all active (`enabled = 1, status = 'ok'`) deployment rows for one
/// `(target_id, skill_id)` in deterministic `(relative_path, id)` order
/// (`CODEX-W9-W1-4`).
fn collect_active_deployments<'a>(rows: &[&'a DeploymentRecord]) -> Vec<&'a DeploymentRecord> {
    let mut active: Vec<&'a DeploymentRecord> = rows
        .iter()
        .copied()
        .filter(|d| d.enabled && d.status == "ok")
        .collect();
    active.sort_by(|a, b| a.relative_path.cmp(&b.relative_path).then_with(|| a.id.cmp(&b.id)));
    active
}

/// Collapse potentially multi-slot / nested-category deployment rows for one
/// `(target_id, skill_id)` into its authoritative deployment bucket.
fn classify_skill_deployments_on_target<'a>(
    rows: &[&'a DeploymentRecord],
) -> SkillDeploymentBucket<'a> {
    let active = collect_active_deployments(rows);
    if let Some(first_active) = active.first().copied() {
        return SkillDeploymentBucket::Active(first_active);
    }
    if let Some(foreign) = rows
        .iter()
        .copied()
        .find(|d| d.status == "foreign_replaced")
    {
        return SkillDeploymentBucket::ForeignReplaced(foreign);
    }
    // Restrict `Disabled` to non-missing rows (`AGY-W9-W1-7`).
    if let Some(disabled) = rows
        .iter()
        .copied()
        .find(|d| !d.enabled && d.status != "missing")
    {
        return SkillDeploymentBucket::Disabled(disabled);
    }
    SkillDeploymentBucket::Absent
}

/// Bulk read-only context shared across multi-target preset drift evaluations
/// (`AGY-W9-W2-7`, `CODEX-W9-W2-8`). Loads scenarios, composition graph, skill
/// names, bindings, exclusions, targets, deployments, and adapter paths once
/// instead of repeating full-table scans per target.
struct PresetDriftBatchContext {
    graph: preset_composition::PresetGraphSnapshot,
    all_presets: HashMap<String, PresetSummaryRef>,
    skill_names: HashMap<String, String>,
    bindings_by_target: HashMap<String, Vec<TargetPresetBindingRecord>>,
    exclusions_by_target: HashMap<String, Vec<TargetPresetExclusionRecord>>,
    targets_by_id: HashMap<String, DeploymentTargetRecord>,
    deployments_by_target: HashMap<String, Vec<DeploymentRecord>>,
    adapter_dirs_by_key: HashMap<String, String>,
}

impl PresetDriftBatchContext {
    fn load(store: &SkillStore) -> Result<Self, AppError> {
        let (
            graph,
            skill_names,
            bindings_by_target,
            exclusions_by_target,
            targets_by_id,
            deployments_by_target,
        ) = store
            .in_read_transaction(|conn| {
                let graph = preset_composition::PresetGraphSnapshot::load_in_conn(conn)?;

                let mut skill_names = HashMap::new();
                if sqlite_table_exists(conn, "skills")? {
                    let mut stmt = conn.prepare_cached("SELECT id, name FROM skills")?;
                    let rows = stmt.query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?;
                    for row in rows {
                        let (id, name) = row?;
                        skill_names.insert(id, name);
                    }
                }

                let mut bindings_by_target: HashMap<String, Vec<TargetPresetBindingRecord>> =
                    HashMap::new();
                for b in list_bindings_in_conn(conn, None, None)? {
                    bindings_by_target
                        .entry(b.target_id.clone())
                        .or_default()
                        .push(b);
                }

                let mut exclusions_by_target: HashMap<String, Vec<TargetPresetExclusionRecord>> =
                    HashMap::new();
                for e in list_exclusions_in_conn(conn, None)? {
                    exclusions_by_target
                        .entry(e.target_id.clone())
                        .or_default()
                        .push(e);
                }

                let mut targets_by_id = HashMap::new();
                if sqlite_table_exists(conn, "deployment_targets")? {
                    for t in target_registry::list_deployment_targets_in_conn(conn)? {
                        targets_by_id.insert(t.id.clone(), t);
                    }
                }

                let mut deployments_by_target: HashMap<String, Vec<DeploymentRecord>> =
                    HashMap::new();
                if sqlite_table_exists(conn, "deployments")? {
                    for d in target_registry::list_all_deployments_in_conn(conn)? {
                        deployments_by_target
                            .entry(d.target_id.clone())
                            .or_default()
                            .push(d);
                    }
                }

                Ok((
                    graph,
                    skill_names,
                    bindings_by_target,
                    exclusions_by_target,
                    targets_by_id,
                    deployments_by_target,
                ))
            })
            .map_err(AppError::db)?;

        let all_presets: HashMap<String, PresetSummaryRef> = graph
            .presets_by_id
            .values()
            .map(|s| {
                (
                    s.id.clone(),
                    PresetSummaryRef {
                        id: s.id.clone(),
                        name: s.name.clone(),
                        icon: s.icon.clone(),
                    },
                )
            })
            .collect();

        let adapter_dirs_by_key: HashMap<String, String> =
            super::tool_adapters::all_tool_adapters(store)
                .into_iter()
                .map(|a| (a.key.clone(), a.skills_dir().to_string_lossy().to_string()))
                .collect();

        Ok(Self {
            graph,
            all_presets,
            skill_names,
            bindings_by_target,
            exclusions_by_target,
            targets_by_id,
            deployments_by_target,
            adapter_dirs_by_key,
        })
    }

    fn effective_target_skills_dir(&self, target: &DeploymentTargetRecord) -> String {
        if target.kind == TargetKind::GlobalAgent
            && target.instance_key.is_none()
            && target.skills_dir.trim().starts_with("global://")
        {
            if let Some(dir) = self.adapter_dirs_by_key.get(&target.agent_key) {
                return dir.clone();
            }
        }
        target.skills_dir.clone()
    }

    fn target_non_waking_reachability(
        &self,
        target: &DeploymentTargetRecord,
    ) -> (String, Option<String>) {
        let effective_dir = self.effective_target_skills_dir(target);
        if effective_dir.trim().is_empty() {
            return ("online".to_string(), None);
        }
        if let Some(reason) = skill_identity::is_offline_or_stopped_wsl_path(&effective_dir) {
            return ("offline".to_string(), Some(reason));
        }
        ("online".to_string(), None)
    }

    fn evaluate_target(
        &self,
        target: &DeploymentTargetRecord,
        policy_override: Option<ProjectedTargetPolicyOverride<'_>>,
    ) -> TargetPresetDriftReport {
        let (reachability, reachability_reason) = self.target_non_waking_reachability(target);
        let bound_preset_ids: Vec<String> = match policy_override {
            Some(ov) => ov.bound_preset_ids.to_vec(),
            None => self
                .bindings_by_target
                .get(&target.id)
                .map(|rows| rows.iter().map(|b| b.preset_id.clone()).collect())
                .unwrap_or_default(),
        };
        let bound_presets: Vec<PresetSummaryRef> = bound_preset_ids
            .iter()
            .filter_map(|pid| self.all_presets.get(pid).cloned())
            .collect();

        let union = self.graph.resolve_union(&bound_preset_ids);
        let exclusion_map: HashMap<String, Option<String>> = match policy_override {
            Some(ov) => ov
                .exclusions
                .iter()
                .map(|(sid, reason)| (sid.clone(), reason.clone()))
                .collect(),
            None => self
                .exclusions_by_target
                .get(&target.id)
                .map(|rows| {
                    rows.iter()
                        .map(|e| (e.skill_id.clone(), e.reason.clone()))
                        .collect()
                })
                .unwrap_or_default(),
        };

        let deployments = self
            .deployments_by_target
            .get(&target.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        evaluate_drift_with_inputs(
            target,
            reachability,
            reachability_reason,
            bound_presets,
            &union,
            &exclusion_map,
            &self.skill_names,
            deployments,
        )
    }
}

/// Optional in-memory policy override for zero-footprint dry-run reconcile
/// previews on `bind`/`exclude`/`unexclude --sync --dry-run` (`CODEX-W9-W2-10`).
#[derive(Clone, Copy)]
struct ProjectedTargetPolicyOverride<'a> {
    bound_preset_ids: &'a [String],
    exclusions: &'a [(String, Option<String>)],
}

/// Pure SQLite read-only drift evaluation for one `deployment_targets.id`.
/// Performs zero disk I/O and never wakes stopped WSL distros.
pub fn evaluate_target_preset_drift(
    store: &SkillStore,
    target_id: &str,
) -> Result<TargetPresetDriftReport, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let target = store
            .get_deployment_target(target_id)
            .map_err(AppError::db)?
            .ok_or_else(|| {
                AppError::not_found(format!("Deployment target not found: {target_id}"))
            })?;
        evaluate_drift_for_target_record(store, &target, None)
    })
}

/// Pure SQLite read-only drift evaluation across every target that has at least
/// one bound preset (ordered deterministically by `target_id`), sharing a single
/// bulk snapshot (`AGY-W9-W2-7`, `CODEX-W9-W2-8`). Targets holding only dormant
/// exclusions with zero bound presets are omitted (`CODEX-W9-W1-3`).
pub fn evaluate_all_target_preset_drifts(
    store: &SkillStore,
) -> Result<Vec<TargetPresetDriftReport>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let ctx = PresetDriftBatchContext::load(store)?;
        let target_ids: BTreeSet<String> = ctx.bindings_by_target.keys().cloned().collect();

        let mut reports = Vec::with_capacity(target_ids.len());
        for tid in target_ids {
            if let Some(target) = ctx.targets_by_id.get(&tid) {
                reports.push(ctx.evaluate_target(target, None));
            }
        }
        Ok(reports)
    })
}

/// Pure SQLite read-only drift evaluation for a specific ordered list of
/// `target_ids`, sharing one bulk snapshot (`AGY-W9-W2-7`, `CODEX-W9-W2-8`).
/// Returns `NotFound` if any requested `target_id` does not exist.
pub fn evaluate_target_preset_drifts_for_targets(
    store: &SkillStore,
    target_ids: &[String],
) -> Result<Vec<TargetPresetDriftReport>, AppError> {
    if target_ids.is_empty() {
        return Ok(Vec::new());
    }
    hermes_profiles::with_wsl_probe_pass(|| {
        let ctx = PresetDriftBatchContext::load(store)?;
        let mut reports = Vec::with_capacity(target_ids.len());
        for tid in target_ids {
            let target = ctx.targets_by_id.get(tid).ok_or_else(|| {
                AppError::not_found(format!("Deployment target not found: {tid}"))
            })?;
            reports.push(ctx.evaluate_target(target, None));
        }
        Ok(reports)
    })
}

/// Fast SQLite-only lookup returning preset provenance for every skill deployed
/// on `target_id` (consumed by Effective Load in Wave 2 with zero disk I/O).
/// Uses complete uncapped supplying root IDs (`CODEX-W9-W1-13`) and ignores
/// dormant exclusions (`AGY-W9-W2-5`, `CODEX-W9-W2-9`).
pub fn preset_provenance_for_target_skills(
    store: &SkillStore,
    target_id: &str,
) -> Result<HashMap<String, TargetSkillProvenance>, AppError> {
    let bindings = list_target_preset_bindings(store, Some(target_id), None)?;
    if bindings.is_empty() {
        return Ok(HashMap::new());
    }
    let preset_name_by_id: HashMap<String, String> = store
        .get_all_scenarios()
        .map_err(AppError::db)?
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect();
    let preset_ids: Vec<String> = bindings.iter().map(|b| b.preset_id.clone()).collect();
    let union = preset_composition::resolve_presets_union_with_provenance(store, &preset_ids)?;
    let exclusions: HashSet<String> = list_target_preset_exclusions(store, Some(target_id))?
        .into_iter()
        .map(|e| e.skill_id)
        .filter(|sid| union.supplying_root_preset_ids_by_skill.contains_key(sid))
        .collect();
    let deployments = store
        .list_deployments_for_target(target_id)
        .map_err(AppError::db)?;

    let mut result = HashMap::new();
    for dep in deployments {
        if !dep.enabled || dep.status != "ok" {
            continue;
        }
        if exclusions.contains(&dep.skill_id) {
            continue;
        }
        if let Some(root_ids) = union.supplying_root_preset_ids_by_skill.get(&dep.skill_id) {
            let mut names: Vec<String> = root_ids
                .iter()
                .map(|id| {
                    preset_name_by_id
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| id.clone())
                })
                .collect();
            names.sort();
            names.dedup();
            result.insert(
                dep.skill_id,
                TargetSkillProvenance {
                    preset_names: names,
                    is_ad_hoc_on_bound_target: false,
                },
            );
        } else {
            result.insert(
                dep.skill_id,
                TargetSkillProvenance {
                    preset_names: Vec::new(),
                    is_ad_hoc_on_bound_target: true,
                },
            );
        }
    }
    Ok(result)
}

/// Batch in-memory preset provenance snapshot for all bound targets, loaded in
/// a single read transaction by `effective_load::EvalStoreSnapshot::load` with
/// zero extra disk I/O and pre-`v12` read-only compatibility.
#[derive(Debug, Clone, Default)]
pub(crate) struct TargetPresetProvenanceSnapshot {
    pub bound_target_ids: HashSet<String>,
    /// `target_id -> skill_id -> (bound_preset_ids, bound_preset_display_names)`
    pub supplied_by_target: HashMap<String, HashMap<String, (Vec<String>, Vec<String>)>>,
    /// `target_id -> ACTIVE excluded skill_ids` (intersected with the target's
    /// bound preset union so dormant exclusions never suppress `is_ad_hoc_on_bound_target`,
    /// matching `evaluate_drift_for_target_record` — `AGY-W9-W2-5`, `CODEX-W9-W2-9`).
    pub excluded_by_target: HashMap<String, HashSet<String>>,
}

pub(crate) fn load_all_target_preset_provenance_in_conn(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<TargetPresetProvenanceSnapshot> {
    if !sqlite_table_exists(conn, "target_preset_bindings")? {
        return Ok(TargetPresetProvenanceSnapshot::default());
    }

    let mut bindings_by_target: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT target_id, preset_id
             FROM target_preset_bindings
             ORDER BY target_id ASC, created_at ASC, preset_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (tid, pid) = row?;
            bindings_by_target.entry(tid).or_default().push(pid);
        }
    }

    if bindings_by_target.is_empty() {
        return Ok(TargetPresetProvenanceSnapshot::default());
    }

    let mut raw_excluded_by_target: HashMap<String, HashSet<String>> = HashMap::new();
    if sqlite_table_exists(conn, "target_preset_exclusions")? {
        let mut stmt = conn.prepare_cached(
            "SELECT target_id, skill_id FROM target_preset_exclusions",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (tid, sid) = row?;
            raw_excluded_by_target.entry(tid).or_default().insert(sid);
        }
    }

    let graph = preset_composition::PresetGraphSnapshot::load_in_conn(conn)?;
    let mut bound_target_ids = HashSet::with_capacity(bindings_by_target.len());
    let mut supplied_by_target: HashMap<String, HashMap<String, (Vec<String>, Vec<String>)>> =
        HashMap::with_capacity(bindings_by_target.len());
    let mut active_excluded_by_target: HashMap<String, HashSet<String>> = HashMap::new();

    for (tid, preset_ids) in bindings_by_target {
        bound_target_ids.insert(tid.clone());
        let union = graph.resolve_union(&preset_ids);
        let raw_excluded = raw_excluded_by_target.get(&tid);
        let mut active_excluded = HashSet::new();
        let mut per_skill: HashMap<String, (Vec<String>, Vec<String>)> =
            HashMap::with_capacity(union.supplying_root_preset_ids_by_skill.len());
        for (skill_id, root_ids) in union.supplying_root_preset_ids_by_skill {
            if raw_excluded.is_some_and(|set| set.contains(&skill_id)) {
                active_excluded.insert(skill_id);
                continue;
            }
            let mut names: Vec<String> = root_ids
                .iter()
                .map(|id| graph.display_name(id).to_string())
                .collect();
            names.sort();
            names.dedup();
            per_skill.insert(skill_id, (root_ids, names));
        }
        if !active_excluded.is_empty() {
            active_excluded_by_target.insert(tid.clone(), active_excluded);
        }
        supplied_by_target.insert(tid, per_skill);
    }

    Ok(TargetPresetProvenanceSnapshot {
        bound_target_ids,
        supplied_by_target,
        excluded_by_target: active_excluded_by_target,
    })
}

fn evaluate_drift_for_target_record(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
    policy_override: Option<ProjectedTargetPolicyOverride<'_>>,
) -> Result<TargetPresetDriftReport, AppError> {
    let (reachability, reachability_reason) = target_non_waking_reachability(store, target);
    let bound_preset_ids: Vec<String> = match policy_override {
        Some(ov) => ov.bound_preset_ids.to_vec(),
        None => list_target_preset_bindings(store, Some(&target.id), None)?
            .into_iter()
            .map(|b| b.preset_id)
            .collect(),
    };
    let exclusion_map: HashMap<String, Option<String>> = match policy_override {
        Some(ov) => ov
            .exclusions
            .iter()
            .map(|(sid, reason)| (sid.clone(), reason.clone()))
            .collect(),
        None => list_target_preset_exclusions(store, Some(&target.id))?
            .into_iter()
            .map(|e| (e.skill_id, e.reason))
            .collect(),
    };

    let (graph, skill_names, deployments) = store
        .in_read_transaction(|conn| {
            let graph = preset_composition::PresetGraphSnapshot::load_in_conn(conn)?;
            let mut skill_names = HashMap::new();
            let mut stmt = conn.prepare_cached("SELECT id, name FROM skills")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, name) = row?;
                skill_names.insert(id, name);
            }
            let deployments =
                target_registry::list_deployments_for_target_in_conn(conn, &target.id)?;
            Ok((graph, skill_names, deployments))
        })
        .map_err(AppError::db)?;

    let bound_presets: Vec<PresetSummaryRef> = bound_preset_ids
        .iter()
        .filter_map(|pid| {
            graph.presets_by_id.get(pid).map(|s| PresetSummaryRef {
                id: s.id.clone(),
                name: s.name.clone(),
                icon: s.icon.clone(),
            })
        })
        .collect();
    let union = graph.resolve_union(&bound_preset_ids);

    Ok(evaluate_drift_with_inputs(
        target,
        reachability,
        reachability_reason,
        bound_presets,
        &union,
        &exclusion_map,
        &skill_names,
        &deployments,
    ))
}

#[allow(clippy::too_many_arguments)]
fn evaluate_drift_with_inputs(
    target: &DeploymentTargetRecord,
    reachability: String,
    reachability_reason: Option<String>,
    bound_presets: Vec<PresetSummaryRef>,
    union: &preset_composition::PresetUnionProvenance,
    exclusion_map: &HashMap<String, Option<String>>,
    skill_names: &HashMap<String, String>,
    deployments: &[DeploymentRecord],
) -> TargetPresetDriftReport {
    let mut deps_by_skill: HashMap<&str, Vec<&DeploymentRecord>> = HashMap::new();
    for dep in deployments {
        deps_by_skill
            .entry(dep.skill_id.as_str())
            .or_default()
            .push(dep);
    }

    let mut relevant_skills: Vec<String> = Vec::new();
    let mut seen_relevant: HashSet<String> = HashSet::new();
    for sid in &union.effective_skill_ids {
        if seen_relevant.insert(sid.clone()) {
            relevant_skills.push(sid.clone());
        }
    }
    let mut extra_skill_ids: Vec<String> = deps_by_skill
        .keys()
        .filter(|sid| !seen_relevant.contains(**sid))
        .map(|sid| (*sid).to_string())
        .collect();
    extra_skill_ids.sort();
    for sid in extra_skill_ids {
        seen_relevant.insert(sid.clone());
        relevant_skills.push(sid);
    }

    let mut items = Vec::new();
    let mut desired_count = 0usize;
    let mut in_sync_count = 0usize;
    let mut missing_count = 0usize;
    let mut blocked_disabled_count = 0usize;
    let mut blocked_foreign_count = 0usize;
    let mut excluded_present_count = 0usize;
    let mut excluded_absent_count = 0usize;
    let mut ad_hoc_extra_count = 0usize;

    for skill_id in relevant_skills {
        let supplied_by = union
            .skill_sources
            .get(&skill_id)
            .cloned()
            .unwrap_or_default();
        let supplying_preset_ids = union
            .supplying_root_preset_ids_by_skill
            .get(&skill_id)
            .cloned()
            .unwrap_or_default();
        let is_in_union = !supplying_preset_ids.is_empty();
        // Exclusions apply ONLY while at least one bound preset supplies the
        // skill; otherwise they remain dormant (`CODEX-W9-W1-3`).
        let is_active_exclusion = is_in_union && exclusion_map.contains_key(&skill_id);
        let exclusion_reason = if is_active_exclusion {
            exclusion_map.get(&skill_id).cloned().flatten()
        } else {
            None
        };
        let rows = deps_by_skill
            .get(skill_id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let active_rows = collect_active_deployments(rows);
        let bucket = classify_skill_deployments_on_target(rows);

        let (status, dep_opt): (PresetSkillDriftStatus, Option<&DeploymentRecord>) =
            if is_active_exclusion {
                // Only active placements are removed for excluded skills; disabled
                // copies in `disabled_dir` and foreign slots stay protected (`CODEX-W9-W1-4`).
                match bucket {
                    SkillDeploymentBucket::Active(dep) => {
                        excluded_present_count += 1;
                        (PresetSkillDriftStatus::ExcludedPresent, Some(dep))
                    }
                    SkillDeploymentBucket::Disabled(dep) => {
                        excluded_absent_count += 1;
                        (PresetSkillDriftStatus::ExcludedAbsent, Some(dep))
                    }
                    SkillDeploymentBucket::ForeignReplaced(dep) => {
                        excluded_absent_count += 1;
                        (PresetSkillDriftStatus::ExcludedAbsent, Some(dep))
                    }
                    SkillDeploymentBucket::Absent => {
                        excluded_absent_count += 1;
                        (PresetSkillDriftStatus::ExcludedAbsent, None)
                    }
                }
            } else if is_in_union {
                desired_count += 1;
                match bucket {
                    SkillDeploymentBucket::Active(dep) => {
                        in_sync_count += 1;
                        (PresetSkillDriftStatus::InSync, Some(dep))
                    }
                    SkillDeploymentBucket::ForeignReplaced(dep) => {
                        blocked_foreign_count += 1;
                        (PresetSkillDriftStatus::BlockedForeign, Some(dep))
                    }
                    SkillDeploymentBucket::Disabled(dep) => {
                        blocked_disabled_count += 1;
                        (PresetSkillDriftStatus::BlockedDisabled, Some(dep))
                    }
                    SkillDeploymentBucket::Absent => {
                        missing_count += 1;
                        (PresetSkillDriftStatus::Missing, None)
                    }
                }
            } else {
                // Outside the bound union (including dormant exclusions): only
                // active deployed rows count as ad-hoc extras.
                match bucket {
                    SkillDeploymentBucket::Active(dep) => {
                        ad_hoc_extra_count += 1;
                        (PresetSkillDriftStatus::AdHocExtra, Some(dep))
                    }
                    _ => continue,
                }
            };

        let skill_name = skill_names
            .get(&skill_id)
            .cloned()
            .unwrap_or_else(|| skill_id.clone());
        let active_deployment_ids: Vec<String> = active_rows.iter().map(|d| d.id.clone()).collect();
        let active_relative_paths: Vec<String> = active_rows
            .iter()
            .map(|d| d.relative_path.clone())
            .collect();
        let active_target_paths: Vec<String> = active_rows
            .iter()
            .map(|d| d.target_path.clone())
            .collect();

        items.push(TargetPresetDriftSkill {
            skill_id,
            skill_name,
            status,
            supplied_by,
            supplying_preset_ids,
            exclusion_reason,
            deployment_id: dep_opt.map(|d| d.id.clone()),
            target_path: dep_opt.map(|d| d.target_path.clone()),
            active_deployment_ids,
            active_relative_paths,
            active_target_paths,
        });
    }

    let is_drifted = missing_count > 0
        || excluded_present_count > 0
        || blocked_disabled_count > 0
        || blocked_foreign_count > 0;

    TargetPresetDriftReport {
        target_id: target.id.clone(),
        target_display_name: target.display_name.clone(),
        target_kind: target.kind,
        target_enabled: target.enabled,
        reachability,
        reachability_reason,
        bound_presets,
        desired_count,
        in_sync_count,
        missing_count,
        blocked_disabled_count,
        blocked_foreign_count,
        excluded_present_count,
        excluded_absent_count,
        ad_hoc_extra_count,
        is_drifted,
        items,
    }
}

// ── Pre-Reconcile Effective Load Surface Impact Preview ──

/// Resolve whether `surface` reads `target` in the target's project context
/// (`AGY-W9-W1-1`, `CODEX-W9-W1-6`).
fn surface_reads_target_in_context(
    store: &SkillStore,
    surface: &agent_surfaces::AgentSurfaceSpec,
    target: &DeploymentTargetRecord,
    norm_target_dir: &str,
    project_root: Option<&Path>,
) -> bool {
    surface.read_roots.iter().any(|root| {
        if root.target_id.as_deref() == Some(target.id.as_str()) {
            return true;
        }
        if norm_target_dir.is_empty() {
            return false;
        }
        let resolved: Option<String> = root
            .resolved_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty() && !p.starts_with("global://"))
            .map(str::to_string)
            .or_else(|| {
                agent_surfaces::resolve_surface_root_path(store, &root.root, project_root)
                    .map(|p| p.to_string_lossy().to_string())
            });
        resolved.is_some_and(|p| target_registry::normalize_platform_dir_key(&p) == norm_target_dir)
    })
}

/// Preview the Effective Load impact (token delta, new shadows, duplicates,
/// name collisions) and projected target identity warnings before reconciling
/// `target_id`.
///
/// Preflights both removals (slot-exact, copy-edit safe) and additions
/// (non-waking source validation + shared `batch_deploy_to_target` dry-run),
/// resolves project-relative surface roots in project context, and reports
/// blocked/offline/surface-error states explicitly (`AGY-W9-W1-1`,
/// `CODEX-W9-W1-6`, `CODEX-W9-W1-7`, `CODEX-W9-W1-8`, `CODEX-W9-W1-16`).
pub fn preview_target_reconcile_impact(
    store: &SkillStore,
    target_id: &str,
    prune_extras: bool,
) -> Result<TargetReconcileImpactPreview, AppError> {
    preview_target_reconcile_impact_with_options(store, target_id, prune_extras, true)
}

/// Unified pre-reconcile preview used by both lightweight previews
/// (`include_surface_impact = false`) and full Effective Load surface impact
/// previews (`include_surface_impact = true`), guaranteeing identical
/// non-waking source checks, physical-only `planned_removal_paths`, and
/// `blocked_additions`/`blocked_removals` classification (`AGY-W9-W2-2`,
/// `CODEX-W9-W2-6`).
pub fn preview_target_reconcile_impact_with_options(
    store: &SkillStore,
    target_id: &str,
    prune_extras: bool,
    include_surface_impact: bool,
) -> Result<TargetReconcileImpactPreview, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            preview_target_reconcile_impact_with_options_in_pass(
                store,
                target_id,
                prune_extras,
                include_surface_impact,
            )
        })
    })
}

fn preview_target_reconcile_impact_with_options_in_pass(
    store: &SkillStore,
    target_id: &str,
    prune_extras: bool,
    include_surface_impact: bool,
) -> Result<TargetReconcileImpactPreview, AppError> {
    let target = store
        .get_deployment_target(target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {target_id}")))?;
    let drift = evaluate_drift_for_target_record(store, &target, None)?;

    if !target.enabled {
        return Ok(TargetReconcileImpactPreview {
            target_id: target.id,
            target_status: "target_disabled".to_string(),
            target_status_reason: Some("Deployment target is disabled".to_string()),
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

    if drift.reachability == "offline" {
        return Ok(TargetReconcileImpactPreview {
            target_id: target.id,
            target_status: "target_offline".to_string(),
            target_status_reason: drift
                .reachability_reason
                .clone()
                .or_else(|| Some("Target is offline or stopped WSL distro".to_string())),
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

    let skills_by_id: HashMap<String, SkillRecord> = store
        .get_all_skills()
        .map_err(AppError::db)?
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();

    // 1. Preflight slot-exact active removals FIRST (`CODEX-W9-W1-4`, `CODEX-W9-W1-7`).
    let mut planned_removals: Vec<String> = Vec::new();
    let mut planned_removal_seen: HashSet<String> = HashSet::new();
    let mut planned_removal_paths: Vec<String> = Vec::new();
    let mut projected_releases: Vec<target_deploy::ProjectedSlotRelease> = Vec::new();
    let mut removal_slots_for_sim: Vec<(String, String)> = Vec::new(); // (skill_id, relative_path)
    let mut blocked_removals: Vec<TargetReconcileActionItem> = Vec::new();

    for item in drift.items.iter().filter(|i| {
        i.status == PresetSkillDriftStatus::ExcludedPresent
            || (prune_extras && i.status == PresetSkillDriftStatus::AdHocExtra)
    }) {
        for idx in 0..item.active_deployment_ids.len() {
            let dep_id = &item.active_deployment_ids[idx];
            let rel_path = item
                .active_relative_paths
                .get(idx)
                .cloned()
                .unwrap_or_default();
            let tgt_path = item.active_target_paths.get(idx).cloned();
            match target_deploy::undeploy_deployments_from_target(
                store,
                &item.skill_id,
                &target.id,
                std::slice::from_ref(dep_id),
                TargetUndeployOptions {
                    dry_run: true,
                    allow_discard_unpushed_copy_edits: false,
                },
            ) {
                Ok(outcome) => {
                    if outcome.changed {
                        if planned_removal_seen.insert(item.skill_id.clone()) {
                            planned_removals.push(item.skill_id.clone());
                        }
                        let resolved_path = outcome.target_path.or(tgt_path);
                        // Separate DB-row release from physical disk removal so
                        // stale active rows whose disk slot is already absent
                        // release their DB slot in Phase 2 dry-run planning
                        // while genuine surviving readers on disk are never
                        // misclassified as `TargetState::Absent` (`CODEX-W9-W1-7`).
                        if outcome.removed_db_record || outcome.removed_from_disk {
                            projected_releases.push(target_deploy::ProjectedSlotRelease {
                                deployment_id: dep_id.clone(),
                                target_path: resolved_path.clone().unwrap_or_default(),
                                physical_removed: outcome.removed_from_disk,
                            });
                        }
                        // Only project physical path removal and Effective Load
                        // delta when dry-run undeploy will actually remove the
                        // on-disk entry (`removed_from_disk == true`).
                        if outcome.removed_from_disk {
                            if let Some(p) = resolved_path {
                                planned_removal_paths.push(p);
                            }
                            let sim_rel = outcome
                                .relative_path
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(rel_path);
                            removal_slots_for_sim.push((item.skill_id.clone(), sim_rel));
                        }
                    }
                }
                Err(err) => {
                    let is_conflict = matches!(err.kind, super::error::ErrorKind::TargetConflict);
                    let action = if is_conflict {
                        "blocked_conflict"
                    } else {
                        "failed"
                    };
                    let discardable_copy_edits = err.is_discardable_copy_edit_conflict();
                    blocked_removals.push(TargetReconcileActionItem {
                        skill_id: item.skill_id.clone(),
                        skill_name: item.skill_name.clone(),
                        action: action.to_string(),
                        deployment_id: Some(dep_id.clone()),
                        relative_path: (!rel_path.is_empty()).then_some(rel_path),
                        target_path: tgt_path,
                        message: Some(err.message),
                        discardable_copy_edits,
                    });
                }
            }
        }
    }

    // 2. Non-waking source validation BEFORE any metadata I/O (`CODEX-W9-W1-16`),
    //    followed by shared batch dry-run preflight (`CODEX-W9-W1-7`, `CODEX-W9-W1-8`).
    let missing_items: Vec<&TargetPresetDriftSkill> = drift
        .items
        .iter()
        .filter(|i| i.status == PresetSkillDriftStatus::Missing)
        .collect();
    let mut blocked_additions: Vec<TargetReconcileActionItem> = Vec::new();
    let mut reachable_missing_ids: Vec<String> = Vec::new();
    let mut validated_source_paths: HashMap<String, PathBuf> = HashMap::new();

    for item in &missing_items {
        let Some(skill) = skills_by_id.get(&item.skill_id) else {
            blocked_additions.push(TargetReconcileActionItem {
                skill_id: item.skill_id.clone(),
                skill_name: item.skill_name.clone(),
                action: "failed".to_string(),
                deployment_id: None,
                relative_path: None,
                target_path: None,
                message: Some(format!("Skill record not found: {}", item.skill_id)),
                discardable_copy_edits: false,
            });
            continue;
        };
        match skill_identity::resolve_path_non_waking(Path::new(&skill.central_path), true, false) {
            skill_identity::NonWakingPathStatus::Resolved {
                resolved_path,
                is_dir: true,
                ..
            } => {
                validated_source_paths.insert(item.skill_id.clone(), resolved_path);
                reachable_missing_ids.push(item.skill_id.clone());
            }
            skill_identity::NonWakingPathStatus::UnavailableOffline { reason } => {
                blocked_additions.push(TargetReconcileActionItem {
                    skill_id: item.skill_id.clone(),
                    skill_name: item.skill_name.clone(),
                    action: "blocked_source_offline".to_string(),
                    deployment_id: None,
                    relative_path: None,
                    target_path: None,
                    message: Some(reason),
                    discardable_copy_edits: false,
                });
            }
            skill_identity::NonWakingPathStatus::IoError(reason) => {
                blocked_additions.push(TargetReconcileActionItem {
                    skill_id: item.skill_id.clone(),
                    skill_name: item.skill_name.clone(),
                    action: "blocked_source_offline".to_string(),
                    deployment_id: None,
                    relative_path: None,
                    target_path: None,
                    message: Some(reason),
                    discardable_copy_edits: false,
                });
            }
            skill_identity::NonWakingPathStatus::Resolved { is_dir: false, .. }
            | skill_identity::NonWakingPathStatus::MissingTail { .. }
            | skill_identity::NonWakingPathStatus::Broken { .. }
            | skill_identity::NonWakingPathStatus::HopLimitOrLoop { .. } => {
                blocked_additions.push(TargetReconcileActionItem {
                    skill_id: item.skill_id.clone(),
                    skill_name: item.skill_name.clone(),
                    action: "blocked_source_offline".to_string(),
                    deployment_id: None,
                    relative_path: None,
                    target_path: None,
                    message: Some(format!(
                        "Skill source directory is missing or invalid: {}",
                        skill.central_path
                    )),
                    discardable_copy_edits: false,
                });
            }
        }
    }

    let mut planned_additions: Vec<String> = Vec::new();
    let mut identity_warnings: Vec<IdentityCollisionWarningDto> = Vec::new();
    let mut deploy_rel_by_skill: HashMap<String, String> = HashMap::new();

    if !reachable_missing_ids.is_empty() {
        match target_deploy::batch_deploy_to_target_with_projected_releases(
            store,
            &reachable_missing_ids,
            &target.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
            &projected_releases,
        ) {
            Ok(batch) => {
                for dep in batch.deployed {
                    identity_warnings.extend(dep.identity_warnings);
                    deploy_rel_by_skill.insert(dep.skill_id.clone(), dep.relative_path);
                    planned_additions.push(dep.skill_id);
                }
                for fail in batch.failed {
                    let skill_name = skills_by_id
                        .get(&fail.skill_id)
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| fail.skill_id.clone());
                    let action = if fail.error_kind == "target_conflict" {
                        "blocked_conflict"
                    } else {
                        "failed"
                    };
                    blocked_additions.push(TargetReconcileActionItem {
                        skill_id: fail.skill_id,
                        skill_name,
                        action: action.to_string(),
                        deployment_id: None,
                        relative_path: None,
                        target_path: None,
                        message: Some(fail.message),
                        discardable_copy_edits: false,
                    });
                }
            }
            Err(err) => {
                for sid in reachable_missing_ids {
                    let skill_name = skills_by_id
                        .get(&sid)
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| sid.clone());
                    blocked_additions.push(TargetReconcileActionItem {
                        skill_id: sid,
                        skill_name,
                        action: "failed".to_string(),
                        deployment_id: None,
                        relative_path: None,
                        target_path: None,
                        message: Some(err.message.clone()),
                        discardable_copy_edits: false,
                    });
                }
            }
        }
    }

    let mut surface_impacts = Vec::new();
    let mut surface_errors = Vec::new();

    if include_surface_impact {
        // Parse metadata ONLY for validated, preflight-passing additions (`CODEX-W9-W1-16`).
        let mut parsed_additions: Vec<(&SkillRecord, String, Option<String>, usize, bool)> =
            Vec::with_capacity(planned_additions.len());
        for sid in &planned_additions {
            let Some(skill) = skills_by_id.get(sid) else {
                continue;
            };
            let Some(resolved_central) = validated_source_paths.get(sid) else {
                continue;
            };
            let slug = deploy_rel_by_skill
                .get(sid)
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    skill_identity::folder_slug_from_path(&skill.central_path, &skill.name)
                });
            let parsed = skill_metadata::parse_skill_md(resolved_central);
            let frontmatter_name = parsed
                .name
                .filter(|n| !n.trim().is_empty())
                .or_else(|| Some(skill.name.clone()));
            let description_len = parsed
                .description
                .as_deref()
                .or(skill.description.as_deref())
                .map(|d| d.trim().chars().count())
                .unwrap_or(0);
            parsed_additions.push((
                skill,
                slug,
                frontmatter_name,
                description_len,
                parsed.disable_model_invocation,
            ));
        }

        let effective_dir = skill_identity::effective_target_skills_dir(store, &target);
        let norm_target_dir = target_registry::normalize_platform_dir_key(&effective_dir);
        let project_root: Option<PathBuf> = target.project_id.as_deref().and_then(|pid| {
            store
                .get_all_projects()
                .ok()
                .and_then(|projects| projects.into_iter().find(|p| p.id == pid))
                .map(|p| PathBuf::from(p.path))
        });

        let eval_opts = EffectiveLoadOptions {
            project_id: target.project_id.clone(),
            include_vendor_tiers: true,
        };
        let all_surfaces = agent_surfaces::list_agent_surfaces(store, true)
            .map_err(|err| AppError::internal(format!("{err:#}")))?;

        for surface in all_surfaces {
            if !surface_reads_target_in_context(
                store,
                &surface,
                &target,
                &norm_target_dir,
                project_root.as_deref(),
            ) {
                continue;
            }
            let base =
                match effective_load::evaluate_surface(store, &surface.surface_id, &eval_opts) {
                    Ok(report) => report,
                    Err(err) => {
                        surface_errors.push(SurfaceImpactErrorItem {
                            surface_id: surface.surface_id,
                            display_name: surface.display_name,
                            reason: err.message,
                        });
                        continue;
                    }
                };

            let matched_root = base.roots.iter().find(|r| {
                r.target_id.as_deref() == Some(target.id.as_str())
                    || (!norm_target_dir.is_empty()
                        && r.path.as_deref().is_some_and(|p| {
                            target_registry::normalize_platform_dir_key(p) == norm_target_dir
                        }))
            });

            if let Some(root) = matched_root {
                if let Some(ref skip) = root.skip_reason {
                    surface_errors.push(SurfaceImpactErrorItem {
                        surface_id: surface.surface_id,
                        display_name: surface.display_name,
                        reason: format!(
                            "Root '{}' unavailable ({}): {}",
                            root.label, skip.kind, skip.message
                        ),
                    });
                    continue;
                }
            }

            let sim_target_id = match matched_root {
                Some(r) => r.target_id.clone(),
                None => Some(target.id.clone()),
            };
            let sim_root_path = matched_root
                .and_then(|r| r.path.clone())
                .or_else(|| (!effective_dir.is_empty()).then(|| effective_dir.clone()));

            let additions_sim: Vec<SimulatedSkillAddition> = parsed_additions
                .iter()
                .map(
                    |(skill, slug, fm_name, desc_len, dmi)| SimulatedSkillAddition {
                        target_id: sim_target_id.clone(),
                        root_path: sim_root_path.clone(),
                        skill_id: Some(skill.id.clone()),
                        slug: slug.clone(),
                        frontmatter_name: fm_name.clone(),
                        description_len: *desc_len,
                        disable_model_invocation: *dmi,
                    },
                )
                .collect();

            // Scope each simulated removal strictly to the selected target root
            // (`sim_target_id` + `sim_root_path`) so multi-root surfaces carrying
            // the same skill on multiple roots never pick an entry from another root
            // (`CODEX-W9-W1-6`).
            let removals_sim: Vec<SimulatedSkillRemoval> = removal_slots_for_sim
                .iter()
                .map(|(sid, rel)| {
                    let slug_or_id = if !rel.is_empty() {
                        rel.clone()
                    } else {
                        sid.clone()
                    };
                    SimulatedSkillRemoval {
                        target_id: sim_target_id.clone(),
                        root_path: sim_root_path.clone(),
                        slug_or_skill_id: slug_or_id,
                    }
                })
                .collect();

            let sim_input = EffectiveLoadSimulationInput {
                additions: additions_sim,
                removals: removals_sim,
            };
            match effective_load::preview_surface_with_delta(&base, &sim_input) {
                Ok(delta) => surface_impacts.push(SurfaceImpactPreviewItem {
                    surface_id: surface.surface_id,
                    display_name: surface.display_name,
                    delta,
                }),
                Err(err) => surface_errors.push(SurfaceImpactErrorItem {
                    surface_id: surface.surface_id,
                    display_name: surface.display_name,
                    reason: err.message,
                }),
            }
        }
    }

    Ok(TargetReconcileImpactPreview {
        target_id: target.id,
        target_status: "ready".to_string(),
        target_status_reason: None,
        drift,
        planned_additions,
        planned_removals,
        planned_removal_paths,
        blocked_additions,
        blocked_removals,
        surface_impacts,
        surface_errors,
        identity_warnings,
    })
}

// ── Safe Reconcile & Smart Unbind Execution ──

/// Reconcile bound presets and per-target exclusions on one `deployment_targets.id`.
///
/// Serialized under `RepoLock` with desired-state writers (`CODEX-W9-W1-2`).
/// Additive by default: runs slot-exact active-only `ExcludedPresent` (and
/// opt-in `AdHocExtra` when `prune_extras`) removals BEFORE running `Missing`
/// additions through `target_deploy::batch_deploy_to_target` (`AGY-W9-W1-5`,
/// `CODEX-W9-W1-4`, `CODEX-W9-W1-8`).
pub fn reconcile_target_presets(
    store: &SkillStore,
    target_id: &str,
    opts: TargetReconcileOptions,
) -> Result<TargetReconcileResult, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if opts.dry_run {
            // Dry-run planning stays lock-free and write-free so it works
            // against read-only stores without touching `.skills-manager.lock`.
            return skill_identity::with_physical_path_cache(|| {
                reconcile_target_presets_locked(store, target_id, opts, None)
            });
        }
        let _repo_lock = RepoLock::acquire_foreground("reconcile target presets")
            .map_err(|err| AppError::io(format!("{err:#}")))?;
        skill_identity::with_fresh_physical_path_cache(|| {
            reconcile_target_presets_locked(store, target_id, opts, None)
        })
    })
}

/// Zero-footprint lock-free dry-run reconcile evaluated against a projected
/// `(bound_preset_ids, exclusions)` policy without writing SQLite or disk
/// (`CODEX-W9-W2-10`). Used by `presets bind / exclude / unexclude --sync --dry-run`.
pub fn preview_reconcile_target_with_projected_policy(
    store: &SkillStore,
    target_id: &str,
    projected_bound_preset_ids: &[String],
    projected_exclusions: &[(String, Option<String>)],
    mut opts: TargetReconcileOptions,
) -> Result<TargetReconcileResult, AppError> {
    opts.dry_run = true;
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            reconcile_target_presets_locked(
                store,
                target_id,
                opts,
                Some(ProjectedTargetPolicyOverride {
                    bound_preset_ids: projected_bound_preset_ids,
                    exclusions: projected_exclusions,
                }),
            )
        })
    })
}

fn reconcile_target_presets_locked(
    store: &SkillStore,
    target_id: &str,
    opts: TargetReconcileOptions,
    policy_override: Option<ProjectedTargetPolicyOverride<'_>>,
) -> Result<TargetReconcileResult, AppError> {
    let target = match store.get_deployment_target(target_id).map_err(AppError::db)? {
        Some(t) => t,
        None if opts.dry_run && target_id == SHARED_USER_AGENTS_TARGET_ID => {
            target_registry::preview_shared_user_agents_target()
                .map_err(|err| AppError::io(format!("{err:#}")))?
        }
        None => {
            return Err(AppError::not_found(format!(
                "Deployment target not found: {target_id}"
            )));
        }
    };
    let drift = evaluate_drift_for_target_record(store, &target, policy_override)?;

    if !target.enabled {
        return Ok(TargetReconcileResult {
            ok: false,
            dry_run: opts.dry_run,
            target_id: target.id,
            target_display_name: target.display_name,
            status: "target_disabled".to_string(),
            status_reason: Some("Deployment target is disabled".to_string()),
            deployed: Vec::new(),
            undeployed: Vec::new(),
            pruned: Vec::new(),
            blocked: Vec::new(),
            failed: Vec::new(),
            identity_warnings: Vec::new(),
        });
    }

    if drift.reachability == "offline" {
        return Ok(TargetReconcileResult {
            ok: false,
            dry_run: opts.dry_run,
            target_id: target.id,
            target_display_name: target.display_name,
            status: "target_offline".to_string(),
            status_reason: drift
                .reachability_reason
                .or_else(|| Some("Target is offline or stopped WSL distro".to_string())),
            deployed: Vec::new(),
            undeployed: Vec::new(),
            pruned: Vec::new(),
            blocked: Vec::new(),
            failed: Vec::new(),
            identity_warnings: Vec::new(),
        });
    }

    let mut deployed = Vec::new();
    let mut undeployed = Vec::new();
    let mut pruned = Vec::new();
    let mut blocked = Vec::new();
    let mut failed = Vec::new();
    let mut identity_warnings = Vec::new();

    for item in &drift.items {
        match item.status {
            PresetSkillDriftStatus::BlockedDisabled => {
                blocked.push(TargetReconcileActionItem {
                    skill_id: item.skill_id.clone(),
                    skill_name: item.skill_name.clone(),
                    action: "blocked_disabled".to_string(),
                    deployment_id: item.deployment_id.clone(),
                    relative_path: None,
                    target_path: item.target_path.clone(),
                    message: Some(
                        "Skill is currently disabled in target disabled_dir; re-enable or exclude it"
                            .to_string(),
                    ),
                    discardable_copy_edits: false,
                });
            }
            PresetSkillDriftStatus::BlockedForeign => {
                blocked.push(TargetReconcileActionItem {
                    skill_id: item.skill_id.clone(),
                    skill_name: item.skill_name.clone(),
                    action: "blocked_foreign".to_string(),
                    deployment_id: item.deployment_id.clone(),
                    relative_path: None,
                    target_path: item.target_path.clone(),
                    message: Some(
                        "Slot is occupied by a foreign-replaced entry; reconcile will not clobber it"
                            .to_string(),
                    ),
                    discardable_copy_edits: false,
                });
            }
            _ => {}
        }
    }

    // Phase 1: Slot-exact active-only removals FIRST (`ExcludedPresent`, then
    // opt-in `AdHocExtra`), preserving `disabled_dir` and foreign slots
    // (`AGY-W9-W1-5`, `CODEX-W9-W1-4`).
    let mut projected_releases: Vec<target_deploy::ProjectedSlotRelease> = Vec::new();
    for item in &drift.items {
        let is_excluded_removal = item.status == PresetSkillDriftStatus::ExcludedPresent;
        let is_prune_removal = opts.prune_extras && item.status == PresetSkillDriftStatus::AdHocExtra;
        if !is_excluded_removal && !is_prune_removal {
            continue;
        }
        let action_label = if is_excluded_removal {
            "undeploy_excluded"
        } else {
            "prune_extra"
        };
        for idx in 0..item.active_deployment_ids.len() {
            let dep_id = &item.active_deployment_ids[idx];
            let rel_path = item.active_relative_paths.get(idx).cloned();
            let tgt_path = item.active_target_paths.get(idx).cloned();
            match target_deploy::undeploy_deployments_from_target(
                store,
                &item.skill_id,
                &target.id,
                std::slice::from_ref(dep_id),
                TargetUndeployOptions {
                    dry_run: opts.dry_run,
                    allow_discard_unpushed_copy_edits: opts.allow_discard_copy_edits,
                },
            ) {
                Ok(outcome) => {
                    let resolved_path = outcome.target_path.or(tgt_path);
                    if opts.dry_run && (outcome.removed_db_record || outcome.removed_from_disk) {
                        projected_releases.push(target_deploy::ProjectedSlotRelease {
                            deployment_id: dep_id.clone(),
                            target_path: resolved_path.clone().unwrap_or_default(),
                            physical_removed: outcome.removed_from_disk,
                        });
                    }
                    let rec = TargetReconcileActionItem {
                        skill_id: item.skill_id.clone(),
                        skill_name: item.skill_name.clone(),
                        action: action_label.to_string(),
                        deployment_id: outcome.deployment_id.or_else(|| Some(dep_id.clone())),
                        relative_path: outcome.relative_path.or(rel_path),
                        target_path: resolved_path,
                        message: None,
                        discardable_copy_edits: false,
                    };
                    if is_excluded_removal {
                        undeployed.push(rec);
                    } else {
                        pruned.push(rec);
                    }
                }
                Err(err) if matches!(err.kind, super::error::ErrorKind::TargetConflict) => {
                    let discardable_copy_edits = err.is_discardable_copy_edit_conflict();
                    blocked.push(TargetReconcileActionItem {
                        skill_id: item.skill_id.clone(),
                        skill_name: item.skill_name.clone(),
                        action: "blocked_conflict".to_string(),
                        deployment_id: Some(dep_id.clone()),
                        relative_path: rel_path,
                        target_path: tgt_path,
                        message: Some(err.message),
                        discardable_copy_edits,
                    });
                }
                Err(err) => {
                    failed.push(TargetReconcileActionItem {
                        skill_id: item.skill_id.clone(),
                        skill_name: item.skill_name.clone(),
                        action: "failed".to_string(),
                        deployment_id: Some(dep_id.clone()),
                        relative_path: rel_path,
                        target_path: tgt_path,
                        message: Some(err.message),
                        discardable_copy_edits: false,
                    });
                }
            }
        }
    }

    // Phase 2: Deploy `Missing` skills SECOND through `batch_deploy_to_target`
    // so dry-run and live execution share identical intra-batch projected
    // collision and slot detection (`AGY-W9-W1-5`, `CODEX-W9-W1-8`).
    let missing_items: Vec<&TargetPresetDriftSkill> = drift
        .items
        .iter()
        .filter(|i| i.status == PresetSkillDriftStatus::Missing)
        .collect();
    if !missing_items.is_empty() {
        let missing_ids: Vec<String> = missing_items.iter().map(|i| i.skill_id.clone()).collect();
        let name_by_id: HashMap<&str, &str> = missing_items
            .iter()
            .map(|i| (i.skill_id.as_str(), i.skill_name.as_str()))
            .collect();
        match target_deploy::batch_deploy_to_target_with_projected_releases(
            store,
            &missing_ids,
            &target.id,
            TargetDeployOptions {
                dry_run: opts.dry_run,
                ..Default::default()
            },
            &projected_releases,
        ) {
            Ok(batch) => {
                for outcome in batch.deployed {
                    identity_warnings.extend(outcome.identity_warnings);
                    let skill_name = name_by_id
                        .get(outcome.skill_id.as_str())
                        .copied()
                        .unwrap_or(outcome.skill_name.as_str())
                        .to_string();
                    deployed.push(TargetReconcileActionItem {
                        skill_id: outcome.skill_id,
                        skill_name,
                        action: "deploy".to_string(),
                        deployment_id: outcome.deployment_id,
                        relative_path: Some(outcome.relative_path),
                        target_path: Some(outcome.target_path),
                        message: None,
                        discardable_copy_edits: false,
                    });
                }
                for fail in batch.failed {
                    let skill_name = name_by_id
                        .get(fail.skill_id.as_str())
                        .copied()
                        .unwrap_or(fail.skill_id.as_str())
                        .to_string();
                    if fail.error_kind == "target_conflict" {
                        blocked.push(TargetReconcileActionItem {
                            skill_id: fail.skill_id,
                            skill_name,
                            action: "blocked_conflict".to_string(),
                            deployment_id: None,
                            relative_path: None,
                            target_path: None,
                            message: Some(fail.message),
                            discardable_copy_edits: false,
                        });
                    } else {
                        failed.push(TargetReconcileActionItem {
                            skill_id: fail.skill_id,
                            skill_name,
                            action: "failed".to_string(),
                            deployment_id: None,
                            relative_path: None,
                            target_path: None,
                            message: Some(fail.message),
                            discardable_copy_edits: false,
                        });
                    }
                }
            }
            Err(err) => {
                for item in missing_items {
                    failed.push(TargetReconcileActionItem {
                        skill_id: item.skill_id.clone(),
                        skill_name: item.skill_name.clone(),
                        action: "failed".to_string(),
                        deployment_id: None,
                        relative_path: None,
                        target_path: None,
                        message: Some(err.message.clone()),
                        discardable_copy_edits: false,
                    });
                }
            }
        }
    }

    let ok = blocked.is_empty() && failed.is_empty();
    let any_changes = !deployed.is_empty() || !undeployed.is_empty() || !pruned.is_empty();
    let status = if !ok {
        "partial"
    } else if any_changes {
        "reconciled"
    } else {
        "in_sync"
    }
    .to_string();

    if !opts.dry_run && (any_changes || !ok) {
        let detail = format!(
            "target={} deployed={} undeployed={} pruned={} blocked={} failed={}",
            target.id,
            deployed.len(),
            undeployed.len(),
            pruned.len(),
            blocked.len(),
            failed.len()
        );
        let draft = AuditDraft::new("reconcile_target_presets")
            .tool(target.agent_key.clone())
            .detail(detail);
        store.log_audit(if ok {
            draft.ok()
        } else {
            draft.fail("partial preset reconcile")
        });
    }

    Ok(TargetReconcileResult {
        ok,
        dry_run: opts.dry_run,
        target_id: target.id,
        target_display_name: target.display_name,
        status,
        status_reason: None,
        deployed,
        undeployed,
        pruned,
        blocked,
        failed,
        identity_warnings,
    })
}

/// Reconcile all bound targets (optionally narrowed to targets bound to
/// `preset_id`). Targets with zero bound presets (only dormant exclusions) are
/// never scheduled (`CODEX-W9-W1-3`). Offline or disabled targets fail closed
/// individually without aborting online targets.
pub fn reconcile_all_bound_targets(
    store: &SkillStore,
    preset_id: Option<&str>,
    opts: TargetReconcileOptions,
) -> Result<Vec<TargetReconcileResult>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        let run_all = || {
            let bindings = list_target_preset_bindings(store, None, preset_id)?;
            let target_ids: BTreeSet<String> = bindings.into_iter().map(|b| b.target_id).collect();

            let mut results = Vec::with_capacity(target_ids.len());
            for tid in target_ids {
                results.push(reconcile_target_presets_locked(
                    store,
                    &tid,
                    opts.clone(),
                    None,
                )?);
            }
            Ok(results)
        };

        if opts.dry_run {
            return skill_identity::with_physical_path_cache(run_all);
        }
        let _repo_lock = RepoLock::acquire_foreground("reconcile all bound targets")
            .map_err(|err| AppError::io(format!("{err:#}")))?;
        skill_identity::with_fresh_physical_path_cache(run_all)
    })
}

/// Unbind `preset_id` from `target_id`.
///
/// Serialized under `RepoLock` (`CODEX-W9-W1-2`). When `keep_deployed == true`,
/// removes only the binding row with zero disk touches. When
/// `keep_deployed == false`:
/// - Fails closed without mutating DB or disk if the target is disabled or
///   offline/stopped WSL (`AGY-W9-W1-2`, `CODEX-W9-W1-5`).
/// - Subtracts `target_preset_exclusions(T)` from `Desired_after_unbind(T)`
///   (`AGY-W9-W1-2`).
/// - Removes ONLY active (`enabled == 1, status == 'ok'`) slots via
///   `undeploy_deployments_from_target`, preserving `disabled_dir` and foreign
///   slots (`CODEX-W9-W1-4`).
/// - Retains the `target_preset_bindings` row if any removal is blocked or
///   fails so retrying after authorizing discard or restoring reachability
///   cleans up the remaining exclusive skills (`CODEX-W9-W1-5`).
pub fn unbind_preset_from_target(
    store: &SkillStore,
    target_id: &str,
    preset_id: &str,
    keep_deployed: bool,
    allow_discard_copy_edits: bool,
    dry_run: bool,
) -> Result<UnbindPresetResult, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        if dry_run {
            return skill_identity::with_physical_path_cache(|| {
                unbind_preset_from_target_in_pass(
                    store,
                    target_id,
                    preset_id,
                    keep_deployed,
                    allow_discard_copy_edits,
                    dry_run,
                )
            });
        }
        let _repo_lock = RepoLock::acquire_foreground("unbind preset from target")
            .map_err(|err| AppError::io(format!("{err:#}")))?;
        skill_identity::with_fresh_physical_path_cache(|| {
            unbind_preset_from_target_in_pass(
                store,
                target_id,
                preset_id,
                keep_deployed,
                allow_discard_copy_edits,
                dry_run,
            )
        })
    })
}

fn unbind_preset_from_target_in_pass(
    store: &SkillStore,
    target_id: &str,
    preset_id: &str,
    keep_deployed: bool,
    allow_discard_copy_edits: bool,
    dry_run: bool,
) -> Result<UnbindPresetResult, AppError> {
    let target = store
        .get_deployment_target(target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {target_id}")))?;

    let existing_bindings = list_target_preset_bindings(store, Some(&target.id), None)?;
    let was_bound = existing_bindings.iter().any(|b| b.preset_id == preset_id);
    if !was_bound {
        return Ok(UnbindPresetResult {
            ok: true,
            dry_run,
            target_id: target.id,
            preset_id: preset_id.to_string(),
            keep_deployed,
            was_bound: false,
            status: "not_bound".to_string(),
            status_reason: None,
            binding_retained: false,
            undeployed_skill_ids: Vec::new(),
            undeployed_paths: Vec::new(),
            preserved_shared_skill_ids: Vec::new(),
            blocked: Vec::new(),
            failed: Vec::new(),
        });
    }

    let removed_skills = preset_composition::resolve_preset_effective_skills(store, preset_id)?;
    let remaining_preset_ids: Vec<String> = existing_bindings
        .iter()
        .filter(|b| b.preset_id != preset_id)
        .map(|b| b.preset_id.clone())
        .collect();
    let remaining_union =
        preset_composition::resolve_presets_union_with_provenance(store, &remaining_preset_ids)?;
    let exclusions: HashSet<String> = list_target_preset_exclusions(store, Some(&target.id))?
        .into_iter()
        .map(|e| e.skill_id)
        .collect();
    // `Desired_after_unbind(T) = (⋃ remaining bound presets) \ Exclusions(T)` (`AGY-W9-W1-2`).
    let remaining_desired: HashSet<String> = remaining_union
        .effective_skill_ids
        .into_iter()
        .filter(|sid| !exclusions.contains(sid))
        .collect();

    let deployments = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?;
    let mut active_slots_by_skill: HashMap<String, Vec<DeploymentRecord>> = HashMap::new();
    for dep in deployments {
        if dep.enabled && dep.status == "ok" {
            active_slots_by_skill
                .entry(dep.skill_id.clone())
                .or_default()
                .push(dep);
        }
    }
    for slots in active_slots_by_skill.values_mut() {
        slots.sort_by(|a, b| a.relative_path.cmp(&b.relative_path).then_with(|| a.id.cmp(&b.id)));
    }

    let mut exclusive_slots: Vec<DeploymentRecord> = Vec::new();
    let mut preserved_shared = Vec::new();
    for sid in removed_skills {
        if remaining_desired.contains(&sid) {
            preserved_shared.push(sid);
        } else if let Some(slots) = active_slots_by_skill.remove(&sid) {
            exclusive_slots.extend(slots);
        }
    }

    if !keep_deployed {
        if !target.enabled {
            return Ok(UnbindPresetResult {
                ok: false,
                dry_run,
                target_id: target.id,
                preset_id: preset_id.to_string(),
                keep_deployed,
                was_bound: true,
                status: "target_disabled".to_string(),
                status_reason: Some("Deployment target is disabled".to_string()),
                binding_retained: true,
                undeployed_skill_ids: Vec::new(),
                undeployed_paths: Vec::new(),
                preserved_shared_skill_ids: preserved_shared,
                blocked: Vec::new(),
                failed: Vec::new(),
            });
        }
        let (reachability, reachability_reason) = target_non_waking_reachability(store, &target);
        if reachability == "offline" {
            return Ok(UnbindPresetResult {
                ok: false,
                dry_run,
                target_id: target.id,
                preset_id: preset_id.to_string(),
                keep_deployed,
                was_bound: true,
                status: "target_offline".to_string(),
                status_reason: reachability_reason
                    .or_else(|| Some("Target is offline or stopped WSL distro".to_string())),
                binding_retained: true,
                undeployed_skill_ids: Vec::new(),
                undeployed_paths: Vec::new(),
                preserved_shared_skill_ids: preserved_shared,
                blocked: Vec::new(),
                failed: Vec::new(),
            });
        }
    }

    let mut undeployed_skill_ids = Vec::new();
    let mut undeployed_skill_seen: HashSet<String> = HashSet::new();
    let mut undeployed_paths = Vec::new();
    let mut blocked = Vec::new();
    let mut failed = Vec::new();

    if !keep_deployed {
        let skill_names: HashMap<String, String> = store
            .get_all_skills()
            .map_err(AppError::db)?
            .into_iter()
            .map(|s| (s.id, s.name))
            .collect();
        for slot in exclusive_slots {
            let name = skill_names
                .get(&slot.skill_id)
                .cloned()
                .unwrap_or_else(|| slot.skill_id.clone());
            match target_deploy::undeploy_deployments_from_target(
                store,
                &slot.skill_id,
                &target.id,
                std::slice::from_ref(&slot.id),
                TargetUndeployOptions {
                    dry_run,
                    allow_discard_unpushed_copy_edits: allow_discard_copy_edits,
                },
            ) {
                Ok(outcome) => {
                    if undeployed_skill_seen.insert(slot.skill_id.clone()) {
                        undeployed_skill_ids.push(slot.skill_id);
                    }
                    undeployed_paths.push(outcome.target_path.unwrap_or(slot.target_path));
                }
                Err(err) if matches!(err.kind, super::error::ErrorKind::TargetConflict) => {
                    let discardable_copy_edits = err.is_discardable_copy_edit_conflict();
                    blocked.push(TargetReconcileActionItem {
                        skill_id: slot.skill_id,
                        skill_name: name,
                        action: "blocked_conflict".to_string(),
                        deployment_id: Some(slot.id),
                        relative_path: Some(slot.relative_path),
                        target_path: Some(slot.target_path),
                        message: Some(err.message),
                        discardable_copy_edits,
                    });
                }
                Err(err) => {
                    failed.push(TargetReconcileActionItem {
                        skill_id: slot.skill_id,
                        skill_name: name,
                        action: "failed".to_string(),
                        deployment_id: Some(slot.id),
                        relative_path: Some(slot.relative_path),
                        target_path: Some(slot.target_path),
                        message: Some(err.message),
                        discardable_copy_edits: false,
                    });
                }
            }
        }
    }

    let mut ok = blocked.is_empty() && failed.is_empty();
    let mut status = if ok {
        "ok".to_string()
    } else {
        "partial".to_string()
    };
    let mut status_reason = (!ok).then(|| {
        "Binding retained because one or more exclusive placements could not be removed"
            .to_string()
    });
    let binding_retained = if dry_run {
        true
    } else if ok {
        match store.in_write_transaction(|conn| {
            conn.execute(
                "DELETE FROM target_preset_bindings WHERE target_id = ?1 AND preset_id = ?2",
                params![target.id, preset_id],
            )?;
            Ok(())
        }) {
            Ok(()) => false,
            Err(err) => {
                // Preserve already-completed exclusive removals alongside
                // `binding_retained: true` instead of propagating `?` and
                // dropping `undeployed_skill_ids` / `undeployed_paths`
                // (`CODEX-W9-W2-3`).
                ok = false;
                status = "error".to_string();
                status_reason = Some(format!(
                    "Failed to remove preset binding after unbind: {err}"
                ));
                true
            }
        }
    } else {
        true
    };

    Ok(UnbindPresetResult {
        ok,
        dry_run,
        target_id: target.id,
        preset_id: preset_id.to_string(),
        keep_deployed,
        was_bound: true,
        status,
        status_reason,
        binding_retained,
        undeployed_skill_ids,
        undeployed_paths,
        preserved_shared_skill_ids: preserved_shared,
        blocked,
        failed,
    })
}

// ── Opt-In Coverage-Based Binding Suggestions ──

/// Read-only greedy set-cover analyzer that suggests high-confidence preset
/// bindings (and small per-target exclusion sets, e.g. `"Default minus 1"`)
/// from current live deployments without mutating SQLite or disk.
pub fn suggest_target_preset_bindings(
    store: &SkillStore,
    target_id: Option<&str>,
) -> Result<Vec<SuggestedTargetPresetBinding>, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| suggest_target_preset_bindings_in_pass(store, target_id))
}

fn suggest_target_preset_bindings_in_pass(
    store: &SkillStore,
    target_id: Option<&str>,
) -> Result<Vec<SuggestedTargetPresetBinding>, AppError> {
    let targets: Vec<DeploymentTargetRecord> = match target_id {
        Some(tid) => vec![store
            .get_deployment_target(tid)
            .map_err(AppError::db)?
            .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {tid}")))?],
        None => store
            .list_deployment_targets()
            .map_err(AppError::db)?
            .into_iter()
            .filter(|t| t.enabled && !t.hidden)
            .collect(),
    };

    let all_presets = store.get_all_scenarios().map_err(AppError::db)?;
    let mut preset_effs: Vec<(String, String, HashSet<String>, Vec<String>)> = Vec::new();
    for preset in &all_presets {
        let eff_vec = preset_composition::resolve_preset_effective_skills(store, &preset.id)?;
        // Ignore empty and 1-skill presets to avoid false-positive noise.
        if eff_vec.len() < 2 {
            continue;
        }
        let eff_set: HashSet<String> = eff_vec.iter().cloned().collect();
        preset_effs.push((preset.id.clone(), preset.name.clone(), eff_set, eff_vec));
    }

    let mut suggestions = Vec::new();
    for target in targets {
        let deployed: HashSet<String> = store
            .list_deployments_for_target(&target.id)
            .map_err(AppError::db)?
            .into_iter()
            .filter(|d| d.enabled && d.status == "ok")
            .map(|d| d.skill_id)
            .collect();
        if deployed.len() < 2 {
            continue;
        }

        let already_bound: HashSet<String> =
            list_target_preset_bindings(store, Some(&target.id), None)?
                .into_iter()
                .map(|b| b.preset_id)
                .collect();

        // Start coverage with skills already explained by existing bindings.
        let mut covered: HashSet<String> = if already_bound.is_empty() {
            HashSet::new()
        } else {
            let bound_vec: Vec<String> = already_bound.iter().cloned().collect();
            preset_composition::resolve_presets_union_with_provenance(store, &bound_vec)?
                .effective_skill_ids
                .into_iter()
                .filter(|sid| deployed.contains(sid))
                .collect()
        };

        let mut chosen_ids: HashSet<String> = already_bound;

        loop {
            let mut best_idx: Option<usize> = None;
            let mut best_key: Option<(usize, u64, usize)> = None;

            for (idx, (pid, _name, eff_set, _eff_vec)) in preset_effs.iter().enumerate() {
                if chosen_ids.contains(pid) {
                    continue;
                }
                let matched_count = eff_set.iter().filter(|s| deployed.contains(*s)).count();
                let effective_count = eff_set.len();
                let missing_count = effective_count.saturating_sub(matched_count);
                let coverage = matched_count as f64 / effective_count as f64;

                let passes_threshold =
                    coverage >= 0.80 || (effective_count >= 5 && missing_count <= 2);
                if !passes_threshold {
                    continue;
                }

                let newly_covered = eff_set
                    .iter()
                    .filter(|s| deployed.contains(*s) && !covered.contains(*s))
                    .count();
                if newly_covered < 2 {
                    continue;
                }

                // Prefer presets explaining the most new deployed skills, then highest
                // coverage ratio, then larger preset size.
                let coverage_bps = (coverage * 10_000.0).round() as u64;
                let key = (newly_covered, coverage_bps, effective_count);
                let is_better = match best_key {
                    None => true,
                    Some(prev) => {
                        key > prev
                            || (key == prev
                                && preset_effs[idx].1 < preset_effs[best_idx.unwrap()].1)
                    }
                };
                if is_better {
                    best_key = Some(key);
                    best_idx = Some(idx);
                }
            }

            let Some(idx) = best_idx else {
                break;
            };
            let (pid, pname, eff_set, eff_vec) = &preset_effs[idx];
            chosen_ids.insert(pid.clone());
            let mut matched_count = 0usize;
            let mut missing_skill_ids = Vec::new();
            for sid in eff_vec {
                if deployed.contains(sid) {
                    matched_count += 1;
                    covered.insert(sid.clone());
                } else {
                    missing_skill_ids.push(sid.clone());
                }
            }
            let effective_count = eff_set.len();
            let coverage_ratio = matched_count as f64 / effective_count as f64;
            let suggested_exclusions = if missing_skill_ids.len() <= 3 {
                missing_skill_ids.clone()
            } else {
                Vec::new()
            };

            suggestions.push(SuggestedTargetPresetBinding {
                target_id: target.id.clone(),
                target_display_name: target.display_name.clone(),
                preset_id: pid.clone(),
                preset_name: pname.clone(),
                matched_count,
                effective_count,
                missing_skill_ids,
                suggested_exclusions,
                coverage_ratio,
            });
        }
    }

    Ok(suggestions)
}

#[derive(Debug, Clone, Serialize)]
pub struct AppliedSuggestedBindingsResult {
    pub suggestions: Vec<SuggestedTargetPresetBinding>,
    pub applied_bindings: usize,
    pub applied_exclusions: usize,
}

/// Atomically compute and apply suggested preset bindings and exclusions under
/// one `RepoLock` and one SQLite write transaction per target (`CODEX-W9-W2-2`),
/// so an exclusion write failure rolls back the corresponding binding cleanly
/// without leaving a half-applied policy window and retries converge.
pub fn apply_suggested_target_preset_bindings(
    store: &SkillStore,
    target_id: Option<&str>,
) -> Result<AppliedSuggestedBindingsResult, AppError> {
    let single = target_id.map(|id| vec![id.to_string()]);
    apply_suggested_target_preset_bindings_for_targets(store, single.as_deref())
}

/// Atomically compute and apply suggested preset bindings and exclusions across
/// all targets (`None`) or a specific slice of `target_ids` under one `RepoLock`.
pub fn apply_suggested_target_preset_bindings_for_targets(
    store: &SkillStore,
    target_ids: Option<&[String]>,
) -> Result<AppliedSuggestedBindingsResult, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        apply_suggested_target_preset_bindings_for_targets_in_pass(store, target_ids)
    })
}

fn apply_suggested_target_preset_bindings_for_targets_in_pass(
    store: &SkillStore,
    target_ids: Option<&[String]>,
) -> Result<AppliedSuggestedBindingsResult, AppError> {
    let _repo_lock = RepoLock::acquire_foreground("apply suggested target preset bindings")
        .map_err(|err| AppError::io(format!("{err:#}")))?;

    let suggestions: Vec<SuggestedTargetPresetBinding> = match target_ids {
        None => suggest_target_preset_bindings(store, None)?,
        Some(ids) => {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for tid in ids {
                if seen.insert(tid.clone()) {
                    out.extend(suggest_target_preset_bindings(store, Some(tid))?);
                }
            }
            out
        }
    };

    if suggestions.is_empty() {
        return Ok(AppliedSuggestedBindingsResult {
            suggestions,
            applied_bindings: 0,
            applied_exclusions: 0,
        });
    }

    let now = chrono::Utc::now().timestamp_millis();
    let reason = "suggested from existing target deployments";
    let mut applied_bindings = 0usize;
    let mut applied_exclusions = 0usize;

    // Group by target_id so each target's entire suggested binding + exclusion
    // set commits atomically in one SQLite write transaction.
    let mut by_target: BTreeMap<&str, Vec<&SuggestedTargetPresetBinding>> = BTreeMap::new();
    for suggestion in &suggestions {
        by_target
            .entry(suggestion.target_id.as_str())
            .or_default()
            .push(suggestion);
    }

    for (tid, group) in by_target {
        let (target_bindings, target_exclusions) = store
            .in_write_transaction(|conn| {
                let mut b_count = 0usize;
                let mut e_count = 0usize;
                for suggestion in &group {
                    conn.execute(
                        "INSERT INTO target_preset_bindings (target_id, preset_id, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?3)
                         ON CONFLICT(target_id, preset_id) DO UPDATE SET updated_at = excluded.updated_at",
                        params![tid, suggestion.preset_id, now],
                    )?;
                    b_count += 1;
                    for skill_id in &suggestion.suggested_exclusions {
                        let exists: bool = conn
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM skills WHERE id = ?1)",
                                params![skill_id],
                                |row| row.get(0),
                            )?;
                        if !exists {
                            return Err(rusqlite::Error::SqliteFailure(
                                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                                Some(format!("Skill not found for suggested exclusion: {skill_id}")),
                            ));
                        }
                        conn.execute(
                            "INSERT INTO target_preset_exclusions (target_id, skill_id, reason, created_at)
                             VALUES (?1, ?2, ?3, ?4)
                             ON CONFLICT(target_id, skill_id) DO UPDATE SET reason = excluded.reason",
                            params![tid, skill_id, reason, now],
                        )?;
                        e_count += 1;
                    }
                }
                Ok((b_count, e_count))
            })
            .map_err(AppError::db)?;
        applied_bindings += target_bindings;
        applied_exclusions += target_exclusions;
    }

    Ok(AppliedSuggestedBindingsResult {
        suggestions,
        applied_bindings,
        applied_exclusions,
    })
}

/// One user-reviewed suggestion tuple submitted from the desktop UI (`CODEX-W9-W3-4`, `CODEX-W9-W3-5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedTargetBindingSuggestionInput {
    pub target_id: String,
    pub preset_id: String,
    #[serde(default)]
    pub excluded_skill_ids: Vec<String>,
}

/// Per-target atomic receipt for [`apply_selected_target_binding_suggestions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedTargetBindingSuggestionReceipt {
    pub target_id: String,
    pub ok: bool,
    pub applied_preset_ids: Vec<String>,
    pub applied_excluded_skill_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Batch outcome for [`apply_selected_target_binding_suggestions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyTargetBindingSuggestionsResponse {
    pub ok: bool,
    pub applied_targets: usize,
    pub failed_targets: usize,
    pub applied_bindings: usize,
    pub applied_exclusions: usize,
    pub results: Vec<AppliedTargetBindingSuggestionReceipt>,
}

/// Atomically apply an exact user-reviewed list of `(target_id, preset_id, excluded_skill_ids)`
/// selections per target under `RepoLock` (`CODEX-W9-W3-4`, `CODEX-W9-W3-5`).
///
/// Each `target_id` commits all of its bindings and exclusions inside a single
/// SQLite write transaction so a failing exclusion rolls back every binding on
/// that target (never leaving a broader-than-approved policy), while remaining
/// targets in the batch still execute and report independent receipts.
pub fn apply_selected_target_binding_suggestions(
    store: &SkillStore,
    selections: &[SelectedTargetBindingSuggestionInput],
) -> Result<ApplyTargetBindingSuggestionsResponse, AppError> {
    let _repo_lock =
        RepoLock::acquire_foreground("apply selected target preset binding suggestions")
            .map_err(|err| AppError::io(format!("{err:#}")))?;

    if selections.is_empty() {
        return Ok(ApplyTargetBindingSuggestionsResponse {
            ok: true,
            applied_targets: 0,
            failed_targets: 0,
            applied_bindings: 0,
            applied_exclusions: 0,
            results: Vec::new(),
        });
    }

    let mut target_order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
    for item in selections {
        let tid = item.target_id.trim();
        let pid = item.preset_id.trim();
        if tid.is_empty() {
            continue;
        }
        let entry = grouped.entry(tid.to_string()).or_insert_with(|| {
            target_order.push(tid.to_string());
            (Vec::new(), Vec::new())
        });
        if !pid.is_empty() && !entry.0.iter().any(|existing| existing == pid) {
            entry.0.push(pid.to_string());
        }
        for sid in &item.excluded_skill_ids {
            let trimmed_sid = sid.trim();
            if !trimmed_sid.is_empty() && !entry.1.iter().any(|existing| existing == trimmed_sid) {
                entry.1.push(trimmed_sid.to_string());
            }
        }
    }

    let now = chrono::Utc::now().timestamp_millis();
    let reason = "suggested from existing target deployments";
    let mut applied_targets = 0usize;
    let mut failed_targets = 0usize;
    let mut applied_bindings = 0usize;
    let mut applied_exclusions = 0usize;
    let mut results = Vec::with_capacity(target_order.len());

    for tid in target_order {
        let (preset_ids, excluded_skill_ids) = grouped.remove(&tid).unwrap_or_default();
        if preset_ids.is_empty() {
            failed_targets += 1;
            results.push(AppliedTargetBindingSuggestionReceipt {
                target_id: tid,
                ok: false,
                applied_preset_ids: Vec::new(),
                applied_excluded_skill_ids: Vec::new(),
                error: Some("No preset selected for target".to_string()),
            });
            continue;
        }

        let outcome: anyhow::Result<(Vec<String>, Vec<String>)> =
            store.in_write_transaction(|conn| {
                let target_exists: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM deployment_targets WHERE id = ?1)",
                    params![&tid],
                    |row| row.get(0),
                )?;
                if !target_exists {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                        Some(format!("Deployment target not found: {tid}")),
                    ));
                }

                for pid in &preset_ids {
                    let preset_exists: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM scenarios WHERE id = ?1)",
                        params![pid],
                        |row| row.get(0),
                    )?;
                    if !preset_exists {
                        return Err(rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                            Some(format!("Preset not found: {pid}")),
                        ));
                    }
                    conn.execute(
                        "INSERT INTO target_preset_bindings (target_id, preset_id, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?3)
                         ON CONFLICT(target_id, preset_id) DO UPDATE SET updated_at = excluded.updated_at",
                        params![&tid, pid, now],
                    )?;
                }

                for skill_id in &excluded_skill_ids {
                    let skill_exists: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM skills WHERE id = ?1)",
                        params![skill_id],
                        |row| row.get(0),
                    )?;
                    if !skill_exists {
                        return Err(rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                            Some(format!("Skill not found for suggested exclusion: {skill_id}")),
                        ));
                    }
                    conn.execute(
                        "INSERT INTO target_preset_exclusions (target_id, skill_id, reason, created_at)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(target_id, skill_id) DO UPDATE SET reason = excluded.reason",
                        params![&tid, skill_id, reason, now],
                    )?;
                }

                Ok((preset_ids, excluded_skill_ids))
            });

        match outcome {
            Ok((applied_presets, applied_excls)) => {
                applied_targets += 1;
                applied_bindings += applied_presets.len();
                applied_exclusions += applied_excls.len();
                results.push(AppliedTargetBindingSuggestionReceipt {
                    target_id: tid,
                    ok: true,
                    applied_preset_ids: applied_presets,
                    applied_excluded_skill_ids: applied_excls,
                    error: None,
                });
            }
            Err(err) => {
                failed_targets += 1;
                results.push(AppliedTargetBindingSuggestionReceipt {
                    target_id: tid,
                    ok: false,
                    applied_preset_ids: Vec::new(),
                    applied_excluded_skill_ids: Vec::new(),
                    error: Some(err.to_string()),
                });
            }
        }
    }

    Ok(ApplyTargetBindingSuggestionsResponse {
        ok: failed_targets == 0,
        applied_targets,
        failed_targets,
        applied_bindings,
        applied_exclusions,
        results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::skill_store::ScenarioRecord;
    use crate::core::tool_adapters::{self, CustomToolDef};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::MutexGuard;
    use tempfile::TempDir;

    /// Constructed BEFORE any `set_test_*_override` or fallible setup step so a
    /// panic mid-constructor still resets all 3 overrides before dropping the
    /// global test lock (`AGY-W9-W1-7`, `CODEX-W9-W1-15`).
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

    struct BindingsFixture {
        // Drop store and temp directory BEFORE clearing overrides and releasing
        // the global test lock (`AGY-W9-W1-7`, `CODEX-W9-W1-15`).
        store: SkillStore,
        tmp: TempDir,
        _guard: TestOverridesGuard,
    }

    impl BindingsFixture {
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
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {id}\ndescription: Skill {id} description\n---\n# {id}\n"),
            )
            .unwrap();
            let hash = crate::core::content_hash::hash_directory(&dir).ok();
            self.store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: id.to_string(),
                    description: Some(format!("Skill {id} description")),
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
                })
                .unwrap();
        }

        fn add_preset(&self, id: &str, name: &str, skills: &[&str]) {
            self.store
                .insert_scenario(&ScenarioRecord {
                    id: id.to_string(),
                    name: name.to_string(),
                    description: None,
                    icon: None,
                    sort_order: 0,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
            for sk in skills {
                self.store.add_skill_to_scenario(id, sk).unwrap();
            }
        }

        fn register_global_target(&self, key: &str, name: &str) -> (DeploymentTargetRecord, PathBuf) {
            let dir = self.tmp.path().join(format!("agent-{key}"));
            fs::create_dir_all(&dir).unwrap();
            let mut customs: Vec<CustomToolDef> = self
                .store
                .get_setting("custom_tools")
                .unwrap()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            customs.push(CustomToolDef {
                key: key.to_string(),
                display_name: name.to_string(),
                skills_dir: dir.to_string_lossy().to_string(),
                project_relative_skills_dir: None,
                category: Default::default(),
                icon: None,
            });
            self.store
                .set_setting("custom_tools", &serde_json::to_string(&customs).unwrap())
                .unwrap();
            let disabled_builtins: Vec<String> = tool_adapters::default_tool_adapters()
                .into_iter()
                .map(|a| a.key)
                .collect();
            self.store
                .set_setting(
                    "disabled_tools",
                    &serde_json::to_string(&disabled_builtins).unwrap(),
                )
                .unwrap();
            let target = DeploymentTargetRecord {
                id: target_registry::global_target_id(key),
                kind: TargetKind::GlobalAgent,
                agent_key: key.to_string(),
                instance_key: None,
                project_id: None,
                display_name: name.to_string(),
                skills_dir: dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "custom".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            };
            self.store.upsert_deployment_target(&target).unwrap();
            (target, dir)
        }
    }

    #[test]
    fn seven_state_drift_additive_reconcile_exclusions_and_smart_unbind() {
        let fx = BindingsFixture::new();
        for s in [
            "s-sync",
            "s-miss",
            "s-disabled",
            "s-foreign",
            "s-excl-present",
            "s-excl-absent",
            "s-adhoc",
            "s-shared",
        ] {
            fx.add_skill(s);
        }
        fx.add_preset(
            "p-core",
            "Core",
            &[
                "s-sync",
                "s-miss",
                "s-disabled",
                "s-foreign",
                "s-excl-present",
                "s-excl-absent",
                "s-shared",
            ],
        );
        fx.add_preset("p-extra", "Extra", &["s-shared"]);

        let (mut target, dir) = fx.register_global_target("codex_t", "Codex Test");
        let disabled_dir = fx.tmp.path().join("agent-codex_t-disabled");
        fs::create_dir_all(&disabled_dir).unwrap();
        target.disabled_dir = Some(disabled_dir.to_string_lossy().to_string());
        fx.store.upsert_deployment_target(&target).unwrap();

        // Deploy s-sync, s-shared, s-excl-present, s-adhoc via target_deploy.
        for s in ["s-sync", "s-shared", "s-excl-present", "s-adhoc"] {
            target_deploy::deploy_skill_to_target(
                &fx.store,
                s,
                &target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
        }
        // Seed disabled & foreign_replaced deployment rows.
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-disabled".into(),
                skill_id: "s-disabled".into(),
                target_id: target.id.clone(),
                relative_path: "s-disabled".into(),
                target_path: disabled_dir.join("s-disabled").to_string_lossy().to_string(),
                mode: "copy".into(),
                enabled: false,
                status: "ok".into(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-foreign".into(),
                skill_id: "s-foreign".into(),
                target_id: target.id.clone(),
                relative_path: "s-foreign".into(),
                target_path: dir.join("s-foreign").to_string_lossy().to_string(),
                mode: "symlink".into(),
                enabled: true,
                status: "foreign_replaced".into(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        bind_preset_to_target(&fx.store, &target.id, "p-core").unwrap();
        bind_preset_to_target(&fx.store, &target.id, "p-extra").unwrap();
        set_target_skill_exclusion(&fx.store, &target.id, "s-excl-present", true, Some("skip"))
            .unwrap();
        set_target_skill_exclusion(&fx.store, &target.id, "s-excl-absent", true, Some("skip"))
            .unwrap();

        let drift = evaluate_target_preset_drift(&fx.store, &target.id).unwrap();
        assert!(drift.is_drifted);
        assert_eq!(drift.in_sync_count, 2); // s-sync, s-shared
        assert_eq!(drift.missing_count, 1); // s-miss
        assert_eq!(drift.blocked_disabled_count, 1);
        assert_eq!(drift.blocked_foreign_count, 1);
        assert_eq!(drift.excluded_present_count, 1);
        assert_eq!(drift.excluded_absent_count, 1);
        assert_eq!(drift.ad_hoc_extra_count, 1);

        // Additive reconcile: deploys s-miss, undeploys s-excl-present, preserves s-adhoc & blocked!
        let rec = reconcile_target_presets(
            &fx.store,
            &target.id,
            TargetReconcileOptions {
                dry_run: false,
                prune_extras: false,
                allow_discard_copy_edits: false,
            },
        )
        .unwrap();
        assert_eq!(rec.status, "partial"); // blocked_disabled + blocked_foreign reported
        assert_eq!(rec.deployed.len(), 1);
        assert_eq!(rec.deployed[0].skill_id, "s-miss");
        assert_eq!(rec.undeployed.len(), 1);
        assert_eq!(rec.undeployed[0].skill_id, "s-excl-present");
        assert!(rec.pruned.is_empty());
        assert_eq!(rec.blocked.len(), 2);
        assert!(dir.join("s-miss").is_dir());
        assert!(!dir.join("s-excl-present").exists());
        assert!(dir.join("s-adhoc").is_dir(), "ad_hoc_extra preserved by default");

        // Opt-in prune removes s-adhoc.
        let pruned = reconcile_target_presets(
            &fx.store,
            &target.id,
            TargetReconcileOptions {
                dry_run: false,
                prune_extras: true,
                allow_discard_copy_edits: false,
            },
        )
        .unwrap();
        assert_eq!(pruned.pruned.len(), 1);
        assert_eq!(pruned.pruned[0].skill_id, "s-adhoc");
        assert!(!dir.join("s-adhoc").exists());

        // Smart unbind of p-core removes s-sync & s-miss, PRESERVES s-shared (still in p-extra)!
        let unbind =
            unbind_preset_from_target(&fx.store, &target.id, "p-core", false, false, false)
                .unwrap();
        assert!(unbind.was_bound);
        assert!(unbind.preserved_shared_skill_ids.contains(&"s-shared".into()));
        assert!(unbind.undeployed_skill_ids.contains(&"s-sync".into()));
        assert!(unbind.undeployed_skill_ids.contains(&"s-miss".into()));
        assert!(dir.join("s-shared").is_dir());
        assert!(!dir.join("s-sync").exists());
        assert!(!dir.join("s-miss").exists());
    }

    #[test]
    fn reconcile_fails_closed_on_disabled_and_offline_wsl_targets_without_waking() {
        let fx = BindingsFixture::new();
        fx.add_skill("s1");
        fx.add_preset("p1", "P1", &["s1"]);

        let wsl_target = DeploymentTargetRecord {
            id: target_registry::agent_instance_target_id("freehand", "wsl:stopped_test_distro"),
            kind: TargetKind::AgentInstance,
            agent_key: "freehand".into(),
            instance_key: Some("wsl:stopped_test_distro".into()),
            project_id: None,
            display_name: "Freehand (WSL stopped)".into(),
            skills_dir: r"\\wsl.localhost\stopped_test_distro\home\u\.freehand\skills".into(),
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
        fx.store.upsert_deployment_target(&wsl_target).unwrap();
        bind_preset_to_target(&fx.store, &wsl_target.id, "p1").unwrap();

        let wsl_rec = reconcile_target_presets(
            &fx.store,
            &wsl_target.id,
            TargetReconcileOptions::default(),
        )
        .unwrap();
        assert!(!wsl_rec.ok);
        assert_eq!(wsl_rec.status, "target_offline");

        let (mut disabled_target, _) = fx.register_global_target("dis_t", "Disabled");
        disabled_target.enabled = false;
        fx.store.upsert_deployment_target(&disabled_target).unwrap();
        bind_preset_to_target(&fx.store, &disabled_target.id, "p1").unwrap();

        let dis_rec = reconcile_target_presets(
            &fx.store,
            &disabled_target.id,
            TargetReconcileOptions::default(),
        )
        .unwrap();
        assert!(!dis_rec.ok);
        assert_eq!(dis_rec.status, "target_disabled");
    }

    #[test]
    fn suggest_bindings_detects_default_minus_one_and_multi_preset_stack() {
        let fx = BindingsFixture::new();
        for s in ["d1", "d2", "d3", "d4", "d5", "a1", "a2", "a3", "extra"] {
            fx.add_skill(s);
        }
        fx.add_preset("p-default", "Default", &["d1", "d2", "d3", "d4", "d5"]);
        fx.add_preset("p-acu", "acumatica-dev", &["a1", "a2", "a3"]);
        fx.add_preset("p-tiny", "Tiny", &["extra"]);

        let (target, _) = fx.register_global_target("codex_s", "Codex Suggest");
        // Deploy Default minus d5 + all of acumatica-dev + 1 ad-hoc extra.
        for s in ["d1", "d2", "d3", "d4", "a1", "a2", "a3", "extra"] {
            target_deploy::deploy_skill_to_target(
                &fx.store,
                s,
                &target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
        }

        let suggestions = suggest_target_preset_bindings(&fx.store, Some(&target.id)).unwrap();
        assert_eq!(suggestions.len(), 2);
        let default_sug = suggestions.iter().find(|s| s.preset_id == "p-default").unwrap();
        assert_eq!(default_sug.matched_count, 4);
        assert_eq!(default_sug.effective_count, 5);
        assert_eq!(default_sug.suggested_exclusions, ["d5"]);
        let acu_sug = suggestions.iter().find(|s| s.preset_id == "p-acu").unwrap();
        assert_eq!(acu_sug.matched_count, 3);
        assert!(acu_sug.suggested_exclusions.is_empty());
    }

    #[test]
    fn preview_reconcile_impact_reports_surface_token_delta() {
        let fx = BindingsFixture::new();
        fx.add_skill("s-new");
        fx.add_preset("p-imp", "Impact Preset", &["s-new"]);
        let (target, _) = fx.register_global_target("impact_agent", "Impact Agent");
        bind_preset_to_target(&fx.store, &target.id, "p-imp").unwrap();

        let preview = preview_target_reconcile_impact(&fx.store, &target.id, false).unwrap();
        assert_eq!(preview.planned_additions, ["s-new"]);
        assert!(preview.planned_removals.is_empty());
        assert!(
            !preview.surface_impacts.is_empty(),
            "custom global target must map to its projected AgentSurface"
        );
        assert!(preview.surface_impacts[0].delta.token_delta > 0);
        assert_eq!(preview.surface_impacts[0].delta.newly_active.len(), 1);
    }

    #[test]
    fn open_read_only_on_pre_v12_db_reads_empty_bindings_and_drift_without_mutating() {
        let fx = BindingsFixture::new();
        fx.add_skill("s1");
        fx.add_preset("p1", "P1", &["s1"]);
        let (target, _) = fx.register_global_target("ro_agent", "ReadOnly Agent");

        // Simulate a pre-v12 database by dropping the v12 tables directly in SQLite.
        let db_path = central_repo::db_path();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "DROP TABLE IF EXISTS target_preset_exclusions;
                 DROP TABLE IF EXISTS target_preset_bindings;
                 DROP TABLE IF EXISTS preset_includes;
                 PRAGMA user_version = 11;",
            )
            .unwrap();
        }

        let ro_store = SkillStore::open_read_only(&db_path).unwrap();
        assert!(list_target_preset_bindings(&ro_store, Some(&target.id), None)
            .unwrap()
            .is_empty());
        assert!(list_target_preset_exclusions(&ro_store, Some(&target.id))
            .unwrap()
            .is_empty());
        assert!(preset_composition::list_all_preset_includes(&ro_store)
            .unwrap()
            .is_empty());
        let drift = evaluate_target_preset_drift(&ro_store, &target.id).unwrap();
        assert!(!drift.is_drifted);
        assert!(drift.bound_presets.is_empty());
        assert_eq!(drift.missing_count, 0);
        drop(ro_store);

        // Confirm read-only open did not migrate or recreate v12 tables.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let ver: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 11);
    }

    #[test]
    fn r1_codex2_concurrent_bind_and_reconcile_serialize_under_repo_lock() {
        let fx = BindingsFixture::new();
        fx.add_skill("s-base");
        fx.add_skill("s-extra");
        fx.add_preset("p-base", "Base", &["s-base"]);
        fx.add_preset("p-extra", "Extra", &["s-extra"]);
        let (target, dir) = fx.register_global_target("lock_agent", "Lock Agent");
        bind_preset_to_target(&fx.store, &target.id, "p-base").unwrap();
        for s in ["s-base", "s-extra"] {
            target_deploy::deploy_skill_to_target(
                &fx.store,
                s,
                &target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
        }

        // Thread 1 holds RepoLock and binds p-extra (which requires s-extra);
        // Thread 2 runs reconcile_target_presets(prune_extras: true) and MUST wait
        // for RepoLock, then observe the new binding and preserve s-extra.
        let db_path = central_repo::db_path();
        let holder = RepoLock::acquire_foreground("concurrent bind client").unwrap();
        let rec = std::thread::scope(|scope| {
            let db2 = db_path.clone();
            let tid = target.id.clone();
            let worker = scope.spawn(move || {
                let s2 = SkillStore::new(&db2).unwrap();
                reconcile_target_presets(
                    &s2,
                    &tid,
                    TargetReconcileOptions {
                        dry_run: false,
                        prune_extras: true,
                        allow_discard_copy_edits: false,
                    },
                )
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(
                !worker.is_finished(),
                "reconcile must wait for RepoLock before classifying drift"
            );
            bind_preset_to_target(&fx.store, &target.id, "p-extra").unwrap();
            drop(holder);
            worker.join().unwrap().unwrap()
        });
        assert!(rec.ok);
        assert!(rec.pruned.is_empty(), "newly bound s-extra must survive prune");
        assert!(dir.join("s-extra").is_dir());

        // Second interleaving: Thread 1 holds RepoLock and binds a sibling preset
        // sharing s-extra while Thread 2 calls unbind(p-extra, keep_deployed: false).
        fx.add_preset("p-sibling", "Sibling", &["s-extra"]);
        let holder2 = RepoLock::acquire_foreground("concurrent sibling bind").unwrap();
        let unbind_res = std::thread::scope(|scope| {
            let db2 = db_path.clone();
            let tid = target.id.clone();
            let worker = scope.spawn(move || {
                let s2 = SkillStore::new(&db2).unwrap();
                unbind_preset_from_target(&s2, &tid, "p-extra", false, false, false)
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(
                !worker.is_finished(),
                "unbind must wait for RepoLock before computing sibling union"
            );
            bind_preset_to_target(&fx.store, &target.id, "p-sibling").unwrap();
            drop(holder2);
            worker.join().unwrap().unwrap()
        });
        assert!(unbind_res.ok);
        assert!(unbind_res.preserved_shared_skill_ids.contains(&"s-extra".into()));
        assert!(dir.join("s-extra").is_dir(), "s-extra shared with newly bound sibling must survive");
    }

    #[test]
    fn r1_codex3_exclusions_stay_dormant_outside_bound_union_and_reawaken_on_rebind() {
        let fx = BindingsFixture::new();
        fx.add_skill("s1");
        fx.add_preset("p1", "P1", &["s1"]);
        let (target, dir) = fx.register_global_target("dormant_agent", "Dormant Agent");

        bind_preset_to_target(&fx.store, &target.id, "p1").unwrap();
        target_deploy::deploy_skill_to_target(
            &fx.store,
            "s1",
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        set_target_skill_exclusion(&fx.store, &target.id, "s1", true, Some("skip")).unwrap();

        // Unbind the last supplier with keep_deployed: true -> exclusion becomes dormant.
        let unbind =
            unbind_preset_from_target(&fx.store, &target.id, "p1", true, false, false).unwrap();
        assert!(unbind.ok);
        assert!(!unbind.binding_retained);
        assert!(dir.join("s1").is_dir());

        let drift = evaluate_target_preset_drift(&fx.store, &target.id).unwrap();
        assert!(!drift.is_drifted);
        assert_eq!(drift.excluded_present_count, 0);
        assert_eq!(drift.ad_hoc_extra_count, 1);

        // reconcile_all_bound_targets must not schedule removals for a target with 0 bindings.
        let all_rec =
            reconcile_all_bound_targets(&fx.store, None, TargetReconcileOptions::default())
                .unwrap();
        assert!(all_rec.is_empty());
        assert!(dir.join("s1").is_dir(), "kept deployment must survive dormant exclusion");

        // Re-binding p1 re-awakens the retained exclusion and removes s1 cleanly.
        bind_preset_to_target(&fx.store, &target.id, "p1").unwrap();
        let drift2 = evaluate_target_preset_drift(&fx.store, &target.id).unwrap();
        assert_eq!(drift2.excluded_present_count, 1);
        let rec2 =
            reconcile_target_presets(&fx.store, &target.id, TargetReconcileOptions::default())
                .unwrap();
        assert_eq!(rec2.undeployed.len(), 1);
        assert!(!dir.join("s1").exists());
    }

    #[test]
    fn r1_codex4_agy7_slot_exact_removals_preserve_disabled_and_foreign_and_report_multi_slot() {
        let fx = BindingsFixture::new();
        fx.add_skill("s-multi");
        fx.add_skill("s-miss-dis");
        fx.add_preset("p-core", "Core", &["s-miss-dis"]);

        let dir = fx.tmp.path().join("multi-agent");
        let disabled_dir = fx.tmp.path().join("multi-agent-disabled");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&disabled_dir).unwrap();
        let target = DeploymentTargetRecord {
            id: target_registry::agent_instance_target_id("hermes", "multi-slot-test"),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".into(),
            instance_key: Some("multi-slot-test".into()),
            project_id: None,
            display_name: "Hermes Multi Slot".into(),
            skills_dir: dir.to_string_lossy().to_string(),
            disabled_dir: Some(disabled_dir.to_string_lossy().to_string()),
            recursive_scan: true,
            sync_mode_override: Some("copy".into()),
            auto_link_identical: false,
            discovery_source: "manual".into(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        fx.store.upsert_deployment_target(&target).unwrap();
        bind_preset_to_target(&fx.store, &target.id, "p-core").unwrap();

        // AGY-W9-W1-7: disabled row with status="missing" must classify as Absent/Missing, NOT BlockedDisabled.
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-miss-dis".into(),
                skill_id: "s-miss-dis".into(),
                target_id: target.id.clone(),
                relative_path: "s-miss-dis".into(),
                target_path: disabled_dir.join("s-miss-dis").to_string_lossy().to_string(),
                mode: "copy".into(),
                enabled: false,
                status: "missing".into(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Deploy s-multi to team-a/s-multi, and seed a second discovered active slot
        // at team-b/s-multi with the same baseline OID + a local user edit.
        let dep_a = target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-multi",
            &target.id,
            TargetDeployOptions {
                category_rel_dir: Some("team-a".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let dep_a_row = fx
            .store
            .list_deployments_for_target(&target.id)
            .unwrap()
            .into_iter()
            .find(|d| Some(d.id.as_str()) == dep_a.deployment_id.as_deref())
            .unwrap();
        let slot_b_path = dir.join("team-b").join("s-multi");
        fs::create_dir_all(&slot_b_path).unwrap();
        fs::copy(
            Path::new(&dep_a.target_path).join("SKILL.md"),
            slot_b_path.join("SKILL.md"),
        )
        .unwrap();
        fs::write(slot_b_path.join("LOCAL_EDIT.md"), "user edit").unwrap();
        let dep_b_id = "dep-active-team-b".to_string();
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: dep_b_id.clone(),
                skill_id: "s-multi".into(),
                target_id: target.id.clone(),
                relative_path: "team-b/s-multi".into(),
                target_path: slot_b_path.to_string_lossy().to_string(),
                mode: "copy".into(),
                enabled: true,
                status: "ok".into(),
                synced_at: Some(1),
                last_error: None,
                source_hash: dep_a_row.source_hash.clone(),
                deployed_tree_oid: dep_a_row.deployed_tree_oid.clone(),
            })
            .unwrap();

        // Also place a disabled copy in disabled_dir AND a foreign slot for the same skill_id.
        let disabled_slot = disabled_dir.join("s-multi");
        fs::create_dir_all(&disabled_slot).unwrap();
        fs::write(disabled_slot.join("SKILL.md"), "disabled user copy").unwrap();
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-disabled-slot".into(),
                skill_id: "s-multi".into(),
                target_id: target.id.clone(),
                relative_path: "s-multi".into(),
                target_path: disabled_slot.to_string_lossy().to_string(),
                mode: "copy".into(),
                enabled: false,
                status: "ok".into(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();
        let foreign_slot = dir.join("foreign-s-multi");
        fs::create_dir_all(&foreign_slot).unwrap();
        fs::write(foreign_slot.join("SKILL.md"), "foreign content").unwrap();
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-foreign-slot".into(),
                skill_id: "s-multi".into(),
                target_id: target.id.clone(),
                relative_path: "foreign-s-multi".into(),
                target_path: foreign_slot.to_string_lossy().to_string(),
                mode: "copy".into(),
                enabled: true,
                status: "foreign_replaced".into(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        let drift = evaluate_target_preset_drift(&fx.store, &target.id).unwrap();
        assert_eq!(drift.missing_count, 1, "enabled=0 & status=missing must be Missing");
        assert_eq!(drift.blocked_disabled_count, 0);
        let multi_item = drift.items.iter().find(|i| i.skill_id == "s-multi").unwrap();
        assert_eq!(multi_item.active_deployment_ids.len(), 2);
        assert_eq!(multi_item.active_target_paths.len(), 2);

        // Remove the synthetic missing-disabled row so reconcile deploys s-miss-dis cleanly
        // and isolates blocked assertions strictly to edited slot team-b/s-multi.
        fx.store.delete_deployment("dep-miss-dis").unwrap();

        // Prune without discard override: removes unedited team-a, blocks edited team-b,
        // preserves disabled_dir copy and foreign slot!
        let rec1 = reconcile_target_presets(
            &fx.store,
            &target.id,
            TargetReconcileOptions {
                dry_run: false,
                prune_extras: true,
                allow_discard_copy_edits: false,
            },
        )
        .unwrap();
        assert_eq!(rec1.pruned.len(), 1);
        assert_eq!(rec1.pruned[0].deployment_id, dep_a.deployment_id);
        assert!(!Path::new(&dep_a.target_path).exists());
        assert_eq!(rec1.blocked.len(), 1);
        assert_eq!(rec1.blocked[0].deployment_id.as_deref(), Some(dep_b_id.as_str()));
        assert!(slot_b_path.exists());
        assert!(disabled_slot.is_dir(), "disabled_dir copy must be preserved");
        assert!(foreign_slot.is_dir(), "foreign_replaced slot must be preserved");

        // Retry prune with allow_discard_copy_edits: true -> removes team-b, STILL preserves disabled & foreign!
        let rec2 = reconcile_target_presets(
            &fx.store,
            &target.id,
            TargetReconcileOptions {
                dry_run: false,
                prune_extras: true,
                allow_discard_copy_edits: true,
            },
        )
        .unwrap();
        assert!(rec2.ok);
        assert_eq!(rec2.pruned.len(), 1);
        assert_eq!(rec2.pruned[0].deployment_id.as_deref(), Some(dep_b_id.as_str()));
        assert!(!slot_b_path.exists());
        assert!(disabled_slot.is_dir(), "disabled_dir copy must still survive");
        assert!(foreign_slot.is_dir(), "foreign_replaced slot must still survive");
    }

    #[test]
    fn r1_agy2_codex5_unbind_fails_closed_on_disabled_offline_and_retains_binding_on_partial_retry() {
        let fx = BindingsFixture::new();
        for s in ["s-clean", "s-edited", "s-shared", "s-shared-excl"] {
            fx.add_skill(s);
        }
        fx.add_preset("p-rem", "Remove Me", &["s-clean", "s-edited", "s-shared", "s-shared-excl"]);
        fx.add_preset("p-keep", "Keep Me", &["s-shared", "s-shared-excl"]);

        let (mut target, dir) = fx.register_global_target("unbind_agent", "Unbind Agent");
        bind_preset_to_target(&fx.store, &target.id, "p-rem").unwrap();
        bind_preset_to_target(&fx.store, &target.id, "p-keep").unwrap();
        set_target_skill_exclusion(&fx.store, &target.id, "s-shared-excl", true, Some("excluded"))
            .unwrap();
        for s in ["s-clean", "s-edited", "s-shared", "s-shared-excl"] {
            target_deploy::deploy_skill_to_target(
                &fx.store,
                s,
                &target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
        }
        fs::write(dir.join("s-edited").join("LOCAL.md"), "unsaved edit").unwrap();

        // 1. Disabled target fails closed on keep_deployed: false without mutating DB or disk.
        target.enabled = false;
        fx.store.upsert_deployment_target(&target).unwrap();
        let dis = unbind_preset_from_target(&fx.store, &target.id, "p-rem", false, false, false)
            .unwrap();
        assert!(!dis.ok);
        assert_eq!(dis.status, "target_disabled");
        assert!(dis.binding_retained);
        assert!(dir.join("s-clean").is_dir());
        assert_eq!(
            list_target_preset_bindings(&fx.store, Some(&target.id), Some("p-rem"))
                .unwrap()
                .len(),
            1
        );

        // Re-enable target; first unbind attempt blocks on s-edited and retains binding for retry!
        // Also verify AGY-W9-W1-2: excluded sibling skill s-shared-excl is NOT in preserved_shared_skill_ids.
        target.enabled = true;
        fx.store.upsert_deployment_target(&target).unwrap();
        let part = unbind_preset_from_target(&fx.store, &target.id, "p-rem", false, false, false)
            .unwrap();
        assert!(!part.ok);
        assert_eq!(part.status, "partial");
        assert!(part.binding_retained);
        assert!(part.undeployed_skill_ids.contains(&"s-clean".into()));
        assert!(part.undeployed_skill_ids.contains(&"s-shared-excl".into()));
        assert_eq!(part.preserved_shared_skill_ids, ["s-shared"]);
        assert_eq!(part.blocked.len(), 1);
        assert_eq!(part.blocked[0].skill_id, "s-edited");
        assert!(!dir.join("s-clean").exists());
        assert!(dir.join("s-edited").is_dir());
        assert!(dir.join("s-shared").is_dir());

        // Retry with allow_discard_copy_edits: true -> removes s-edited and finally removes binding!
        let retry = unbind_preset_from_target(&fx.store, &target.id, "p-rem", false, true, false)
            .unwrap();
        assert!(retry.ok);
        assert_eq!(retry.status, "ok");
        assert!(!retry.binding_retained);
        assert_eq!(retry.undeployed_skill_ids, ["s-edited"]);
        assert!(!dir.join("s-edited").exists());
        assert!(dir.join("s-shared").is_dir());
        assert!(
            list_target_preset_bindings(&fx.store, Some(&target.id), Some("p-rem"))
                .unwrap()
                .is_empty()
        );

        // 2. Offline WSL target: keep_deployed: false fails closed; keep_deployed: true removes binding only.
        let wsl_target = DeploymentTargetRecord {
            id: target_registry::agent_instance_target_id("freehand", "wsl:stopped_unbind"),
            kind: TargetKind::AgentInstance,
            agent_key: "freehand".into(),
            instance_key: Some("wsl:stopped_unbind".into()),
            project_id: None,
            display_name: "WSL Stopped".into(),
            skills_dir: r"\\wsl.localhost\stopped_unbind\home\u\.freehand\skills".into(),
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
        fx.store.upsert_deployment_target(&wsl_target).unwrap();
        bind_preset_to_target(&fx.store, &wsl_target.id, "p-keep").unwrap();
        let wsl_fail =
            unbind_preset_from_target(&fx.store, &wsl_target.id, "p-keep", false, false, false)
                .unwrap();
        assert!(!wsl_fail.ok);
        assert_eq!(wsl_fail.status, "target_offline");
        assert!(wsl_fail.binding_retained);
        let wsl_keep =
            unbind_preset_from_target(&fx.store, &wsl_target.id, "p-keep", true, false, false)
                .unwrap();
        assert!(wsl_keep.ok);
        assert!(!wsl_keep.binding_retained);
    }

    #[test]
    fn r1_agy5_codex8_reconcile_undeploys_before_deploy_and_detects_dry_run_intra_batch_collisions() {
        let fx = BindingsFixture::new();
        // Two missing skills with distinct folders but identical frontmatter name "collide-name".
        for (id, folder) in [("s-dup-a", "dup-a"), ("s-dup-b", "dup-b")] {
            let dir = central_repo::skills_dir().join(folder);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                "---\nname: collide-name\ndescription: colliding skill\n---\n",
            )
            .unwrap();
            let hash = crate::core::content_hash::hash_directory(&dir).ok();
            fx.store
                .insert_skill(&SkillRecord {
                    id: id.into(),
                    name: "collide-name".into(),
                    description: Some("colliding skill".into()),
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
        fx.add_preset("p-dup", "Dup Preset", &["s-dup-a", "s-dup-b"]);
        let (target, dir) = fx.register_global_target("batch_agent", "Batch Agent");
        bind_preset_to_target(&fx.store, &target.id, "p-dup").unwrap();

        // Dry-run reconcile, impact preview, and live reconcile ALL report the intra-batch collision!
        let dry = reconcile_target_presets(
            &fx.store,
            &target.id,
            TargetReconcileOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(dry.ok);
        assert!(
            !dry.identity_warnings.is_empty(),
            "dry-run reconcile must report intra-batch frontmatter name collision"
        );
        assert!(!dir.join("dup-a").exists() && !dir.join("dup-b").exists());

        let preview = preview_target_reconcile_impact(&fx.store, &target.id, false).unwrap();
        assert_eq!(preview.identity_warnings.len(), dry.identity_warnings.len());

        let live =
            reconcile_target_presets(&fx.store, &target.id, TargetReconcileOptions::default())
                .unwrap();
        assert!(live.ok);
        assert!(!live.identity_warnings.is_empty());

        // Undeploy-before-deploy: exclude s-old occupying slot `same-slot` while adding s-new
        // whose folder slug is also `same-slot` -> succeeds in one live reconcile!
        let old_dir = central_repo::skills_dir().join("old-parent").join("same-slot");
        let new_dir = central_repo::skills_dir().join("new-parent").join("same-slot");
        for (id, d) in [("s-old-slot", &old_dir), ("s-new-slot", &new_dir)] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("SKILL.md"), format!("---\nname: {id}\n---\n")).unwrap();
            let hash = crate::core::content_hash::hash_directory(d).ok();
            fx.store
                .insert_skill(&SkillRecord {
                    id: id.into(),
                    name: id.into(),
                    description: None,
                    source_type: "local".into(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: d.to_string_lossy().to_string(),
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
        let (target2, dir2) = fx.register_global_target("order_agent", "Order Agent");
        fx.add_preset("p-swap", "Swap", &["s-old-slot", "s-new-slot"]);
        bind_preset_to_target(&fx.store, &target2.id, "p-swap").unwrap();
        target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-old-slot",
            &target2.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        set_target_skill_exclusion(&fx.store, &target2.id, "s-old-slot", true, Some("replaced"))
            .unwrap();
        // AGY-W9-W1-5 + CODEX-W9-W1-7: impact preview, dry-run reconcile, and
        // live reconcile must ALL agree on same-slot exclude-and-replace
        // (`0` blocked conflicts, `1` deployed, `1` removed).
        let swap_preview = preview_target_reconcile_impact(&fx.store, &target2.id, false).unwrap();
        assert_eq!(swap_preview.target_status, "ready");
        assert!(
            swap_preview.blocked_additions.is_empty() && swap_preview.blocked_removals.is_empty(),
            "impact preview must treat projected released slot as vacated: {swap_preview:?}"
        );
        assert_eq!(swap_preview.planned_removals, ["s-old-slot"]);
        assert_eq!(swap_preview.planned_removal_paths.len(), 1);
        assert_eq!(swap_preview.planned_additions, ["s-new-slot"]);

        let swap_dry = reconcile_target_presets(
            &fx.store,
            &target2.id,
            TargetReconcileOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            swap_dry.ok && swap_dry.blocked.is_empty(),
            "dry-run reconcile must treat projected released slot as vacated: {swap_dry:?}"
        );
        assert_eq!(swap_dry.undeployed.len(), 1);
        assert_eq!(swap_dry.deployed.len(), 1);
        // Dry-run must not mutate disk.
        assert!(fs::read_to_string(dir2.join("same-slot/SKILL.md"))
            .unwrap()
            .contains("s-old-slot"));

        let swap_rec =
            reconcile_target_presets(&fx.store, &target2.id, TargetReconcileOptions::default())
                .unwrap();
        assert!(swap_rec.ok, "undeploy-before-deploy must avoid TargetConflict: {swap_rec:?}");
        assert!(swap_rec.blocked.is_empty());
        assert_eq!(swap_rec.undeployed.len(), 1);
        assert_eq!(swap_rec.deployed.len(), 1);
        assert!(fs::read_to_string(dir2.join("same-slot/SKILL.md"))
            .unwrap()
            .contains("s-new-slot"));
    }

    #[test]
    fn r1_agy1_codex6_codex7_codex16_project_surface_preview_preflight_parity_and_non_waking_source()
    {
        let fx = BindingsFixture::new();
        fx.add_skill("s-proj-ok");
        fx.add_skill("s-proj-conflict");
        fx.add_skill("s-proj-edited");

        // Offline WSL source skill (`CODEX-W9-W1-16`): must fail preflight cleanly without waking/reading disk.
        fx.store
            .insert_skill(&SkillRecord {
                id: "s-offline-src".into(),
                name: "s-offline-src".into(),
                description: None,
                source_type: "local".into(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: r"\\wsl.localhost\stopped_src_distro\home\u\skills\s-offline-src"
                    .into(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".into(),
                update_status: "local_only".into(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();

        // Register a project with `.claude/skills` AND shared `.agents/skills` ProjectDir targets.
        let project_root = fx.tmp.path().join("my-project");
        let claude_proj_dir = project_root.join(".claude").join("skills");
        let shared_proj_dir = project_root.join(".agents").join("skills");
        fs::create_dir_all(&claude_proj_dir).unwrap();
        fs::create_dir_all(&shared_proj_dir).unwrap();
        fx.store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: "proj-1".into(),
                name: "My Project".into(),
                path: project_root.to_string_lossy().to_string(),
                workspace_type: "project".into(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Enable built-in claude_code + codex adapters so their surfaces inspect project roots.
        fx.store.set_setting("disabled_tools", "[]").unwrap();

        let claude_target = DeploymentTargetRecord {
            id: target_registry::project_dir_target_id("proj-1", ".claude/skills"),
            kind: TargetKind::ProjectDir,
            agent_key: "claude_code".into(),
            instance_key: None,
            project_id: Some("proj-1".into()),
            display_name: "My Project (.claude/skills)".into(),
            skills_dir: claude_proj_dir.to_string_lossy().to_string(),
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
        let shared_target = DeploymentTargetRecord {
            id: target_registry::project_dir_target_id("proj-1", ".agents/skills"),
            kind: TargetKind::ProjectDir,
            agent_key: "shared_agents".into(),
            instance_key: None,
            project_id: Some("proj-1".into()),
            display_name: "My Project (.agents/skills)".into(),
            skills_dir: shared_proj_dir.to_string_lossy().to_string(),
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
        fx.store.upsert_deployment_target(&claude_target).unwrap();
        fx.store.upsert_deployment_target(&shared_target).unwrap();

        // Occupy s-proj-conflict with an unmanaged dir so deploy preflight refuses it (`CODEX-W9-W1-7`).
        let conflict_slot = claude_proj_dir.join("s-proj-conflict");
        fs::create_dir_all(&conflict_slot).unwrap();
        fs::write(conflict_slot.join("SKILL.md"), "unmanaged user skill").unwrap();

        // Deploy s-proj-edited as an extra and edit it so removal preflight refuses it (`CODEX-W9-W1-7`).
        target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-proj-edited",
            &claude_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        fs::write(claude_proj_dir.join("s-proj-edited").join("EDIT.md"), "dirty").unwrap();

        fx.add_preset(
            "p-proj",
            "Project Preset",
            &["s-proj-ok", "s-proj-conflict", "s-offline-src"],
        );
        bind_preset_to_target(&fx.store, &claude_target.id, "p-proj").unwrap();
        bind_preset_to_target(&fx.store, &shared_target.id, "p-proj").unwrap();

        let claude_preview =
            preview_target_reconcile_impact(&fx.store, &claude_target.id, true).unwrap();
        assert_eq!(claude_preview.target_status, "ready");
        // Only s-proj-ok passed preflight; s-proj-conflict and s-offline-src are blocked!
        assert_eq!(claude_preview.planned_additions, ["s-proj-ok"]);
        assert!(claude_preview.planned_removals.is_empty());
        assert_eq!(claude_preview.blocked_removals.len(), 1);
        assert_eq!(claude_preview.blocked_removals[0].skill_id, "s-proj-edited");
        assert!(claude_preview
            .blocked_additions
            .iter()
            .any(|b| b.skill_id == "s-offline-src" && b.action == "blocked_source_offline"));
        assert!(claude_preview
            .blocked_additions
            .iter()
            .any(|b| b.skill_id == "s-proj-conflict" && b.action == "blocked_conflict"));
        // AGY-W9-W1-1 + CODEX-W9-W1-6: Claude Code surface sees project-relative root delta!
        let claude_surface = claude_preview
            .surface_impacts
            .iter()
            .find(|s| s.surface_id == "claude_code")
            .expect("claude_code surface must resolve project .claude/skills root");
        assert!(claude_surface.delta.token_delta > 0);
        assert_eq!(claude_surface.delta.newly_active.len(), 1);

        // Shared project root `.agents/skills` impacts multiple reader surfaces (e.g. codex, gemini, etc.).
        let shared_preview =
            preview_target_reconcile_impact(&fx.store, &shared_target.id, false).unwrap();
        assert!(
            shared_preview.surface_impacts.len() >= 2,
            "shared .agents/skills root must match multiple reader surfaces: {:?}",
            shared_preview
                .surface_impacts
                .iter()
                .map(|s| &s.surface_id)
                .collect::<Vec<_>>()
        );

        // Disabled target returns explicit target_disabled with empty plans (`CODEX-W9-W1-7`).
        let mut dis_target = claude_target.clone();
        dis_target.enabled = false;
        fx.store.upsert_deployment_target(&dis_target).unwrap();
        let dis_preview =
            preview_target_reconcile_impact(&fx.store, &dis_target.id, true).unwrap();
        assert_eq!(dis_preview.target_status, "target_disabled");
        assert!(dis_preview.planned_additions.is_empty());
        assert!(dis_preview.surface_impacts.is_empty());
    }

    #[test]
    fn r2_item_b_dry_run_reconcile_and_unbind_never_create_repo_lock_and_work_read_only() {
        let fx = BindingsFixture::new();
        fx.add_skill("s-dry-1");
        fx.add_skill("s-dry-2");
        fx.add_preset("p-dry", "Dry Preset", &["s-dry-1", "s-dry-2"]);
        let (target, _dir) = fx.register_global_target("dry_agent", "Dry Agent");
        bind_preset_to_target(&fx.store, &target.id, "p-dry").unwrap();
        target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-dry-1",
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();

        // Remove any lock file created during fixture setup.
        let lock_path = central_repo::base_dir().join(".skills-manager.lock");
        if lock_path.exists() {
            fs::remove_file(&lock_path).unwrap();
        }
        assert!(!lock_path.exists());

        // 1. All 3 dry-run calls on regular store leave zero `.skills-manager.lock` file.
        let rec_one = reconcile_target_presets(
            &fx.store,
            &target.id,
            TargetReconcileOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(rec_one.dry_run && rec_one.deployed.len() == 1);
        let rec_all = reconcile_all_bound_targets(
            &fx.store,
            None,
            TargetReconcileOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rec_all.len(), 1);
        let unbind_dry =
            unbind_preset_from_target(&fx.store, &target.id, "p-dry", false, false, true).unwrap();
        assert!(unbind_dry.dry_run && unbind_dry.undeployed_skill_ids == ["s-dry-1"]);
        assert!(
            !lock_path.exists(),
            "dry-run reconcile/unbind must NEVER create .skills-manager.lock"
        );

        // 2. All 3 dry-run calls also succeed on `SkillStore::open_read_only` with zero disk/DB writes.
        let db_path = central_repo::db_path();
        let db_bytes_before = fs::read(&db_path).unwrap();
        let ro_store = SkillStore::open_read_only(&db_path).unwrap();

        let ro_one = reconcile_target_presets(
            &ro_store,
            &target.id,
            TargetReconcileOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ro_one.dry_run && ro_one.deployed.len() == 1);
        let ro_all = reconcile_all_bound_targets(
            &ro_store,
            None,
            TargetReconcileOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ro_all.len(), 1);
        let ro_unbind =
            unbind_preset_from_target(&ro_store, &target.id, "p-dry", false, false, true).unwrap();
        assert!(ro_unbind.dry_run && ro_unbind.undeployed_skill_ids == ["s-dry-1"]);
        assert!(
            !lock_path.exists(),
            "read-only dry-run must NEVER create .skills-manager.lock"
        );
        assert_eq!(
            fs::read(&db_path).unwrap(),
            db_bytes_before,
            "read-only dry-run must leave SQLite file byte-identical"
        );
    }

    #[test]
    fn r2_item_d_surviving_reader_db_only_release_projects_zero_physical_effective_load_delta() {
        let fx = BindingsFixture::new();
        fx.add_skill("s-shared-slot");
        fx.add_preset("p-shared-slot", "Shared Slot", &["s-shared-slot"]);
        fx.store.set_setting("disabled_tools", "[]").unwrap();

        // Two targets pointing at the exact same physical `~/.claude/skills` dir.
        let claude_dir = fx.tmp.path().join("home").join(".claude").join("skills");
        fs::create_dir_all(&claude_dir).unwrap();
        let primary = DeploymentTargetRecord {
            id: target_registry::global_target_id("claude_code"),
            kind: TargetKind::GlobalAgent,
            agent_key: "claude_code".into(),
            instance_key: None,
            project_id: None,
            display_name: "Claude Code".into(),
            skills_dir: claude_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".into()),
            auto_link_identical: false,
            discovery_source: "builtin".into(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let mirror = DeploymentTargetRecord {
            id: "instance:claude_code:mirror".into(),
            kind: TargetKind::AgentInstance,
            agent_key: "claude_code".into(),
            instance_key: Some("mirror".into()),
            project_id: None,
            display_name: "Claude Code Mirror".into(),
            skills_dir: claude_dir.to_string_lossy().to_string(),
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
        fx.store.upsert_deployment_target(&primary).unwrap();
        fx.store.upsert_deployment_target(&mirror).unwrap();

        // Deploy to both targets so `mirror` acts as a surviving reader on disk.
        target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-shared-slot",
            &primary.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-shared-slot",
            &mirror.id,
            TargetDeployOptions::default(),
        )
        .unwrap();

        bind_preset_to_target(&fx.store, &primary.id, "p-shared-slot").unwrap();
        set_target_skill_exclusion(&fx.store, &primary.id, "s-shared-slot", true, Some("db release"))
            .unwrap();

        let before_surface = effective_load::evaluate_surface(
            &fx.store,
            "claude_code",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: true,
            },
        )
        .unwrap();
        let preview = preview_target_reconcile_impact(&fx.store, &primary.id, false).unwrap();
        assert_eq!(preview.planned_removals, ["s-shared-slot"]);
        assert!(
            preview.planned_removal_paths.is_empty(),
            "DB-only release with surviving reader must not claim physical path removal: {:?}",
            preview.planned_removal_paths
        );
        let impact = preview
            .surface_impacts
            .iter()
            .find(|s| s.surface_id == "claude_code")
            .expect("claude_code surface impact");
        assert_eq!(
            impact.delta.token_delta, 0,
            "surviving reader keeps disk entry intact so physical token delta must be 0"
        );
        assert_eq!(impact.delta.before_tokens, before_surface.budget.total_tokens);
        assert_eq!(impact.delta.after_tokens, before_surface.budget.total_tokens);

        // Execute live reconcile and confirm actual post-reconcile surface matches preview verbatim.
        let live =
            reconcile_target_presets(&fx.store, &primary.id, TargetReconcileOptions::default())
                .unwrap();
        assert!(live.ok);
        assert!(claude_dir.join("s-shared-slot/SKILL.md").is_file());
        let after_surface = effective_load::evaluate_surface(
            &fx.store,
            "claude_code",
            &EffectiveLoadOptions {
                project_id: None,
                include_vendor_tiers: true,
            },
        )
        .unwrap();
        assert_eq!(after_surface.budget.total_tokens, impact.delta.after_tokens);

        // Now verify that with `mirror` still owning `s-shared-slot` on disk,
        // adding a DIFFERENT skill occupying the same folder slug `s-shared-slot`
        // is STILL blocked across preview, dry-run, and live reconcile (because
        // `physical_removed == false` must never treat a surviving reader's slot
        // as `TargetState::Absent`).
        let alt_dir = central_repo::skills_dir()
            .join("alt-parent")
            .join("s-shared-slot");
        fs::create_dir_all(&alt_dir).unwrap();
        fs::write(alt_dir.join("SKILL.md"), "---\nname: s-shared-slot-alt\n---\n").unwrap();
        let alt_hash = crate::core::content_hash::hash_directory(&alt_dir).ok();
        fx.store
            .insert_skill(&SkillRecord {
                id: "s-shared-slot-alt".into(),
                name: "s-shared-slot-alt".into(),
                description: None,
                source_type: "local".into(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: alt_dir.to_string_lossy().to_string(),
                content_hash: alt_hash,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".into(),
                update_status: "local_only".into(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-shared-slot",
            &primary.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        fx.store
            .add_skill_to_scenario("p-shared-slot", "s-shared-slot-alt")
            .unwrap();

        let alt_preview = preview_target_reconcile_impact(&fx.store, &primary.id, false).unwrap();
        assert!(
            alt_preview.planned_additions.is_empty(),
            "surviving reader must block same-slot replacement in preview: {alt_preview:?}"
        );
        assert!(
            alt_preview
                .blocked_additions
                .iter()
                .any(|b| b.skill_id == "s-shared-slot-alt" && b.action == "blocked_conflict"),
            "expected blocked_conflict for s-shared-slot-alt in preview: {alt_preview:?}"
        );
        let alt_dry = reconcile_target_presets(
            &fx.store,
            &primary.id,
            TargetReconcileOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!alt_dry.ok && alt_dry.deployed.is_empty());
        assert!(alt_dry
            .blocked
            .iter()
            .any(|b| b.skill_id == "s-shared-slot-alt" && b.action == "blocked_conflict"));
        assert!(fs::read_to_string(claude_dir.join("s-shared-slot/SKILL.md"))
            .unwrap()
            .contains("s-shared-slot"));
    }

    #[test]
    fn r2_item_f_multi_root_surface_removal_preview_matches_actual_before_after_in_both_directions()
    {
        let fx = BindingsFixture::new();
        fx.add_skill("s-multi-root");
        fx.add_preset("p-multi-root", "Multi Root", &["s-multi-root"]);
        fx.store.set_setting("disabled_tools", "[]").unwrap();

        let home = fx.tmp.path().join("home");
        let shared_dir = home.join(".agents").join("skills");
        let gemini_dir = home.join(".gemini").join("skills");
        let claude_global_dir = home.join(".claude").join("skills");
        let project_root = fx.tmp.path().join("multi-root-proj");
        let claude_proj_dir = project_root.join(".claude").join("skills");
        for d in [&shared_dir, &gemini_dir, &claude_global_dir, &claude_proj_dir] {
            fs::create_dir_all(d).unwrap();
        }

        fx.store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: "proj-multi".into(),
                name: "Multi Root Proj".into(),
                path: project_root.to_string_lossy().to_string(),
                workspace_type: "project".into(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let shared_target = DeploymentTargetRecord {
            id: target_registry::SHARED_USER_AGENTS_TARGET_ID.into(),
            kind: TargetKind::SharedDir,
            agent_key: "shared_agents".into(),
            instance_key: None,
            project_id: None,
            display_name: "Shared Agents".into(),
            skills_dir: shared_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".into()),
            auto_link_identical: false,
            discovery_source: "builtin".into(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let gemini_target = DeploymentTargetRecord {
            id: target_registry::global_target_id("gemini_cli"),
            kind: TargetKind::GlobalAgent,
            agent_key: "gemini_cli".into(),
            instance_key: None,
            project_id: None,
            display_name: "Gemini CLI".into(),
            skills_dir: gemini_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".into()),
            auto_link_identical: false,
            discovery_source: "builtin".into(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let claude_global_target = DeploymentTargetRecord {
            id: target_registry::global_target_id("claude_code"),
            kind: TargetKind::GlobalAgent,
            agent_key: "claude_code".into(),
            instance_key: None,
            project_id: None,
            display_name: "Claude Code".into(),
            skills_dir: claude_global_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".into()),
            auto_link_identical: false,
            discovery_source: "builtin".into(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let claude_proj_target = DeploymentTargetRecord {
            id: target_registry::project_dir_target_id("proj-multi", ".claude/skills"),
            kind: TargetKind::ProjectDir,
            agent_key: "claude_code".into(),
            instance_key: None,
            project_id: Some("proj-multi".into()),
            display_name: "Multi Root Proj (.claude/skills)".into(),
            skills_dir: claude_proj_dir.to_string_lossy().to_string(),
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
        for t in [
            &shared_target,
            &gemini_target,
            &claude_global_target,
            &claude_proj_target,
        ] {
            fx.store.upsert_deployment_target(t).unwrap();
        }

        // Direction 1 (project -> global unshadow on `claude_code`):
        // Deploy same skill to BOTH project `.claude/skills` (rank 0 winner)
        // and global `~/.claude/skills` (rank 1 shadowed).
        for tid in [&claude_proj_target.id, &claude_global_target.id] {
            target_deploy::deploy_skill_to_target(
                &fx.store,
                "s-multi-root",
                tid,
                TargetDeployOptions::default(),
            )
            .unwrap();
        }
        bind_preset_to_target(&fx.store, &claude_proj_target.id, "p-multi-root").unwrap();
        set_target_skill_exclusion(
            &fx.store,
            &claude_proj_target.id,
            "s-multi-root",
            true,
            Some("remove project override"),
        )
        .unwrap();

        let proj_opts = EffectiveLoadOptions {
            project_id: Some("proj-multi".into()),
            include_vendor_tiers: true,
        };
        let claude_before =
            effective_load::evaluate_surface(&fx.store, "claude_code", &proj_opts).unwrap();
        assert_eq!(claude_before.counts.shadowed, 1);

        let proj_preview =
            preview_target_reconcile_impact(&fx.store, &claude_proj_target.id, false).unwrap();
        let proj_delta = proj_preview
            .surface_impacts
            .iter()
            .find(|s| s.surface_id == "claude_code")
            .expect("claude_code surface impact")
            .delta
            .clone();
        assert_eq!(
            proj_delta.newly_unshadowed.len(),
            1,
            "removing higher-precedence project placement must unshadow global placement: {proj_delta:?}"
        );
        assert_eq!(
            proj_delta.newly_unshadowed[0].target_id.as_deref(),
            Some(claude_global_target.id.as_str())
        );

        reconcile_target_presets(
            &fx.store,
            &claude_proj_target.id,
            TargetReconcileOptions::default(),
        )
        .unwrap();
        let claude_after =
            effective_load::evaluate_surface(&fx.store, "claude_code", &proj_opts).unwrap();
        assert_eq!(claude_after.counts.shadowed, 0);
        assert_eq!(claude_after.budget.total_tokens, proj_delta.after_tokens);

        // Direction 2 (lower-precedence shadowed root vs higher-precedence winner on `gemini_cli`):
        // Deploy same skill to BOTH `shared:user_agents` (`~/.agents/skills`, rank 0 winner)
        // and `global:gemini_cli` (`~/.gemini/skills`, rank 1 shadowed).
        for tid in [&shared_target.id, &gemini_target.id] {
            target_deploy::deploy_skill_to_target(
                &fx.store,
                "s-multi-root",
                tid,
                TargetDeployOptions::default(),
            )
            .unwrap();
            bind_preset_to_target(&fx.store, tid, "p-multi-root").unwrap();
        }
        let gem_opts = EffectiveLoadOptions {
            project_id: None,
            include_vendor_tiers: true,
        };
        let gem_before =
            effective_load::evaluate_surface(&fx.store, "gemini_cli", &gem_opts).unwrap();
        assert_eq!(gem_before.counts.shadowed, 1);

        // 2a: Removing the SHADOWED lower-precedence `global:gemini_cli` copy must NOT
        // remove the higher-precedence `shared:user_agents` winner (`newly_unshadowed` empty, `token_delta == 0`).
        set_target_skill_exclusion(
            &fx.store,
            &gemini_target.id,
            "s-multi-root",
            true,
            Some("drop shadowed copy"),
        )
        .unwrap();
        let gem_shadowed_preview =
            preview_target_reconcile_impact(&fx.store, &gemini_target.id, false).unwrap();
        let gem_shadowed_delta = gem_shadowed_preview
            .surface_impacts
            .iter()
            .find(|s| s.surface_id == "gemini_cli")
            .expect("gemini_cli surface impact")
            .delta
            .clone();
        assert!(
            gem_shadowed_delta.newly_unshadowed.is_empty(),
            "removing shadowed lower-precedence copy must NOT unshadow anything: {gem_shadowed_delta:?}"
        );
        assert_eq!(gem_shadowed_delta.token_delta, 0);
        reconcile_target_presets(&fx.store, &gemini_target.id, TargetReconcileOptions::default())
            .unwrap();
        let gem_after_shadowed =
            effective_load::evaluate_surface(&fx.store, "gemini_cli", &gem_opts).unwrap();
        assert_eq!(gem_after_shadowed.counts.shadowed, 0);
        assert_eq!(
            gem_after_shadowed.budget.total_tokens,
            gem_shadowed_delta.after_tokens
        );

        // 2b: Re-deploy to `global:gemini_cli`, then remove the higher-precedence
        // `shared:user_agents` winner -> unshadows `global:gemini_cli`!
        set_target_skill_exclusion(&fx.store, &gemini_target.id, "s-multi-root", false, None)
            .unwrap();
        reconcile_target_presets(&fx.store, &gemini_target.id, TargetReconcileOptions::default())
            .unwrap();
        set_target_skill_exclusion(
            &fx.store,
            &shared_target.id,
            "s-multi-root",
            true,
            Some("drop shared winner"),
        )
        .unwrap();
        let shared_winner_preview =
            preview_target_reconcile_impact(&fx.store, &shared_target.id, false).unwrap();
        let shared_winner_delta = shared_winner_preview
            .surface_impacts
            .iter()
            .find(|s| s.surface_id == "gemini_cli")
            .expect("gemini_cli surface impact")
            .delta
            .clone();
        assert_eq!(
            shared_winner_delta.newly_unshadowed.len(),
            1,
            "removing higher-precedence shared winner must unshadow global:gemini_cli: {shared_winner_delta:?}"
        );
        assert_eq!(
            shared_winner_delta.newly_unshadowed[0].target_id.as_deref(),
            Some(gemini_target.id.as_str())
        );
        reconcile_target_presets(&fx.store, &shared_target.id, TargetReconcileOptions::default())
            .unwrap();
        let gem_after_winner =
            effective_load::evaluate_surface(&fx.store, "gemini_cli", &gem_opts).unwrap();
        assert_eq!(gem_after_winner.counts.shadowed, 0);
        assert_eq!(
            gem_after_winner.budget.total_tokens,
            shared_winner_delta.after_tokens
        );
    }

    #[test]
    fn r2_item_d_stale_active_row_with_already_absent_slot_allows_replacement_in_all_paths() {
        let fx = BindingsFixture::new();
        let old_dir = central_repo::skills_dir().join("old-stale").join("same-slot");
        let new_dir = central_repo::skills_dir().join("new-stale").join("same-slot");
        for (id, d) in [("s-stale-old", &old_dir), ("s-stale-new", &new_dir)] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("SKILL.md"), format!("---\nname: {id}\n---\n")).unwrap();
            let hash = crate::core::content_hash::hash_directory(d).ok();
            fx.store
                .insert_skill(&SkillRecord {
                    id: id.into(),
                    name: id.into(),
                    description: None,
                    source_type: "local".into(),
                    source_ref: None,
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: d.to_string_lossy().to_string(),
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

        let (target, dir) = fx.register_global_target("stale_slot_agent", "Stale Slot Agent");
        fx.add_preset("p-stale-swap", "Stale Swap", &["s-stale-old", "s-stale-new"]);
        bind_preset_to_target(&fx.store, &target.id, "p-stale-swap").unwrap();
        target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-stale-old",
            &target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(dir.join("same-slot/SKILL.md").is_file());

        // Externally remove the deployed directory while leaving the active SQLite
        // deployment row intact, then exclude `s-stale-old` so `s-stale-new`
        // should replace the slot in one pass.
        fs::remove_dir_all(dir.join("same-slot")).unwrap();
        set_target_skill_exclusion(&fx.store, &target.id, "s-stale-old", true, Some("replaced"))
            .unwrap();

        // 1. Impact preview: 0 blocked conflicts, replacement planned, and 0 physical
        //    removal paths reported for the already-absent slot.
        let preview = preview_target_reconcile_impact(&fx.store, &target.id, false).unwrap();
        assert_eq!(preview.target_status, "ready");
        assert!(
            preview.blocked_additions.is_empty() && preview.blocked_removals.is_empty(),
            "stale absent slot must not block replacement in impact preview: {preview:?}"
        );
        assert_eq!(preview.planned_removals, ["s-stale-old"]);
        assert!(
            preview.planned_removal_paths.is_empty(),
            "already-absent slot must report 0 physical removal paths: {:?}",
            preview.planned_removal_paths
        );
        assert_eq!(preview.planned_additions, ["s-stale-new"]);

        // 2. Dry-run reconcile agrees verbatim (0 blocked, 1 undeployed DB row, 1 deployed).
        let dry = reconcile_target_presets(
            &fx.store,
            &target.id,
            TargetReconcileOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            dry.ok && dry.blocked.is_empty(),
            "stale absent slot must not block replacement in dry-run reconcile: {dry:?}"
        );
        assert_eq!(dry.undeployed.len(), 1);
        assert_eq!(dry.deployed.len(), 1);
        assert!(!dir.join("same-slot").exists());

        // 3. Live reconcile agrees verbatim and writes `s-stale-new` to disk.
        let live =
            reconcile_target_presets(&fx.store, &target.id, TargetReconcileOptions::default())
                .unwrap();
        assert!(live.ok && live.blocked.is_empty(), "{live:?}");
        assert_eq!(live.undeployed.len(), 1);
        assert_eq!(live.deployed.len(), 1);
        assert!(fs::read_to_string(dir.join("same-slot/SKILL.md"))
            .unwrap()
            .contains("s-stale-new"));
    }

    #[test]
    fn w2_r1_batch_drift_loads_graph_once_regardless_of_target_and_preset_count() {
        let fx = BindingsFixture::new();
        fx.add_skill("s-bulk");
        for i in 0..12 {
            let pid = format!("p-bulk-{i:02}");
            fx.add_preset(&pid, &format!("Bulk {i:02}"), &["s-bulk"]);
            let (target, _) = fx.register_global_target(&format!("bulk_agent_{i:02}"), &format!("Bulk Agent {i:02}"));
            bind_preset_to_target(&fx.store, &target.id, &pid).unwrap();
        }

        preset_composition::reset_test_graph_load_count();
        let reports = evaluate_all_target_preset_drifts(&fx.store).unwrap();
        assert_eq!(reports.len(), 12);
        assert_eq!(
            preset_composition::test_graph_load_count(),
            1,
            "evaluate_all_target_preset_drifts must load PresetGraphSnapshot once across all targets"
        );

        preset_composition::reset_test_graph_load_count();
        let all_graphs = preset_composition::resolve_all_preset_graphs(&fx.store).unwrap();
        assert_eq!(all_graphs.len(), 12);
        assert_eq!(
            preset_composition::test_graph_load_count(),
            1,
            "resolve_all_preset_graphs must load PresetGraphSnapshot once across all presets"
        );
    }

    #[test]
    fn w3_post_r2_item_b_unbind_distinguishes_external_owner_conflict_from_discardable_copy_edits() {
        let fx = BindingsFixture::new();
        fx.add_skill("s-edited-copy");
        fx.add_skill("s-external-owned");
        fx.add_preset("p-conflict", "Conflict Preset", &["s-edited-copy", "s-external-owned"]);

        let shared_root = fx.tmp.path().join("shared-conflict-dir");
        fs::create_dir_all(&shared_root).unwrap();

        let reader_a = DeploymentTargetRecord {
            id: "instance:hermes:reader-a".into(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".into(),
            instance_key: Some("reader-a".into()),
            project_id: None,
            display_name: "Hermes Reader A".into(),
            skills_dir: shared_root.to_string_lossy().to_string(),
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
        let reader_b = DeploymentTargetRecord {
            id: "instance:hermes:reader-b".into(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".into(),
            instance_key: Some("reader-b".into()),
            project_id: None,
            display_name: "Hermes Reader B".into(),
            skills_dir: shared_root.to_string_lossy().to_string(),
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
        fx.store.upsert_deployment_target(&reader_a).unwrap();
        fx.store.upsert_deployment_target(&reader_b).unwrap();

        bind_preset_to_target(&fx.store, &reader_b.id, "p-conflict").unwrap();

        // Deploy `s-edited-copy` as a copy on reader B and introduce unpushed local edits.
        let _d_edited = target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-edited-copy",
            &reader_b.id,
            TargetDeployOptions {
                mode_override: Some("copy".into()),
                ..Default::default()
            },
        )
        .unwrap();
        fs::write(
            shared_root.join("s-edited-copy/SKILL.md"),
            "---\nname: s-edited-copy\n---\nlocal unpushed edit\n",
        )
        .unwrap();

        // Deploy `s-external-owned` via reader A + reader B on the same physical root,
        // then mark reader A's observation `ExternalOwned`.
        let d_a = target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-external-owned",
            &reader_a.id,
            TargetDeployOptions {
                mode_override: Some("copy".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let _d_b = target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-external-owned",
            &reader_b.id,
            TargetDeployOptions {
                mode_override: Some("copy".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let forgotten = crate::core::target_sync::forget_deployment_locked(
            &fx.store,
            d_a.deployment_id.as_deref().unwrap(),
            true,
        )
        .unwrap();
        assert!(forgotten.is_some());

        // Smart unbind on reader B without discard flag must block BOTH skills as
        // `blocked_conflict`, but ONLY `s-edited-copy` carries `discardable_copy_edits == true`.
        let res = unbind_preset_from_target(&fx.store, &reader_b.id, "p-conflict", false, false, false)
            .unwrap();
        assert!(!res.ok);
        assert!(res.binding_retained);

        let edited_item = res
            .blocked
            .iter()
            .find(|b| b.skill_id == "s-edited-copy")
            .expect("expected blocked_conflict for s-edited-copy");
        assert_eq!(edited_item.action, "blocked_conflict");
        assert!(
            edited_item.discardable_copy_edits,
            "unpushed copy edits must set discardable_copy_edits=true: {edited_item:?}"
        );

        let ext_item = res
            .blocked
            .iter()
            .find(|b| b.skill_id == "s-external-owned")
            .expect("expected blocked_conflict for s-external-owned");
        assert_eq!(ext_item.action, "blocked_conflict");
        assert!(
            !ext_item.discardable_copy_edits,
            "external-owner slot conflict must set discardable_copy_edits=false: {ext_item:?}"
        );

        // Retrying with `allow_discard_copy_edits = true` removes `s-edited-copy`
        // while still blocking `s-external-owned` with `discardable_copy_edits == false`.
        let retry = unbind_preset_from_target(&fx.store, &reader_b.id, "p-conflict", false, true, false)
            .unwrap();
        assert!(!retry.ok);
        assert!(retry.binding_retained);
        assert!(retry.undeployed_skill_ids.contains(&"s-edited-copy".to_string()));
        assert_eq!(retry.blocked.len(), 1);
        assert_eq!(retry.blocked[0].skill_id, "s-external-owned");
        assert!(!retry.blocked[0].discardable_copy_edits);
    }

    #[test]
    fn reconcile_and_impact_preview_share_single_wsl_probe_and_dedup_unrelated_row_stats() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let fx = BindingsFixture::new();
        for sid in ["s-ex-1", "s-ex-2", "s-ex-3", "s-ex-alias", "s-missing"] {
            fx.add_skill(sid);
        }
        fx.add_preset(
            "p-main",
            "Main",
            &["s-ex-1", "s-ex-2", "s-ex-3", "s-ex-alias", "s-missing"],
        );

        let real_parent = fx.tmp.path().join("real-local-parent");
        let local_dir = real_parent.join("skills");
        fs::create_dir_all(&local_dir).unwrap();
        let local_target = DeploymentTargetRecord {
            id: "instance:codex:local_sync".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("local_sync".to_string()),
            project_id: None,
            display_name: "Local Sync".to_string(),
            skills_dir: local_dir.to_string_lossy().to_string(),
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
        fx.store.upsert_deployment_target(&local_target).unwrap();
        let (other_target, other_dir) = fx.register_global_target("other_local", "Other Local");

        // Create an aliased parent directory whose `skills` child physically
        // aliases `local_dir` (real dir under symlink/junction parent) to
        // verify physical survivor preservation during multi-skill reconcile.
        let alias_parent = fx.tmp.path().join("alias-local-parent");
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
        let alias_dir = alias_parent.join("skills");
        let alias_target = DeploymentTargetRecord {
            id: "instance:codex:alias_local_sync".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("alias_local_sync".to_string()),
            project_id: None,
            display_name: "Alias Local Sync".to_string(),
            skills_dir: alias_dir.to_string_lossy().to_string(),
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
        fx.store.upsert_deployment_target(&alias_target).unwrap();

        // Register a stopped WSL target and bind `p-main` to both local + WSL targets.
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
        fx.store.upsert_deployment_target(&wsl_target).unwrap();

        bind_preset_to_target(&fx.store, &local_target.id, "p-main").unwrap();
        bind_preset_to_target(&fx.store, &wsl_target.id, "p-main").unwrap();

        // Deploy the 4 skills to `local_target`, alias `s-ex-alias` on `alias_target`,
        // then exclude all 4 on `local_target` so reconcile has 4 pending undeploys
        // plus 1 pending deploy (`s-missing`).
        for sid in ["s-ex-1", "s-ex-2", "s-ex-3", "s-ex-alias"] {
            target_deploy::deploy_skill_to_target(
                &fx.store,
                sid,
                &local_target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            set_target_skill_exclusion(&fx.store, &local_target.id, sid, true, Some("prune"))
                .unwrap();
        }
        target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-ex-alias",
            &alias_target.id,
            TargetDeployOptions::default(),
        )
        .unwrap();

        // Seed 6 unrelated on-disk deployments on `other_target` AND 4 resolved +
        // 2 missing-tail deployments behind a stable aliased parent junction
        // (`stable_alias_target`) to prove `PhysicalPathCache` deduplicates stats
        // independently of K across all 4 live removals (`CODEX-SMD1J-4`, `AGY-SMD1J-4`).
        let stable_real_parent = dunce::canonicalize(fx.tmp.path())
            .unwrap()
            .join("stable-real-parent");
        let stable_real_skills = stable_real_parent.join("skills");
        fs::create_dir_all(&stable_real_skills).unwrap();
        let stable_alias_parent = dunce::canonicalize(fx.tmp.path())
            .unwrap()
            .join("stable-alias-parent");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&stable_real_parent, &stable_alias_parent).is_err()
            {
                junction::create(&stable_real_parent, &stable_alias_parent).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&stable_real_parent, &stable_alias_parent).unwrap();
        }
        let stable_alias_skills = stable_alias_parent.join("skills");
        let stable_alias_target = DeploymentTargetRecord {
            id: "instance:codex:stable_alias".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("stable_alias".to_string()),
            project_id: None,
            display_name: "Stable Alias".to_string(),
            skills_dir: stable_alias_skills.to_string_lossy().to_string(),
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
        fx.store
            .upsert_deployment_target(&stable_alias_target)
            .unwrap();

        let mut other_paths = Vec::new();
        for idx in 0..6 {
            let sid = format!("other-sk-{idx}");
            fx.add_skill(&sid);
            let out = target_deploy::deploy_skill_to_target(
                &fx.store,
                &sid,
                &other_target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            other_paths.push(dunce::canonicalize(&out.target_path).unwrap());
        }
        let mut stable_alias_real_paths = Vec::new();
        for idx in 0..4 {
            let sid = format!("stable-alias-sk-{idx}");
            fx.add_skill(&sid);
            let out = target_deploy::deploy_skill_to_target(
                &fx.store,
                &sid,
                &stable_alias_target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            stable_alias_real_paths.push(dunce::canonicalize(&out.target_path).unwrap());
        }
        let mut stable_alias_missing_paths = Vec::new();
        for idx in 0..2 {
            let sid = format!("stable-alias-missing-{idx}");
            fx.add_skill(&sid);
            let missing_via_alias = stable_alias_skills.join(&sid);
            let missing_resolved = stable_real_skills.join(&sid);
            fx.store
                .upsert_deployment(&DeploymentRecord {
                    id: format!("dep-stable-missing-{idx}"),
                    skill_id: sid.clone(),
                    target_id: stable_alias_target.id.clone(),
                    relative_path: sid.clone(),
                    target_path: missing_via_alias.to_string_lossy().to_string(),
                    mode: "copy".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();
            stable_alias_missing_paths.push(missing_resolved);
        }

        // Seed 6 `\\wsl.localhost\freehand\...` rows in BOTH `deployments` and `skill_targets`.
        for idx in 0..6 {
            let sid = format!("wsl-sk-{idx}");
            fx.add_skill(&sid);
            let wsl_path = format!(
                r"\\wsl.localhost\freehand\home\u\.hermes\skills\{sid}"
            );
            fx.store
                .upsert_deployment(&DeploymentRecord {
                    id: format!("dep-wsl-{idx}"),
                    skill_id: sid.clone(),
                    target_id: wsl_target.id.clone(),
                    relative_path: sid.clone(),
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
            fx.store
                .in_write_transaction(|conn| {
                    conn.execute(
                        "INSERT INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash)
                         VALUES (?1, ?2, 'hermes', ?3, 'copy', 'ok', 1, NULL, NULL)",
                        params![format!("leg-wsl-{idx}"), &sid, &wsl_path],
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

        // (1) `evaluate_all_target_preset_drifts`: 1 WSL probe total.
        let drifts = evaluate_all_target_preset_drifts(&fx.store).unwrap();
        assert_eq!(drifts.len(), 2);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "evaluate_all_target_preset_drifts must invoke WSL probe once"
        );

        // (2) `preview_target_reconcile_impact`: 1 WSL probe total across all 4
        //     undeploy preflights + 1 deploy preflight + surface impact, AND each
        //     unrelated `other_target` entry is stat'd once (<= 2 calls), not 4x+.
        let fs_log = skill_identity::FsAccessLogGuard::start();
        let preview = preview_target_reconcile_impact(&fx.store, &local_target.id, false).unwrap();
        let preview_probed = fs_log.snapshot();
        drop(fs_log);

        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            2,
            "preview_target_reconcile_impact must invoke WSL probe at most once"
        );
        assert_eq!(preview.planned_removals.len(), 4);
        assert_eq!(preview.planned_additions, vec!["s-missing".to_string()]);
        // Only the 3 non-aliased excluded skills will be physically removed from disk.
        assert_eq!(preview.planned_removal_paths.len(), 3);
        for other_p in &other_paths {
            let hits = preview_probed.iter().filter(|p| *p == other_p).count();
            assert!(
                (1..=2).contains(&hits),
                "unrelated row {} should be stat'd 1..=2 times across all 4 undeploys + 1 deploy, got {hits}",
                other_p.display()
            );
        }
        for alias_p in &stable_alias_real_paths {
            let hits = preview_probed.iter().filter(|p| *p == alias_p).count();
            assert!(
                (1..=2).contains(&hits),
                "stable aliased row {} should be stat'd 1..=2 times in preview, got {hits}",
                alias_p.display()
            );
        }

        // (3) Dry-run `reconcile_target_presets`: 1 WSL probe total.
        let dry_rec = reconcile_target_presets(
            &fx.store,
            &local_target.id,
            TargetReconcileOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(dry_rec.ok);
        assert_eq!(dry_rec.undeployed.len(), 4);
        assert_eq!(dry_rec.deployed.len(), 1);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            3,
            "dry-run reconcile_target_presets must invoke WSL probe at most once"
        );

        // (4) Live `reconcile_target_presets`: 1 WSL probe total, 3 non-aliased
        //     excluded skills removed from disk, aliased skill survives on disk,
        //     missing skill deployed, and unrelated `other_dir` rows stay cached.
        let live_log = skill_identity::FsAccessLogGuard::start();
        let live_rec = reconcile_target_presets(
            &fx.store,
            &local_target.id,
            TargetReconcileOptions::default(),
        )
        .unwrap();
        let live_probed = live_log.snapshot();
        drop(live_log);

        assert!(live_rec.ok);
        assert_eq!(live_rec.undeployed.len(), 4);
        assert_eq!(live_rec.deployed.len(), 1);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            4,
            "live reconcile_target_presets must invoke WSL probe at most once"
        );
        for sid in ["s-ex-1", "s-ex-2", "s-ex-3"] {
            assert!(
                !local_dir.join(sid).exists(),
                "non-aliased excluded skill {sid} must be removed from disk"
            );
        }
        assert!(
            local_dir.join("s-ex-alias/SKILL.md").is_file(),
            "physically aliased excluded skill must survive on disk for alias_target"
        );
        assert!(
            local_dir.join("s-missing/SKILL.md").is_file(),
            "missing skill must be deployed on disk"
        );
        assert!(other_dir.join("other-sk-0/SKILL.md").is_file());
        for other_p in &other_paths {
            let hits = live_probed.iter().filter(|p| *p == other_p).count();
            assert!(
                (1..=2).contains(&hits),
                "live reconcile must stat unrelated {} 1..=2 times (independent of K=4), got {hits}",
                other_p.display()
            );
        }
        for alias_p in &stable_alias_real_paths {
            let hits = live_probed.iter().filter(|p| *p == alias_p).count();
            assert!(
                (1..=2).contains(&hits),
                "live reconcile must keep stable aliased {} cached across K=4 removals (1..=2 hits), got {hits}",
                alias_p.display()
            );
        }
        for miss_p in &stable_alias_missing_paths {
            let hits = live_probed.iter().filter(|p| *p == miss_p).count();
            assert!(
                hits == 1,
                "live reconcile must keep stable aliased missing-tail {} cached across K=4 removals (1 hit), got {hits}",
                miss_p.display()
            );
        }
    }
}
