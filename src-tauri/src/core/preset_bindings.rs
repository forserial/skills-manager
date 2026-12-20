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
//! Every disk write delegates to `core/target_deploy` (never holding `RepoLock`
//! across calls into `target_deploy`, avoiding recursive lock deadlocks).

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use super::agent_surfaces;
use super::audit_log::AuditDraft;
use super::effective_load::{
    self, EffectiveLoadDeltaDto, EffectiveLoadOptions, EffectiveLoadSimulationInput,
    SimulatedSkillAddition, SimulatedSkillRemoval,
};
use super::error::AppError;
use super::preset_composition::{self, sqlite_table_exists, PresetSummaryRef};
use super::skill_identity::{self, IdentityCollisionWarningDto};
use super::skill_metadata;
use super::skill_store::{SkillRecord, SkillStore};
use super::target_deploy::{
    self, TargetDeployOptions, TargetUndeployOptions,
};
use super::target_registry::{
    self, DeploymentRecord, DeploymentTargetRecord, TargetKind, SHARED_USER_AGENTS_TARGET_ID,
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
    /// Acyclic provenance chains starting at the bound preset(s) supplying this skill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supplied_by: Vec<Vec<PresetSummaryRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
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
    /// `"blocked_foreign"` | `"blocked_conflict"` | `"failed"`.
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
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

/// Full pre-reconcile impact preview for one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetReconcileImpactPreview {
    pub target_id: String,
    pub drift: TargetPresetDriftReport,
    pub planned_additions: Vec<String>,
    pub planned_removals: Vec<String>,
    pub surface_impacts: Vec<SurfaceImpactPreviewItem>,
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
    pub undeployed_skill_ids: Vec<String>,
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
pub fn bind_preset_to_target(
    store: &SkillStore,
    target_id: &str,
    preset_id: &str,
) -> Result<TargetPresetBindingRecord, AppError> {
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
pub fn set_target_skill_exclusion(
    store: &SkillStore,
    target_id: &str,
    skill_id: &str,
    excluded: bool,
    reason: Option<&str>,
) -> Result<Option<TargetPresetExclusionRecord>, AppError> {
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

/// Collapse potentially multi-slot / nested-category deployment rows for one
/// `(target_id, skill_id)` into its authoritative deployment bucket.
fn classify_skill_deployments_on_target<'a>(
    rows: &[&'a DeploymentRecord],
) -> SkillDeploymentBucket<'a> {
    if let Some(active) = rows.iter().copied().find(|d| d.enabled && d.status == "ok") {
        return SkillDeploymentBucket::Active(active);
    }
    if let Some(foreign) = rows
        .iter()
        .copied()
        .find(|d| d.status == "foreign_replaced")
    {
        return SkillDeploymentBucket::ForeignReplaced(foreign);
    }
    if let Some(disabled) = rows.iter().copied().find(|d| !d.enabled) {
        return SkillDeploymentBucket::Disabled(disabled);
    }
    SkillDeploymentBucket::Absent
}

/// Pure SQLite read-only drift evaluation for one `deployment_targets.id`.
/// Performs zero disk I/O and never wakes stopped WSL distros.
pub fn evaluate_target_preset_drift(
    store: &SkillStore,
    target_id: &str,
) -> Result<TargetPresetDriftReport, AppError> {
    let target = store
        .get_deployment_target(target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {target_id}")))?;
    evaluate_drift_for_target_record(store, &target)
}

/// Pure SQLite read-only drift evaluation across every target that has at least
/// one bound preset or exclusion (ordered deterministically by `target_id`).
pub fn evaluate_all_target_preset_drifts(
    store: &SkillStore,
) -> Result<Vec<TargetPresetDriftReport>, AppError> {
    let all_bindings = list_target_preset_bindings(store, None, None)?;
    let all_exclusions = list_target_preset_exclusions(store, None)?;
    let mut target_ids: BTreeSet<String> = BTreeSet::new();
    for b in all_bindings {
        target_ids.insert(b.target_id);
    }
    for e in all_exclusions {
        target_ids.insert(e.target_id);
    }

    let mut reports = Vec::with_capacity(target_ids.len());
    for tid in target_ids {
        if let Some(target) = store.get_deployment_target(&tid).map_err(AppError::db)? {
            reports.push(evaluate_drift_for_target_record(store, &target)?);
        }
    }
    Ok(reports)
}

/// Fast SQLite-only lookup returning preset provenance for every skill deployed
/// on `target_id` (consumed by Effective Load in Wave 2 with zero disk I/O).
pub fn preset_provenance_for_target_skills(
    store: &SkillStore,
    target_id: &str,
) -> Result<HashMap<String, TargetSkillProvenance>, AppError> {
    let bindings = list_target_preset_bindings(store, Some(target_id), None)?;
    if bindings.is_empty() {
        return Ok(HashMap::new());
    }
    let preset_ids: Vec<String> = bindings.iter().map(|b| b.preset_id.clone()).collect();
    let union = preset_composition::resolve_presets_union_with_provenance(store, &preset_ids)?;
    let exclusions: HashSet<String> = list_target_preset_exclusions(store, Some(target_id))?
        .into_iter()
        .map(|e| e.skill_id)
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
        if let Some(chains) = union.skill_sources.get(&dep.skill_id) {
            let mut names: Vec<String> = chains
                .iter()
                .filter_map(|chain| chain.first().map(|root| root.name.clone()))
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

fn evaluate_drift_for_target_record(
    store: &SkillStore,
    target: &DeploymentTargetRecord,
) -> Result<TargetPresetDriftReport, AppError> {
    let (reachability, reachability_reason) = target_non_waking_reachability(store, target);
    let bindings = list_target_preset_bindings(store, Some(&target.id), None)?;
    let exclusions = list_target_preset_exclusions(store, Some(&target.id))?;
    let all_presets: HashMap<String, PresetSummaryRef> = store
        .get_all_scenarios()
        .map_err(AppError::db)?
        .into_iter()
        .map(|s| {
            (
                s.id.clone(),
                PresetSummaryRef {
                    id: s.id,
                    name: s.name,
                    icon: s.icon,
                },
            )
        })
        .collect();

    let bound_preset_ids: Vec<String> = bindings.iter().map(|b| b.preset_id.clone()).collect();
    let bound_presets: Vec<PresetSummaryRef> = bound_preset_ids
        .iter()
        .filter_map(|pid| all_presets.get(pid).cloned())
        .collect();

    let union =
        preset_composition::resolve_presets_union_with_provenance(store, &bound_preset_ids)?;
    let exclusion_map: HashMap<String, Option<String>> = exclusions
        .iter()
        .map(|e| (e.skill_id.clone(), e.reason.clone()))
        .collect();

    let skill_names: HashMap<String, String> = store
        .get_all_skills()
        .map_err(AppError::db)?
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect();

    let deployments = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?;
    let mut deps_by_skill: HashMap<&str, Vec<&DeploymentRecord>> = HashMap::new();
    for dep in &deployments {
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
    for e in &exclusions {
        if seen_relevant.insert(e.skill_id.clone()) {
            relevant_skills.push(e.skill_id.clone());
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
        let is_in_union = !supplied_by.is_empty();
        let is_excluded = exclusion_map.contains_key(&skill_id);
        let exclusion_reason = exclusion_map.get(&skill_id).cloned().flatten();
        let rows = deps_by_skill
            .get(skill_id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let bucket = classify_skill_deployments_on_target(rows);

        let (status, dep_opt): (PresetSkillDriftStatus, Option<&DeploymentRecord>) = if is_excluded
        {
            match bucket {
                SkillDeploymentBucket::Active(dep) => {
                    excluded_present_count += 1;
                    (PresetSkillDriftStatus::ExcludedPresent, Some(dep))
                }
                SkillDeploymentBucket::Disabled(dep) => {
                    excluded_present_count += 1;
                    (PresetSkillDriftStatus::ExcludedPresent, Some(dep))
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
            // Outside `Desired(T) ∪ Excluded(T)`: only active deployed rows count as ad-hoc extras.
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
        items.push(TargetPresetDriftSkill {
            skill_id,
            skill_name,
            status,
            supplied_by,
            exclusion_reason,
            deployment_id: dep_opt.map(|d| d.id.clone()),
            target_path: dep_opt.map(|d| d.target_path.clone()),
        });
    }

    let is_drifted = missing_count > 0
        || excluded_present_count > 0
        || blocked_disabled_count > 0
        || blocked_foreign_count > 0;

    Ok(TargetPresetDriftReport {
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
    })
}

// ── Pre-Reconcile Effective Load Surface Impact Preview ──

/// Preview the Effective Load impact (token delta, new shadows, duplicates,
/// name collisions) and projected target identity warnings before reconciling
/// `target_id`.
pub fn preview_target_reconcile_impact(
    store: &SkillStore,
    target_id: &str,
    prune_extras: bool,
) -> Result<TargetReconcileImpactPreview, AppError> {
    let target = store
        .get_deployment_target(target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {target_id}")))?;
    let drift = evaluate_drift_for_target_record(store, &target)?;

    let planned_additions: Vec<String> = drift
        .items
        .iter()
        .filter(|i| i.status == PresetSkillDriftStatus::Missing)
        .map(|i| i.skill_id.clone())
        .collect();
    let planned_removals: Vec<String> = drift
        .items
        .iter()
        .filter(|i| {
            i.status == PresetSkillDriftStatus::ExcludedPresent
                || (prune_extras && i.status == PresetSkillDriftStatus::AdHocExtra)
        })
        .map(|i| i.skill_id.clone())
        .collect();

    let skills_by_id: HashMap<String, SkillRecord> = store
        .get_all_skills()
        .map_err(AppError::db)?
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();

    let effective_dir = skill_identity::effective_target_skills_dir(store, &target);
    let norm_target_dir = target_registry::normalize_platform_dir_key(&effective_dir);

    let mut additions_sim = Vec::with_capacity(planned_additions.len());
    for sid in &planned_additions {
        let Some(skill) = skills_by_id.get(sid) else {
            continue;
        };
        let central = Path::new(&skill.central_path);
        let slug = skill_identity::folder_slug_from_path(&skill.central_path, &skill.name);
        let parsed = skill_metadata::parse_skill_md(central);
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
        additions_sim.push(SimulatedSkillAddition {
            target_id: Some(target.id.clone()),
            root_path: (!effective_dir.is_empty()).then(|| effective_dir.clone()),
            skill_id: Some(skill.id.clone()),
            slug,
            frontmatter_name,
            description_len,
            disable_model_invocation: parsed.disable_model_invocation,
        });
    }

    let removals_sim: Vec<SimulatedSkillRemoval> = planned_removals
        .iter()
        .map(|sid| SimulatedSkillRemoval {
            target_id: Some(target.id.clone()),
            slug_or_skill_id: sid.clone(),
        })
        .collect();

    let sim_input = EffectiveLoadSimulationInput {
        additions: additions_sim,
        removals: removals_sim,
    };

    let eval_opts = EffectiveLoadOptions {
        project_id: target.project_id.clone(),
        include_vendor_tiers: true,
    };
    let all_surfaces = agent_surfaces::list_agent_surfaces(store, true)
        .map_err(|err| AppError::internal(format!("{err:#}")))?;

    let mut surface_impacts = Vec::new();
    for surface in all_surfaces {
        let matches_target = surface.read_roots.iter().any(|root| {
            root.target_id.as_deref() == Some(target.id.as_str())
                || (!norm_target_dir.is_empty()
                    && root.resolved_path.as_deref().is_some_and(|p| {
                        target_registry::normalize_platform_dir_key(p) == norm_target_dir
                    }))
        });
        if !matches_target {
            continue;
        }
        let Ok(base) = effective_load::evaluate_surface(store, &surface.surface_id, &eval_opts)
        else {
            continue;
        };
        if let Ok(delta) = effective_load::preview_surface_with_delta(&base, &sim_input) {
            surface_impacts.push(SurfaceImpactPreviewItem {
                surface_id: surface.surface_id,
                display_name: surface.display_name,
                delta,
            });
        }
    }

    let mut identity_warnings = Vec::new();
    if target.enabled && drift.reachability == "online" && !planned_additions.is_empty() {
        if let Ok(batch) = target_deploy::batch_deploy_to_target(
            store,
            &planned_additions,
            &target.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        ) {
            for dep in batch.deployed {
                identity_warnings.extend(dep.identity_warnings);
            }
        }
    }

    Ok(TargetReconcileImpactPreview {
        target_id: target.id,
        drift,
        planned_additions,
        planned_removals,
        surface_impacts,
        identity_warnings,
    })
}

// ── Safe Reconcile & Smart Unbind Execution ──

/// Reconcile bound presets and per-target exclusions on one `deployment_targets.id`.
///
/// Additive by default: deploys `missing`, undeploys `excluded_present`, leaves
/// `ad_hoc_extra`, `blocked_disabled`, and `blocked_foreign` untouched unless
/// `opts.prune_extras` is explicitly enabled. Never holds `RepoLock` around
/// `target_deploy` calls.
pub fn reconcile_target_presets(
    store: &SkillStore,
    target_id: &str,
    opts: TargetReconcileOptions,
) -> Result<TargetReconcileResult, AppError> {
    let target = store
        .get_deployment_target(target_id)
        .map_err(AppError::db)?
        .ok_or_else(|| AppError::not_found(format!("Deployment target not found: {target_id}")))?;
    let drift = evaluate_drift_for_target_record(store, &target)?;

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
                    target_path: item.target_path.clone(),
                    message: Some(
                        "Skill is currently disabled in target disabled_dir; re-enable or exclude it"
                            .to_string(),
                    ),
                });
            }
            PresetSkillDriftStatus::BlockedForeign => {
                blocked.push(TargetReconcileActionItem {
                    skill_id: item.skill_id.clone(),
                    skill_name: item.skill_name.clone(),
                    action: "blocked_foreign".to_string(),
                    target_path: item.target_path.clone(),
                    message: Some(
                        "Slot is occupied by a foreign-replaced entry; reconcile will not clobber it"
                            .to_string(),
                    ),
                });
            }
            PresetSkillDriftStatus::Missing => {
                match target_deploy::deploy_skill_to_target(
                    store,
                    &item.skill_id,
                    &target.id,
                    TargetDeployOptions {
                        dry_run: opts.dry_run,
                        ..Default::default()
                    },
                ) {
                    Ok(outcome) => {
                        identity_warnings.extend(outcome.identity_warnings);
                        deployed.push(TargetReconcileActionItem {
                            skill_id: item.skill_id.clone(),
                            skill_name: item.skill_name.clone(),
                            action: "deploy".to_string(),
                            target_path: Some(outcome.target_path),
                            message: None,
                        });
                    }
                    Err(err) if matches!(err.kind, super::error::ErrorKind::TargetConflict) => {
                        blocked.push(TargetReconcileActionItem {
                            skill_id: item.skill_id.clone(),
                            skill_name: item.skill_name.clone(),
                            action: "blocked_conflict".to_string(),
                            target_path: item.target_path.clone(),
                            message: Some(err.message),
                        });
                    }
                    Err(err) => {
                        failed.push(TargetReconcileActionItem {
                            skill_id: item.skill_id.clone(),
                            skill_name: item.skill_name.clone(),
                            action: "failed".to_string(),
                            target_path: item.target_path.clone(),
                            message: Some(err.message),
                        });
                    }
                }
            }
            PresetSkillDriftStatus::ExcludedPresent => {
                match target_deploy::undeploy_skill_from_target(
                    store,
                    &item.skill_id,
                    &target.id,
                    TargetUndeployOptions {
                        dry_run: opts.dry_run,
                        allow_discard_unpushed_copy_edits: opts.allow_discard_copy_edits,
                    },
                ) {
                    Ok(outcome) => {
                        undeployed.push(TargetReconcileActionItem {
                            skill_id: item.skill_id.clone(),
                            skill_name: item.skill_name.clone(),
                            action: "undeploy_excluded".to_string(),
                            target_path: outcome.target_path,
                            message: None,
                        });
                    }
                    Err(err) if matches!(err.kind, super::error::ErrorKind::TargetConflict) => {
                        blocked.push(TargetReconcileActionItem {
                            skill_id: item.skill_id.clone(),
                            skill_name: item.skill_name.clone(),
                            action: "blocked_conflict".to_string(),
                            target_path: item.target_path.clone(),
                            message: Some(err.message),
                        });
                    }
                    Err(err) => {
                        failed.push(TargetReconcileActionItem {
                            skill_id: item.skill_id.clone(),
                            skill_name: item.skill_name.clone(),
                            action: "failed".to_string(),
                            target_path: item.target_path.clone(),
                            message: Some(err.message),
                        });
                    }
                }
            }
            PresetSkillDriftStatus::AdHocExtra if opts.prune_extras => {
                match target_deploy::undeploy_skill_from_target(
                    store,
                    &item.skill_id,
                    &target.id,
                    TargetUndeployOptions {
                        dry_run: opts.dry_run,
                        allow_discard_unpushed_copy_edits: opts.allow_discard_copy_edits,
                    },
                ) {
                    Ok(outcome) => {
                        pruned.push(TargetReconcileActionItem {
                            skill_id: item.skill_id.clone(),
                            skill_name: item.skill_name.clone(),
                            action: "prune_extra".to_string(),
                            target_path: outcome.target_path,
                            message: None,
                        });
                    }
                    Err(err) if matches!(err.kind, super::error::ErrorKind::TargetConflict) => {
                        blocked.push(TargetReconcileActionItem {
                            skill_id: item.skill_id.clone(),
                            skill_name: item.skill_name.clone(),
                            action: "blocked_conflict".to_string(),
                            target_path: item.target_path.clone(),
                            message: Some(err.message),
                        });
                    }
                    Err(err) => {
                        failed.push(TargetReconcileActionItem {
                            skill_id: item.skill_id.clone(),
                            skill_name: item.skill_name.clone(),
                            action: "failed".to_string(),
                            target_path: item.target_path.clone(),
                            message: Some(err.message),
                        });
                    }
                }
            }
            PresetSkillDriftStatus::InSync
            | PresetSkillDriftStatus::ExcludedAbsent
            | PresetSkillDriftStatus::AdHocExtra => {}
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
/// `preset_id`). Offline or disabled targets fail closed individually without
/// aborting online targets.
pub fn reconcile_all_bound_targets(
    store: &SkillStore,
    preset_id: Option<&str>,
    opts: TargetReconcileOptions,
) -> Result<Vec<TargetReconcileResult>, AppError> {
    let bindings = list_target_preset_bindings(store, None, preset_id)?;
    let mut target_ids: BTreeSet<String> = bindings.into_iter().map(|b| b.target_id).collect();
    if preset_id.is_none() {
        for excl in list_target_preset_exclusions(store, None)? {
            target_ids.insert(excl.target_id);
        }
    }

    let mut results = Vec::with_capacity(target_ids.len());
    for tid in target_ids {
        results.push(reconcile_target_presets(store, &tid, opts.clone())?);
    }
    Ok(results)
}

/// Unbind `preset_id` from `target_id`. When `!keep_deployed`, undeploys ONLY
/// skills in `Effective(preset_id)` that are NOT required by any remaining
/// bound preset on `target_id`.
pub fn unbind_preset_from_target(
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
            undeployed_skill_ids: Vec::new(),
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
    let remaining_set: HashSet<String> = remaining_union.effective_skill_ids.into_iter().collect();

    let deployments = store
        .list_deployments_for_target(&target.id)
        .map_err(AppError::db)?;
    let deployed_set: HashSet<String> = deployments
        .into_iter()
        .filter(|d| d.enabled && d.status == "ok")
        .map(|d| d.skill_id)
        .collect();

    let mut exclusive_to_remove = Vec::new();
    let mut preserved_shared = Vec::new();
    for sid in removed_skills {
        if remaining_set.contains(&sid) {
            preserved_shared.push(sid);
        } else if deployed_set.contains(&sid) {
            exclusive_to_remove.push(sid);
        }
    }

    if !dry_run {
        store
            .in_write_transaction(|conn| {
                conn.execute(
                    "DELETE FROM target_preset_bindings WHERE target_id = ?1 AND preset_id = ?2",
                    params![target.id, preset_id],
                )?;
                Ok(())
            })
            .map_err(AppError::db)?;
    }

    let mut undeployed_skill_ids = Vec::new();
    let mut blocked = Vec::new();
    let mut failed = Vec::new();

    if !keep_deployed {
        let skill_names: HashMap<String, String> = store
            .get_all_skills()
            .map_err(AppError::db)?
            .into_iter()
            .map(|s| (s.id, s.name))
            .collect();
        for sid in exclusive_to_remove {
            let name = skill_names
                .get(&sid)
                .cloned()
                .unwrap_or_else(|| sid.clone());
            match target_deploy::undeploy_skill_from_target(
                store,
                &sid,
                &target.id,
                TargetUndeployOptions {
                    dry_run,
                    allow_discard_unpushed_copy_edits: allow_discard_copy_edits,
                },
            ) {
                Ok(_) => undeployed_skill_ids.push(sid),
                Err(err) if matches!(err.kind, super::error::ErrorKind::TargetConflict) => {
                    blocked.push(TargetReconcileActionItem {
                        skill_id: sid,
                        skill_name: name,
                        action: "blocked_conflict".to_string(),
                        target_path: None,
                        message: Some(err.message),
                    });
                }
                Err(err) => {
                    failed.push(TargetReconcileActionItem {
                        skill_id: sid,
                        skill_name: name,
                        action: "failed".to_string(),
                        target_path: None,
                        message: Some(err.message),
                    });
                }
            }
        }
    }

    Ok(UnbindPresetResult {
        ok: blocked.is_empty() && failed.is_empty(),
        dry_run,
        target_id: target.id,
        preset_id: preset_id.to_string(),
        keep_deployed,
        was_bound: true,
        undeployed_skill_ids,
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

    struct BindingsFixture {
        _lock: MutexGuard<'static, ()>,
        store: SkillStore,
        tmp: TempDir,
    }

    impl Drop for BindingsFixture {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            central_repo::set_test_config_path_override(None);
        }
    }

    impl BindingsFixture {
        fn new() -> Self {
            let lock = central_repo::test_base_dir_lock();
            let tmp = tempfile::tempdir().unwrap();
            central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
            central_repo::set_test_config_path_override(Some(tmp.path().join("config/repo.json")));
            central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
            fs::create_dir_all(central_repo::skills_dir()).unwrap();
            let store = SkillStore::new(&central_repo::db_path()).unwrap();
            store.set_setting("sync_mode", "copy").unwrap();
            Self {
                _lock: lock,
                store,
                tmp,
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
}
