//! Tauri IPC commands for Stage 2 Track 4 curation surfaces (`B-9`, `B-10`, `B-14`, `F19`).
//!
//! Thin wrappers over `core::{packs, tag_facets, curation_notes, usage_signals}`
//! executing on blocking threads so UI responsiveness is preserved.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tauri::State;

use crate::commands::projects as projects_cmd;
use crate::commands::skills as skills_cmd;
use crate::core::audit_log::AuditDraft;
use crate::core::content_hash;
use crate::core::curation_notes::{
    self, CurationNoteRecord, CurationNoteScope, MAX_CURATION_NOTE_CHARS,
};
use crate::core::error::AppError;
use crate::core::folder_retire;
use crate::core::packs::{self, PackSummaryDto};
use crate::core::pinning;
use crate::core::skill_identity::{self, NonWakingPathStatus};
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::sync_engine::{self, EntryKind};
use crate::core::sync_metadata;
use crate::core::tag_facets::{self, TagFacetMigrationPlan, TagFacetMigrationReport};
use crate::core::target_registry::{self, SkillDeploymentProjection};
use crate::core::usage_signals::{self, HermesUsageSummary};

/// Result payload returned by `prune_unused_pack_curation_notes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrunePackNotesResultDto {
    pub dry_run: bool,
    pub pruned_pack_keys: Vec<String>,
    pub pruned_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackDormantCandidate {
    pub skill_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackSkippedMember {
    pub skill_id: String,
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackRemoveError {
    pub skill_id: String,
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackRemoveDormantReport {
    pub ok: bool,
    pub pack_key: String,
    pub dry_run: bool,
    pub would_remove: Vec<PackDormantCandidate>,
    pub removed: Vec<PackDormantCandidate>,
    pub skipped: Vec<PackSkippedMember>,
    pub errors: Vec<PackRemoveError>,
    pub pack_note_preserved: bool,
}

fn parse_scope(raw: &str) -> Result<CurationNoteScope, AppError> {
    CurationNoteScope::parse(raw).map_err(|err| AppError::invalid_input(format!("{err:#}")))
}

fn parse_optional_scope(raw: Option<&str>) -> Result<Option<CurationNoteScope>, AppError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(value) => Ok(Some(parse_scope(value)?)),
        None => Ok(None),
    }
}

pub fn list_skill_packs_internal(store: &SkillStore) -> Result<Vec<PackSummaryDto>, AppError> {
    projects_cmd::ensure_projects_reconciled_if_needed(store);
    let skills = store.get_all_skills().map_err(AppError::db)?;
    let proj_report =
        projects_cmd::load_authoritative_deployment_projections_read_only(store, &skills)?;
    packs::summarize_packs_with_projections(store, &skills, &proj_report.projections, None, None)
        .map_err(|err| AppError::internal(format!("{err:#}")))
}

pub fn get_hermes_usage_signals_internal(
    store: &SkillStore,
) -> Result<HashMap<String, HermesUsageSummary>, AppError> {
    let skills = store.get_all_skills().map_err(AppError::db)?;
    Ok(usage_signals::collect_hermes_usage_for_skills(
        store, &skills,
    ))
}

pub fn get_curation_notes_internal(
    scope: Option<&str>,
) -> Result<Vec<CurationNoteRecord>, AppError> {
    let scope_filter = parse_optional_scope(scope)?;
    let (notes, diagnostics) = curation_notes::list_curation_notes_with_diagnostics(scope_filter)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    if !diagnostics.is_empty() {
        return Err(AppError::io(format!(
            "Failed to read {} curation note file(s): {}",
            diagnostics.len(),
            diagnostics.join("; ")
        )));
    }
    Ok(notes)
}

fn classify_tag_facet_error(err: anyhow::Error) -> AppError {
    let msg = format!("{err:#}");
    let lower = msg.to_ascii_lowercase();
    if lower.contains("busy")
        || lower.contains("lock")
        || lower.contains("symlink")
        || lower.contains("reparse")
        || lower.contains("permission")
        || lower.contains("failed to read")
        || lower.contains("failed to write")
    {
        AppError::io(msg)
    } else if lower.contains("sqlite") || lower.contains("database") {
        AppError::db(msg)
    } else {
        AppError::invalid_input(msg)
    }
}

pub fn set_curation_note_internal(
    store: &SkillStore,
    scope: &str,
    target_key: &str,
    note: &str,
) -> Result<CurationNoteRecord, AppError> {
    let parsed_scope = parse_scope(scope)?;
    let trimmed_key = curation_notes::validate_target_key_syntax(parsed_scope, target_key)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    if parsed_scope == CurationNoteScope::Pack && !packs::is_canonical_pack_key(&trimmed_key) {
        return Err(AppError::invalid_input(format!(
            "Pack curation note key must be a canonical pack key (repo:<host>/<owner>/<repo>, site:<host>, path:<dir>, local:import, local:folder, or unknown); got {trimmed_key:?}"
        )));
    }
    let trimmed_note = note.trim();
    if trimmed_note.is_empty() {
        return Err(AppError::invalid_input(
            "Curation note cannot be empty; use clear_curation_note to remove it",
        ));
    }
    let char_count = trimmed_note.chars().count();
    if char_count > MAX_CURATION_NOTE_CHARS {
        return Err(AppError::invalid_input(format!(
            "Curation note is too long ({char_count} characters; maximum is {MAX_CURATION_NOTE_CHARS})"
        )));
    }

    // Acquire `RepoLock` BEFORE checking skill/preset existence so a concurrent
    // remover cannot delete the target and sweep notes between existence check
    // and write (`CODEX-W10-W2-6`).
    let locked_result: Result<CurationNoteRecord, AppError> =
        sync_metadata::with_repo_lock("set curation note", || {
            match parsed_scope {
                CurationNoteScope::Skill => {
                    match store.get_skill_by_id(&trimmed_key) {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            return Ok(Err(AppError::not_found(format!(
                                "Skill not found: {trimmed_key}"
                            ))));
                        }
                        Err(err) => return Ok(Err(AppError::db(err))),
                    }
                }
                CurationNoteScope::Preset => {
                    match store.get_all_scenarios() {
                        Ok(scenarios) if scenarios.iter().any(|s| s.id == trimmed_key) => {}
                        Ok(_) => {
                            return Ok(Err(AppError::not_found(format!(
                                "Preset not found: {trimmed_key}"
                            ))));
                        }
                        Err(err) => return Ok(Err(AppError::db(err))),
                    }
                }
                CurationNoteScope::Pack => {
                    // Canonical pack notes are intentionally allowed even after a
                    // pack's last skill was removed (`B-14`).
                }
            }

            match curation_notes::set_curation_note_unlocked(parsed_scope, &trimmed_key, note) {
                Ok(Some(written)) => Ok(Ok(written)),
                Ok(None) => Ok(Err(AppError::internal(
                    "set_curation_note unexpectedly cleared a non-empty note",
                ))),
                Err(err) => Ok(Err(AppError::io(format!("{err:#}")))),
            }
        })
        .map_err(|err| AppError::io(format!("{err:#}")))?;

    locked_result
}

pub fn clear_curation_note_internal(
    scope: &str,
    target_key: &str,
) -> Result<bool, AppError> {
    let parsed_scope = parse_scope(scope)?;
    let trimmed_key = curation_notes::validate_target_key_syntax(parsed_scope, target_key)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    curation_notes::clear_curation_note(parsed_scope, &trimmed_key)
        .map_err(|err| AppError::io(format!("{err:#}")))
}

pub fn prune_unused_pack_curation_notes_internal(
    store: &SkillStore,
    dry_run: bool,
) -> Result<PrunePackNotesResultDto, AppError> {
    let pruned_pack_keys = curation_notes::prune_unused_pack_notes(store, dry_run)
        .map_err(|err| AppError::io(format!("{err:#}")))?;
    let pruned_count = pruned_pack_keys.len();
    Ok(PrunePackNotesResultDto {
        dry_run,
        pruned_pack_keys,
        pruned_count,
    })
}

pub fn preview_tag_facet_migration_internal(
    store: &SkillStore,
    drop_profile_tags: bool,
) -> Result<TagFacetMigrationPlan, AppError> {
    tag_facets::plan_tag_facet_migration(store, drop_profile_tags)
        .map_err(classify_tag_facet_error)
}

pub fn apply_tag_facet_migration_internal(
    store: &SkillStore,
    plan: Option<TagFacetMigrationPlan>,
    drop_profile_tags: bool,
    dry_run: bool,
) -> Result<TagFacetMigrationReport, AppError> {
    match (plan, dry_run) {
        (Some(provided), is_dry_run) => {
            tag_facets::apply_tag_facet_migration(store, Some(provided.actions), is_dry_run)
                .map_err(classify_tag_facet_error)
        }
        (None, true) => {
            let computed = tag_facets::plan_tag_facet_migration(store, drop_profile_tags)
                .map_err(classify_tag_facet_error)?;
            tag_facets::apply_tag_facet_migration(store, Some(computed.actions), true)
                .map_err(classify_tag_facet_error)
        }
        (None, false) => tag_facets::plan_and_apply_tag_facet_migration(store, drop_profile_tags)
            .map_err(classify_tag_facet_error),
    }
}

/// Summarize all canonical packs across library skills, deployments, presets,
/// evaluations, watches, strict pack notes, and non-waking Hermes usage signals.
#[tauri::command]
pub async fn list_skill_packs(
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<PackSummaryDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || list_skill_packs_internal(&store)).await?
}

/// Return non-waking Hermes `.usage.json` signals keyed by `skill_id`.
#[tauri::command]
pub async fn get_hermes_usage_signals(
    store: State<'_, Arc<SkillStore>>,
) -> Result<HashMap<String, HermesUsageSummary>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || get_hermes_usage_signals_internal(&store)).await?
}

/// Return validated portable curation notes for all scopes or one scope
/// (`"skill" | "pack" | "preset"`), failing closed on unreadable or mismatched
/// note files.
#[tauri::command]
pub async fn get_curation_notes(
    scope: Option<String>,
) -> Result<Vec<CurationNoteRecord>, AppError> {
    tauri::async_runtime::spawn_blocking(move || get_curation_notes_internal(scope.as_deref()))
        .await?
}

/// Write a portable curation note for a skill, pack, or preset under `RepoLock`.
#[tauri::command]
pub async fn set_curation_note(
    scope: String,
    target_key: String,
    note: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<CurationNoteRecord, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        set_curation_note_internal(&store, &scope, &target_key, &note)
    })
    .await?
}

/// Remove a portable curation note for a skill, pack, or preset under `RepoLock`.
#[tauri::command]
pub async fn clear_curation_note(
    scope: String,
    target_key: String,
) -> Result<bool, AppError> {
    tauri::async_runtime::spawn_blocking(move || clear_curation_note_internal(&scope, &target_key))
        .await?
}

/// Preview or prune unused pack curation notes whose pack has zero live skills.
#[tauri::command]
pub async fn prune_unused_pack_curation_notes(
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<PrunePackNotesResultDto, AppError> {
    let store = store.inner().clone();
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        prune_unused_pack_curation_notes_internal(&store, dry_run)
    })
    .await?
}

/// Read-only preview of tag facet migration actions.
#[tauri::command]
pub async fn preview_tag_facet_migration(
    drop_profile_tags: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TagFacetMigrationPlan, AppError> {
    let store = store.inner().clone();
    let drop_profile_tags = drop_profile_tags.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        preview_tag_facet_migration_internal(&store, drop_profile_tags)
    })
    .await?
}

/// Apply (or dry-run) a tag facet migration plan atomically under `RepoLock`.
#[tauri::command]
pub async fn apply_tag_facet_migration(
    plan: Option<TagFacetMigrationPlan>,
    drop_profile_tags: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TagFacetMigrationReport, AppError> {
    let store = store.inner().clone();
    let drop_profile_tags = drop_profile_tags.unwrap_or(false);
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        apply_tag_facet_migration_internal(&store, plan, drop_profile_tags, dry_run)
    })
    .await?
}

#[cfg(test)]
std::thread_local! {
    static TEST_FAIL_DELETE_SKILL_ID: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    static TEST_FAIL_FORK_CLEANUP_SKILL_ID: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[derive(Debug, Clone)]
struct VerifiedCleanDestination {
    path: PathBuf,
    mode: String,
}

#[derive(Debug, Clone)]
struct PreflightedDormantCandidate {
    skill: SkillRecord,
    central_dir: PathBuf,
    clean_destinations: Vec<VerifiedCleanDestination>,
}

enum DestinationPreflightOutcome {
    Ready(Vec<VerifiedCleanDestination>),
    Skip(&'static str),
}

fn broken_link_points_to_central(
    link_path: &Path,
    first_leaf_link_target: Option<&Path>,
    central_dir: &Path,
    central_canon: Option<&Path>,
) -> bool {
    let Some(target) = first_leaf_link_target else {
        return false;
    };
    let candidate = if target.is_absolute() {
        target.to_path_buf()
    } else {
        link_path
            .parent()
            .map(|parent| parent.join(target))
            .unwrap_or_else(|| target.to_path_buf())
    };
    let cand_key = target_registry::normalize_platform_dir_key(&candidate.to_string_lossy());
    if cand_key == target_registry::normalize_platform_dir_key(&central_dir.to_string_lossy()) {
        return true;
    }
    central_canon.is_some_and(|canon| {
        cand_key == target_registry::normalize_platform_dir_key(&canon.to_string_lossy())
    })
}

/// Inspect all non-active recorded destinations (both unified `deployments` and
/// legacy `skill_targets`) before retiring a dormant candidate so modified
/// copies, offline targets, and foreign files are never lost (`AGY-W10-W2-2`,
/// `CODEX-W10-W2-2`).
fn preflight_dormant_candidate_destinations(
    store: &SkillStore,
    skill: &SkillRecord,
    skill_projections: &[SkillDeploymentProjection],
    central_dir: &Path,
) -> Result<DestinationPreflightOutcome, AppError> {
    let legacy_targets = store
        .get_targets_for_skill(&skill.id)
        .map_err(AppError::db)?;

    // Deduplicate recorded destinations by normalized path (unified projections
    // take precedence over legacy rows for the same path).
    let mut recorded: Vec<(PathBuf, String, String)> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for proj in skill_projections {
        if proj.target_path.trim().is_empty() {
            continue;
        }
        let key = target_registry::normalize_platform_dir_key(&proj.target_path);
        if seen_keys.insert(key) {
            recorded.push((
                PathBuf::from(&proj.target_path),
                proj.mode.clone(),
                proj.status.clone(),
            ));
        }
    }
    for target in legacy_targets {
        if target.target_path.trim().is_empty() {
            continue;
        }
        let key = target_registry::normalize_platform_dir_key(&target.target_path);
        if seen_keys.insert(key) {
            recorded.push((
                PathBuf::from(&target.target_path),
                target.mode,
                target.status,
            ));
        }
    }

    if recorded.is_empty() {
        return Ok(DestinationPreflightOutcome::Ready(Vec::new()));
    }

    let central_canon = skill_identity::canonicalize_dir_non_waking(central_dir);
    let central_pid = central_canon
        .as_deref()
        .and_then(skill_identity::physical_entry_id_non_waking)
        .or_else(|| skill_identity::physical_entry_id_non_waking(central_dir));
    let mut cached_central_hash: Option<Option<String>> = None;
    let mut clean_destinations = Vec::new();

    for (dest_path, mode, status) in recorded {
        if status == "foreign_replaced" {
            // Preserve foreign on-disk content; `store.delete_skill` removes the DB row.
            continue;
        }

        match skill_identity::resolve_path_non_waking(&dest_path, false, true) {
            NonWakingPathStatus::UnavailableOffline { .. }
            | NonWakingPathStatus::HopLimitOrLoop { .. } => {
                return Ok(DestinationPreflightOutcome::Skip(
                    "offline_tracked_deployment",
                ));
            }
            NonWakingPathStatus::MissingTail { .. } => continue,
            NonWakingPathStatus::IoError(_) => {
                return Ok(DestinationPreflightOutcome::Skip(
                    "unverifiable_deployment",
                ));
            }
            NonWakingPathStatus::Broken {
                first_leaf_link_target,
            } => {
                if broken_link_points_to_central(
                    &dest_path,
                    first_leaf_link_target.as_deref(),
                    central_dir,
                    central_canon.as_deref(),
                ) {
                    clean_destinations.push(VerifiedCleanDestination {
                        path: dest_path,
                        mode,
                    });
                }
            }
            NonWakingPathStatus::Resolved {
                entry_kind, is_dir, ..
            } => {
                if matches!(entry_kind, EntryKind::Symlink | EntryKind::Junction) {
                    match skill_identity::resolve_path_non_waking(&dest_path, true, false) {
                        NonWakingPathStatus::UnavailableOffline { .. }
                        | NonWakingPathStatus::HopLimitOrLoop { .. } => {
                            return Ok(DestinationPreflightOutcome::Skip(
                                "offline_tracked_deployment",
                            ));
                        }
                        NonWakingPathStatus::Resolved { resolved_path, .. } => {
                            let dest_pid =
                                skill_identity::physical_entry_id_non_waking(&resolved_path);
                            let same_target = match (central_pid, dest_pid) {
                                (Some(a), Some(b)) => a == b,
                                _ => central_canon
                                    .as_deref()
                                    .is_some_and(|c| c == resolved_path.as_path()),
                            };
                            if same_target {
                                clean_destinations.push(VerifiedCleanDestination {
                                    path: dest_path,
                                    mode,
                                });
                            }
                            // Else: link points elsewhere (foreign) — leave untouched on disk.
                        }
                        NonWakingPathStatus::Broken {
                            first_leaf_link_target,
                        } => {
                            if broken_link_points_to_central(
                                &dest_path,
                                first_leaf_link_target.as_deref(),
                                central_dir,
                                central_canon.as_deref(),
                            ) {
                                clean_destinations.push(VerifiedCleanDestination {
                                    path: dest_path,
                                    mode,
                                });
                            }
                        }
                        NonWakingPathStatus::MissingTail { .. } => {}
                        NonWakingPathStatus::IoError(_) => {
                            return Ok(DestinationPreflightOutcome::Skip(
                                "unverifiable_deployment",
                            ));
                        }
                    }
                } else if is_dir {
                    if mode == "copy" {
                        let central_hash = cached_central_hash.get_or_insert_with(|| {
                            content_hash::hash_directory(central_dir).ok()
                        });
                        let dest_hash = content_hash::hash_directory(&dest_path).ok();
                        match (central_hash.as_deref(), dest_hash.as_deref()) {
                            (Some(ch), Some(dh)) if ch == dh => {
                                clean_destinations.push(VerifiedCleanDestination {
                                    path: dest_path,
                                    mode: "copy".to_string(),
                                });
                            }
                            _ => {
                                return Ok(DestinationPreflightOutcome::Skip(
                                    "diverged_inactive_copy",
                                ));
                            }
                        }
                    }
                    // Else: real directory occupies a non-copy slot — treat as foreign, leave untouched.
                }
            }
        }
    }

    Ok(DestinationPreflightOutcome::Ready(clean_destinations))
}

fn classify_pack_members_for_dormant_removal(
    store: &SkillStore,
    member_skills: &[SkillRecord],
    projections: &[SkillDeploymentProjection],
) -> Result<(Vec<PreflightedDormantCandidate>, Vec<PackSkippedMember>, Vec<PackRemoveError>), AppError> {
    let mut deployments_by_skill: HashMap<&str, Vec<SkillDeploymentProjection>> = HashMap::new();
    for proj in projections {
        deployments_by_skill
            .entry(proj.skill_id.as_str())
            .or_default()
            .push(proj.clone());
    }
    let in_any_preset = packs::compute_skills_in_any_preset(store).map_err(AppError::db)?;

    let mut eligible = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    for skill in member_skills {
        let deps = deployments_by_skill
            .get(skill.id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let deployed = packs::is_skill_deployed(deps);
        let in_preset = in_any_preset.contains(&skill.id);
        let pinned = pinning::holds_for(&skill.id, &skill.source_type);

        if deployed {
            skipped.push(PackSkippedMember {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                reason: "deployed".to_string(),
            });
            continue;
        }
        if in_preset {
            skipped.push(PackSkippedMember {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                reason: "in_preset".to_string(),
            });
            continue;
        }
        if pinned {
            skipped.push(PackSkippedMember {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                reason: "pinned".to_string(),
            });
            continue;
        }

        let central_dir = match skills_cmd::library_dir(&skill.central_path) {
            Ok(path) => path,
            Err(error) => {
                errors.push(PackRemoveError {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    reason: error.message,
                });
                continue;
            }
        };

        match preflight_dormant_candidate_destinations(store, skill, deps, &central_dir) {
            Ok(DestinationPreflightOutcome::Ready(clean_destinations)) => {
                eligible.push(PreflightedDormantCandidate {
                    skill: skill.clone(),
                    central_dir,
                    clean_destinations,
                });
            }
            Ok(DestinationPreflightOutcome::Skip(reason)) => {
                skipped.push(PackSkippedMember {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    reason: reason.to_string(),
                });
            }
            Err(error) => {
                errors.push(PackRemoveError {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    reason: error.message,
                });
            }
        }
    }

    eligible.sort_by(|a, b| a.skill.id.cmp(&b.skill.id));
    skipped.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
    Ok((eligible, skipped, errors))
}

/// Remove (or preview removal of) truly dormant, unpinned skills in a canonical pack.
///
/// Safety guarantees:
/// - `dry_run = true` performs strictly read-only queries (including authoritative
///   in-memory v9 project/linked-workspace projections) with zero lock/DB/disk writes.
/// - `dry_run = false` reconciles registered projects, acquires `RepoLock`, preflights
///   the metadata root, fails closed if unreconciled/offline projects cannot be inspected,
///   preflights all non-active recorded destinations before retirement, restores retired
///   folders on pre-commit DB errors, never short-circuits post-commit cleanup or
///   `sync_metadata` tombstones, preserves `fork-pack-note.<hash16>.json`, and computes
///   `pack_note_preserved` inside the same `RepoLock` critical section.
pub fn remove_dormant_skills_in_pack_internal(
    store: &SkillStore,
    resolved_pack_key: &str,
    dry_run: bool,
) -> Result<PackRemoveDormantReport, AppError> {
    if dry_run {
        let all_skills = store.get_all_skills().map_err(AppError::db)?;
        let proj_report =
            projects_cmd::load_authoritative_deployment_projections_read_only(store, &all_skills)?;
        return remove_dormant_skills_in_pack_dry_run_with_snapshot(
            store,
            resolved_pack_key,
            &all_skills,
            &proj_report.projections,
        );
    }

    projects_cmd::ensure_projects_reconciled_if_needed(store);
    let resolved_key = resolved_pack_key.to_string();

    let locked_result: Result<PackRemoveDormantReport, AppError> =
        sync_metadata::with_repo_lock("packs remove-dormant", || {
            if let Err(err) = curation_notes::preflight_metadata_root() {
                return Ok(Err(AppError::io(format!("{err:#}"))));
            }

            let live_skills = match store.get_all_skills() {
                Ok(skills) => skills,
                Err(err) => return Ok(Err(AppError::db(err))),
            };
            let member_skills: Vec<SkillRecord> = live_skills
                .iter()
                .filter(|s| packs::derive_skill_pack(s).pack_key == resolved_key)
                .cloned()
                .collect();
            if member_skills.is_empty() {
                return Ok(Err(AppError::not_found(format!(
                    "Pack has no live skills: {resolved_key}"
                ))));
            }

            let proj_report = match projects_cmd::load_authoritative_deployment_projections_read_only(
                store,
                &live_skills,
            ) {
                Ok(report) => report,
                Err(err) => return Ok(Err(err)),
            };
            if !proj_report.projects_v10_reconciled
                && proj_report.has_uninspected_offline_project_root
            {
                return Ok(Err(AppError::io(format!(
                    "Cannot safely remove dormant skills in {resolved_key} while unreconciled or offline project root(s) remain uninspected: {}",
                    proj_report.uninspected_project_ids.join(", ")
                ))));
            }

            let (candidates, mut skipped, mut errors) =
                match classify_pack_members_for_dormant_removal(
                    store,
                    &member_skills,
                    &proj_report.projections,
                ) {
                    Ok(classified) => classified,
                    Err(err) => return Ok(Err(err)),
                };
            for err in &errors {
                store.log_audit(
                    AuditDraft::new("remove")
                        .skill(err.skill_id.clone(), err.name.clone())
                        .fail(err.reason.clone()),
                );
            }

            let mut removed = Vec::new();
            let mut deleted_ids: Vec<String> = Vec::new();
            let mut seen_ids: HashSet<String> = HashSet::new();

            for candidate in candidates {
                if !seen_ids.insert(candidate.skill.id.clone()) {
                    continue;
                }
                let skill = match store.get_skill_by_id(&candidate.skill.id) {
                    Ok(Some(skill)) => skill,
                    Ok(None) => {
                        skipped.push(PackSkippedMember {
                            skill_id: candidate.skill.id,
                            name: candidate.skill.name,
                            reason: "already_removed".to_string(),
                        });
                        continue;
                    }
                    Err(err) => {
                        errors.push(PackRemoveError {
                            skill_id: candidate.skill.id,
                            name: candidate.skill.name,
                            reason: format!("{err:#}"),
                        });
                        continue;
                    }
                };

                let retired = match folder_retire::retire(&candidate.central_dir) {
                    Ok(retired) => retired,
                    Err(err) => {
                        let failure =
                            folder_retire::kept_failure(store, &skill.id, &skill.name, &err);
                        errors.push(PackRemoveError {
                            skill_id: skill.id,
                            name: skill.name,
                            reason: failure.reason,
                        });
                        continue;
                    }
                };

                #[cfg(test)]
                let injected_delete_failure = TEST_FAIL_DELETE_SKILL_ID
                    .with(|slot| slot.borrow().as_deref() == Some(skill.id.as_str()));
                #[cfg(not(test))]
                let injected_delete_failure = false;

                let delete_res = if injected_delete_failure {
                    Err(anyhow::anyhow!("injected pre-commit delete_skill failure"))
                } else {
                    store.delete_skill(&skill.id)
                };
                if let Err(err) = delete_res {
                    retired.restore();
                    store.log_audit(
                        AuditDraft::new("remove")
                            .skill(skill.id.clone(), skill.name.clone())
                            .fail(format!("{err:#}")),
                    );
                    errors.push(PackRemoveError {
                        skill_id: skill.id,
                        name: skill.name,
                        reason: format!("{err:#}"),
                    });
                    continue;
                }

                // Committed deletion: discard retired folder and record receipt immediately.
                retired.discard();
                deleted_ids.push(skill.id.clone());
                removed.push(PackDormantCandidate {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                });

                for dest in &candidate.clean_destinations {
                    sync_engine::remove_recorded_target_or_warn(&dest.path, &dest.mode);
                }

                #[cfg(test)]
                let injected_fork_failure = TEST_FAIL_FORK_CLEANUP_SKILL_ID
                    .with(|slot| slot.borrow().as_deref() == Some(skill.id.as_str()));
                #[cfg(not(test))]
                let injected_fork_failure = false;

                let fork_res = if injected_fork_failure {
                    Err(anyhow::anyhow!(
                        "injected post-commit fork-file cleanup failure"
                    ))
                } else {
                    crate::core::fork_files::remove_all_for_unlocked(&skill.id)
                };
                if let Err(err) = fork_res {
                    errors.push(PackRemoveError {
                        skill_id: skill.id.clone(),
                        name: skill.name.clone(),
                        reason: format!("post-commit fork cleanup failed: {err:#}"),
                    });
                }

                crate::core::baseline::forget_base_content(&skill.id);
                crate::core::skill_update_merge::cleanup::forget(&skill.id);
                store.log_audit(
                    AuditDraft::new("remove")
                        .skill(skill.id.clone(), skill.name.clone())
                        .ok(),
                );
            }

            if !deleted_ids.is_empty() {
                if let Err(err) = sync_metadata::write_all_from_db_unlocked(store) {
                    errors.push(PackRemoveError {
                        skill_id: resolved_key.clone(),
                        name: resolved_key.clone(),
                        reason: format!("portable metadata flush failed: {err:#}"),
                    });
                }
                for skill_id in &deleted_ids {
                    if let Err(err) = sync_metadata::note_skill_edit_unlocked(
                        store,
                        skill_id,
                        sync_metadata::SkillEdit::Deleted,
                    ) {
                        errors.push(PackRemoveError {
                            skill_id: skill_id.clone(),
                            name: skill_id.clone(),
                            reason: format!("deferred deletion tombstone failed: {err:#}"),
                        });
                    }
                }
            }

            let pack_note_preserved = match curation_notes::get_curation_note(
                CurationNoteScope::Pack,
                &resolved_key,
            ) {
                Ok(note) => note.is_some(),
                Err(err) => return Ok(Err(AppError::io(format!("{err:#}")))),
            };

            skipped.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
            Ok(Ok(PackRemoveDormantReport {
                ok: errors.is_empty(),
                pack_key: resolved_key,
                dry_run: false,
                would_remove: Vec::new(),
                removed,
                skipped,
                errors,
                pack_note_preserved,
            }))
        })
        .map_err(|err| AppError::io(format!("{err:#}")))?;

    locked_result
}

/// Read-only dry-run helper reusing caller-provided `(all_skills, projections)`
/// so read-only CLI verbs perform at most one workspace scan (`AGY-W10-W2-1`,
/// `AGY-W10-W2-7`, `CODEX-W10-W2-8`).
pub fn remove_dormant_skills_in_pack_dry_run_with_snapshot(
    store: &SkillStore,
    resolved_pack_key: &str,
    all_skills: &[SkillRecord],
    projections: &[SkillDeploymentProjection],
) -> Result<PackRemoveDormantReport, AppError> {
    let member_skills: Vec<SkillRecord> = all_skills
        .iter()
        .filter(|s| packs::derive_skill_pack(s).pack_key == resolved_pack_key)
        .cloned()
        .collect();
    if member_skills.is_empty() {
        return Err(AppError::not_found(format!(
            "Pack has no live skills: {resolved_pack_key}"
        )));
    }
    let (candidates, skipped, errors) =
        classify_pack_members_for_dormant_removal(store, &member_skills, projections)?;
    let would_remove: Vec<PackDormantCandidate> = candidates
        .into_iter()
        .map(|c| PackDormantCandidate {
            skill_id: c.skill.id,
            name: c.skill.name,
        })
        .collect();
    let pack_note_preserved =
        curation_notes::get_curation_note(CurationNoteScope::Pack, resolved_pack_key)
            .map_err(|err| AppError::io(format!("{err:#}")))?
            .is_some();

    Ok(PackRemoveDormantReport {
        ok: errors.is_empty(),
        pack_key: resolved_pack_key.to_string(),
        dry_run: true,
        would_remove,
        removed: Vec::new(),
        skipped,
        errors,
        pack_note_preserved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::error::ErrorKind;
    use crate::core::skill_store::{ScenarioRecord, SkillRecord};
    use std::fs;
    use std::sync::MutexGuard;
    use tempfile::{tempdir, TempDir};

    struct TestEnv {
        _lock: MutexGuard<'static, ()>,
        _tmp: TempDir,
        store: SkillStore,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
            central_repo::set_test_home_dir_override(None);
            crate::core::usage_signals::clear_cache_for_tests();
        }
    }

    fn test_env() -> TestEnv {
        let lock = central_repo::test_base_dir_lock();
        crate::core::usage_signals::clear_cache_for_tests();
        let tmp = tempdir().unwrap();
        let base = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        central_repo::set_test_base_dir_override(Some(base.clone()));
        central_repo::set_test_home_dir_override(Some(home));
        fs::create_dir_all(central_repo::skills_dir()).unwrap();
        let store = SkillStore::new(&base.join("test.db")).unwrap();
        TestEnv {
            _lock: lock,
            _tmp: tmp,
            store,
        }
    }

    fn seed_skill(store: &SkillStore, id: &str, repo_url: &str, tags: &[&str]) {
        let dir = central_repo::skills_dir().join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("---\nname: {id}\n---\n")).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        store
            .insert_skill(&SkillRecord {
                id: id.to_string(),
                name: id.to_string(),
                description: None,
                source_type: "git".to_string(),
                source_ref: Some(repo_url.to_string()),
                source_ref_resolved: Some(repo_url.to_string()),
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: dir.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: now,
                updated_at: now,
                status: "ok".to_string(),
                update_status: "unknown".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        let tag_vec: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
        store.set_tags_for_skill(id, &tag_vec).unwrap();
    }

    #[test]
    fn curation_ipc_handlers_round_trip_notes_packs_prune_and_facet_migration() {
        let env = test_env();
        seed_skill(
            &env.store,
            "s1",
            "https://github.com/lilmgenius/paperthin.git",
            &["paperthin", "acumatica"],
        );
        env.store
            .insert_scenario(&ScenarioRecord {
                id: "p1".to_string(),
                name: "Work".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Unknown scope and missing skill/preset targets fail cleanly.
        assert_eq!(
            get_curation_notes_internal(Some("bogus")).unwrap_err().kind,
            ErrorKind::InvalidInput
        );
        assert_eq!(
            set_curation_note_internal(&env.store, "skill", "missing-id", "note")
                .unwrap_err()
                .kind,
            ErrorKind::NotFound
        );
        assert_eq!(
            set_curation_note_internal(&env.store, "preset", "missing-preset", "note")
                .unwrap_err()
                .kind,
            ErrorKind::NotFound
        );
        assert_eq!(
            set_curation_note_internal(&env.store, "skill", "s1", "   ")
                .unwrap_err()
                .kind,
            ErrorKind::InvalidInput
        );

        // Set skill, preset, live-pack, and orphan-pack notes.
        let s_note =
            set_curation_note_internal(&env.store, "skill", "s1", "Keep pinned for ERP").unwrap();
        assert_eq!(s_note.scope, CurationNoteScope::Skill);
        let p_note =
            set_curation_note_internal(&env.store, "preset", "p1", "Daily preset").unwrap();
        assert_eq!(p_note.scope, CurationNoteScope::Preset);
        let pack_note = set_curation_note_internal(
            &env.store,
            "pack",
            "repo:github.com/lilmgenius/paperthin",
            "Audited pack",
        )
        .unwrap();
        assert_eq!(pack_note.scope, CurationNoteScope::Pack);
        set_curation_note_internal(
            &env.store,
            "pack",
            "repo:github.com/old/removed-pack",
            "Removed last month",
        )
        .unwrap();

        let all_notes = get_curation_notes_internal(None).unwrap();
        assert_eq!(all_notes.len(), 4);

        // Packs list surfaces live pack + note + dormancy counts.
        let packs = list_skill_packs_internal(&env.store).unwrap();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].pack_key, "repo:github.com/lilmgenius/paperthin");
        assert_eq!(packs[0].curation_note.as_deref(), Some("Audited pack"));
        assert_eq!(packs[0].dormant_count, 1);

        // Prune unused pack notes dry-run then real run preserves live pack note.
        let dry = prune_unused_pack_curation_notes_internal(&env.store, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.pruned_pack_keys, vec!["repo:github.com/old/removed-pack"]);
        let real = prune_unused_pack_curation_notes_internal(&env.store, false).unwrap();
        assert!(!real.dry_run);
        assert_eq!(real.pruned_count, 1);
        assert_eq!(get_curation_notes_internal(Some("pack")).unwrap().len(), 1);

        // Clear skill note.
        assert!(clear_curation_note_internal("skill", "s1").unwrap());
        assert!(!clear_curation_note_internal("skill", "s1").unwrap());

        // Preview and race-free apply of tag facet migration (`plan: None, dry_run: false`).
        let preview = preview_tag_facet_migration_internal(&env.store, false).unwrap();
        assert_eq!(preview.total_skills_affected, 1);
        let dry_apply =
            apply_tag_facet_migration_internal(&env.store, None, false, true).unwrap();
        assert!(dry_apply.dry_run);
        let applied =
            apply_tag_facet_migration_internal(&env.store, None, false, false).unwrap();
        assert!(!applied.dry_run);
        assert_eq!(applied.deleted_tags, 1);
        assert_eq!(applied.renamed_tags, 1);
        assert_eq!(
            env.store.get_tags_map().unwrap()["s1"],
            vec!["domain:acumatica".to_string()]
        );

        // Corrupt note file fails closed in `get_curation_notes_internal`.
        fs::write(
            crate::core::sync_metadata::metadata_dir().join("fork-curation-note.s1.json"),
            "{ broken",
        )
        .unwrap();
        assert!(get_curation_notes_internal(Some("skill")).is_err());
    }

    #[test]
    fn managed_skill_dto_surfaces_packs_notes_inherited_presets_and_survives_corrupt_note() {
        let env = test_env();
        seed_skill(
            &env.store,
            "s-direct",
            "https://github.com/acme/tools.git",
            &["domain:tools"],
        );
        seed_skill(
            &env.store,
            "s-dormant",
            "https://github.com/acme/tools.git",
            &[],
        );
        env.store
            .insert_scenario(&ScenarioRecord {
                id: "p-base".to_string(),
                name: "Base".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        env.store
            .insert_scenario(&ScenarioRecord {
                id: "p-child".to_string(),
                name: "Child".to_string(),
                description: None,
                icon: None,
                sort_order: 1,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        env.store
            .add_skill_to_scenario("p-base", "s-direct")
            .unwrap();
        crate::core::preset_composition::set_preset_includes(
            &env.store,
            "p-child",
            &["p-base".to_string()],
        )
        .unwrap();

        set_curation_note_internal(&env.store, "skill", "s-direct", "Primary ERP tool").unwrap();
        // Deliberately write one corrupt note file on `s-dormant` to confirm
        // `get_managed_skills_internal` degrades gracefully instead of failing the grid.
        fs::write(
            crate::core::sync_metadata::metadata_dir().join("fork-curation-note.s-dormant.json"),
            "{ malformed",
        )
        .unwrap();

        let dtos = crate::commands::skills::get_managed_skills_internal(&env.store).unwrap();
        let d_direct = dtos.iter().find(|d| d.id == "s-direct").unwrap();
        assert_eq!(d_direct.pack_key, "repo:github.com/acme/tools");
        assert_eq!(d_direct.pack_label, "acme/tools");
        assert_eq!(d_direct.pack_kind, "repo");
        assert!(d_direct.in_any_preset);
        assert_eq!(d_direct.curation_note.as_deref(), Some("Primary ERP tool"));

        let d_dormant = dtos.iter().find(|d| d.id == "s-dormant").unwrap();
        assert_eq!(d_dormant.pack_key, "repo:github.com/acme/tools");
        assert!(!d_dormant.in_any_preset);
        assert_eq!(d_dormant.curation_note, None);
    }

    fn create_dir_link_for_test(target: &Path, link: &Path) {
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        #[cfg(windows)]
        junction::create(target, link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn r1_v9_unreconciled_project_and_linked_workspace_protect_deployed_skills_and_offline_fails_closed() {
        let env = test_env();
        let pack_url = "https://github.com/acme/v9-pack.git";
        let pack_key = "repo:github.com/acme/v9-pack";
        seed_skill(&env.store, "s-proj", pack_url, &[]);
        seed_skill(&env.store, "s-nested", pack_url, &[]);
        seed_skill(&env.store, "s-dormant", pack_url, &[]);

        // Register an unreconciled v9-like project with a symlink to `s-proj`.
        let proj_root = env._tmp.path().join("v9-project");
        let proj_link = proj_root.join(".claude/skills/s-proj");
        create_dir_link_for_test(&crate::core::central_repo::skills_dir().join("s-proj"), &proj_link);
        env.store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: "p-v9-proj".to_string(),
                name: "V9Proj".to_string(),
                path: proj_root.to_string_lossy().to_string(),
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Register an unreconciled linked workspace with a nested category link
        // `cat/s-nested` AND an offline disabled root guarded by `OfflineRootGuard`.
        let linked_enabled = env._tmp.path().join("linked-enabled");
        let linked_disabled_offline = env._tmp.path().join("linked-disabled-offline");
        fs::create_dir_all(&linked_disabled_offline).unwrap();
        create_dir_link_for_test(
            &crate::core::central_repo::skills_dir().join("s-nested"),
            &linked_enabled.join("cat/s-nested"),
        );
        env.store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: "p-v9-linked".to_string(),
                name: "V9Linked".to_string(),
                path: linked_enabled.to_string_lossy().to_string(),
                workspace_type: "linked".to_string(),
                linked_agent_key: Some("hermes".to_string()),
                linked_agent_name: Some("Hermes".to_string()),
                disabled_path: Some(linked_disabled_offline.to_string_lossy().to_string()),
                sort_order: 1,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Ensure `projects_v10_reconciled` is unset.
        assert_ne!(
            env.store.get_setting("projects_v10_reconciled").unwrap().as_deref(),
            Some("1")
        );

        {
            let _offline =
                skill_identity::OfflineRootGuard::new(vec![linked_disabled_offline.clone()]);
            let fs_log = skill_identity::FsAccessLogGuard::start();

            let all_skills = env.store.get_all_skills().unwrap();
            let report =
                projects_cmd::load_authoritative_deployment_projections_read_only(&env.store, &all_skills)
                    .unwrap();
            assert!(report.has_uninspected_offline_project_root);
            assert!(
                report.projections.iter().any(|p| p.skill_id == "s-proj"),
                "must synthesize unreconciled project deployment"
            );
            assert!(
                report.projections.iter().any(|p| p.skill_id == "s-nested"),
                "must recursively synthesize nested linked-workspace deployment even when disabled root is offline"
            );

            // Verify 0 probes inside offline disabled root.
            let offline_norm = target_registry::normalize_platform_dir_key(
                &linked_disabled_offline.to_string_lossy(),
            );
            let touched = fs_log.snapshot();
            assert!(
                touched.iter().all(|p| {
                    !target_registry::normalize_platform_dir_key(&p.to_string_lossy())
                        .starts_with(&offline_norm)
                }),
                "must perform 0 probes inside offline disabled root; touched={touched:?}"
            );

            // Dry-run preview protects both deployed skills and writes nothing.
            let preview = remove_dormant_skills_in_pack_internal(&env.store, pack_key, true).unwrap();
            assert_eq!(preview.would_remove.len(), 1);
            assert_eq!(preview.would_remove[0].skill_id, "s-dormant");
            assert_eq!(preview.skipped.len(), 2);

            // Live removal MUST fail closed while an unreconciled offline root exists!
            let blocked =
                remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap_err();
            assert_eq!(blocked.kind, ErrorKind::Io);
            assert!(crate::core::central_repo::skills_dir().join("s-dormant").exists());
            assert!(crate::core::central_repo::skills_dir().join("s-proj").exists());
            assert!(crate::core::central_repo::skills_dir().join("s-nested").exists());
        }

        // Now all roots are online: `list_skill_packs_internal` and live removal reconcile
        // and protect `s-proj` + `s-nested`, deleting ONLY `s-dormant`.
        let packs = list_skill_packs_internal(&env.store).unwrap();
        let summary = packs.iter().find(|p| p.pack_key == pack_key).unwrap();
        assert_eq!(summary.deployed_count, 2);
        assert_eq!(summary.dormant_count, 1);

        let applied = remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(applied.ok);
        assert_eq!(applied.removed.len(), 1);
        assert_eq!(applied.removed[0].skill_id, "s-dormant");
        assert_eq!(applied.skipped.len(), 2);
        assert!(applied.skipped.iter().all(|s| s.reason == "deployed"));
        assert!(!crate::core::central_repo::skills_dir().join("s-dormant").exists());
        assert!(crate::core::central_repo::skills_dir().join("s-proj").exists());
        assert!(crate::core::central_repo::skills_dir().join("s-nested").exists());
        assert!(env.store.get_skill_by_id("s-proj").unwrap().is_some());
        assert!(proj_link.exists());
    }

    #[test]
    fn r1_codex4_project_matching_respects_physical_link_identity_and_ignores_colliding_names_and_foreign_links() {
        let env = test_env();
        let pack_url = "https://github.com/acme/review-pack.git";
        // Two distinct managed skills sharing display name "Review".
        for (id, body) in [("s-review-a", "# Review A"), ("s-review-b", "# Review B")] {
            let dir = crate::core::central_repo::skills_dir().join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("---\nname: Review\n---\n{body}\n")).unwrap();
            let hash = content_hash::hash_directory(&dir).unwrap();
            env.store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: "Review".to_string(),
                    description: None,
                    source_type: "git".to_string(),
                    source_ref: Some(pack_url.to_string()),
                    source_ref_resolved: Some(pack_url.to_string()),
                    source_subpath: None,
                    source_branch: Some("main".to_string()),
                    source_revision: None,
                    remote_revision: None,
                    central_path: dir.to_string_lossy().to_string(),
                    content_hash: Some(hash),
                    enabled: true,
                    created_at: 1,
                    updated_at: 1,
                    status: "ok".to_string(),
                    update_status: "up_to_date".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        }

        // Foreign directory outside central library whose basename matches `s-review-b`.
        let foreign_dir = env._tmp.path().join("foreign/s-review-b");
        fs::create_dir_all(&foreign_dir).unwrap();
        fs::write(foreign_dir.join("SKILL.md"), "---\nname: Review\n---\n# Foreign\n").unwrap();

        let proj_root = env._tmp.path().join("proj-collision");
        create_dir_link_for_test(
            &crate::core::central_repo::skills_dir().join("s-review-a"),
            &proj_root.join(".claude/skills/s-review-a"),
        );
        create_dir_link_for_test(&foreign_dir, &proj_root.join(".claude/skills/s-review-b"));
        env.store
            .insert_project(&crate::core::skill_store::ProjectRecord {
                id: "p-coll".to_string(),
                name: "CollProj".to_string(),
                path: proj_root.to_string_lossy().to_string(),
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let all_skills = env.store.get_all_skills().unwrap();
        let report =
            projects_cmd::load_authoritative_deployment_projections_read_only(&env.store, &all_skills)
                .unwrap();
        assert!(report.projections.iter().any(|p| p.skill_id == "s-review-a"));
        assert!(
            !report.projections.iter().any(|p| p.skill_id == "s-review-b"),
            "foreign symlink and colliding display name must never attribute deployment to s-review-b"
        );
    }

    #[test]
    fn r1_dormant_removal_preflights_diverged_copy_cleans_disabled_unified_link_and_recovers_partial_batch() {
        let env = test_env();
        let pack_url = "https://github.com/acme/cleanup-pack.git";
        let pack_key = "repo:github.com/acme/cleanup-pack";

        seed_skill(&env.store, "s-diverged-copy", pack_url, &[]);
        seed_skill(&env.store, "s-disabled-link", pack_url, &[]);
        seed_skill(&env.store, "s-restore-me", pack_url, &[]);
        seed_skill(&env.store, "s-batch-1", pack_url, &[]);
        seed_skill(&env.store, "s-batch-2", pack_url, &[]);
        seed_skill(&env.store, "s-batch-3", pack_url, &[]);

        // Register a unified Hermes instance target.
        let inst_dir = env._tmp.path().join("hermes-alt-skills");
        fs::create_dir_all(&inst_dir).unwrap();
        env.store
            .upsert_deployment_target(&target_registry::DeploymentTargetRecord {
                id: "instance:hermes:alt".to_string(),
                kind: target_registry::TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("alt".to_string()),
                project_id: None,
                display_name: "Hermes Alt".to_string(),
                skills_dir: inst_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "test".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // (a) Inactive copy whose target copy was locally modified -> MUST be skipped!
        let diverged_dest = inst_dir.join("s-diverged-copy");
        fs::create_dir_all(&diverged_dest).unwrap();
        fs::write(
            diverged_dest.join("SKILL.md"),
            "---\nname: s-diverged-copy\n---\nLOCAL TARGET EDITS\n",
        )
        .unwrap();
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-div".to_string(),
                skill_id: "s-diverged-copy".to_string(),
                target_id: "instance:hermes:alt".to_string(),
                relative_path: "s-diverged-copy".to_string(),
                target_path: diverged_dest.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // (b) Disabled unified non-global symlink pointing to `s-disabled-link` -> MUST be cleaned!
        let disabled_link = inst_dir.join("s-disabled-link");
        create_dir_link_for_test(
            &crate::core::central_repo::skills_dir().join("s-disabled-link"),
            &disabled_link,
        );
        env.store
            .upsert_deployment(&target_registry::DeploymentRecord {
                id: "dep-link".to_string(),
                skill_id: "s-disabled-link".to_string(),
                target_id: "instance:hermes:alt".to_string(),
                relative_path: "s-disabled-link".to_string(),
                target_path: disabled_link.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: false,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Seed portable metadata so we can verify `reindex_from_metadata` never resurrects deleted skills.
        sync_metadata::write_all_from_db(&env.store).unwrap();
        set_curation_note_internal(&env.store, "pack", pack_key, "Preserve me").unwrap();

        // Dry-run must skip `s-diverged-copy` with `diverged_inactive_copy`.
        let dry = remove_dormant_skills_in_pack_internal(&env.store, pack_key, true).unwrap();
        assert!(dry.pack_note_preserved);
        assert!(dry
            .skipped
            .iter()
            .any(|s| s.skill_id == "s-diverged-copy" && s.reason == "diverged_inactive_copy"));

        // Inject pre-commit DB delete failure on `s-restore-me` AND post-commit fork-cleanup
        // failure on middle batch member `s-batch-2`.
        TEST_FAIL_DELETE_SKILL_ID.with(|slot| *slot.borrow_mut() = Some("s-restore-me".to_string()));
        TEST_FAIL_FORK_CLEANUP_SKILL_ID
            .with(|slot| *slot.borrow_mut() = Some("s-batch-2".to_string()));
        let report = remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        TEST_FAIL_DELETE_SKILL_ID.with(|slot| *slot.borrow_mut() = None);
        TEST_FAIL_FORK_CLEANUP_SKILL_ID.with(|slot| *slot.borrow_mut() = None);

        assert!(!report.ok, "errors must set ok=false while preserving partial receipts");
        assert!(report.pack_note_preserved);
        // Diverged copy preserved on disk & in SQLite.
        assert!(diverged_dest.join("SKILL.md").exists());
        assert!(env.store.get_skill_by_id("s-diverged-copy").unwrap().is_some());
        // Pre-commit DB delete failure restored `s-restore-me`'s central folder!
        assert!(crate::core::central_repo::skills_dir()
            .join("s-restore-me/SKILL.md")
            .exists());
        assert!(env.store.get_skill_by_id("s-restore-me").unwrap().is_some());
        // Disabled unified link removed cleanly on disk with zero dangling links!
        assert!(fs::symlink_metadata(&disabled_link).is_err());
        // All 4 committed deletions (`s-disabled-link`, `s-batch-1`, `s-batch-2`, `s-batch-3`)
        // appear in `removed` even though `s-batch-2` failed post-commit fork cleanup!
        for id in ["s-disabled-link", "s-batch-1", "s-batch-2", "s-batch-3"] {
            assert!(
                report.removed.iter().any(|r| r.skill_id == id),
                "expected {id} in removed; got {:?}",
                report.removed
            );
            assert!(env.store.get_skill_by_id(id).unwrap().is_none());
        }
        assert!(report
            .errors
            .iter()
            .any(|e| e.skill_id == "s-batch-2" && e.reason.contains("fork cleanup")));

        // Portable metadata was flushed despite mid-batch cleanup error, so reindex does NOT resurrect them!
        sync_metadata::reindex_from_metadata(&env.store).unwrap();
        for id in ["s-disabled-link", "s-batch-1", "s-batch-2", "s-batch-3"] {
            assert!(
                env.store.get_skill_by_id(id).unwrap().is_none(),
                "reindex must not resurrect committed deletion {id}"
            );
        }

        // Clearing the pack note updates in-lock `pack_note_preserved` truthfully to `false`.
        clear_curation_note_internal("pack", pack_key).unwrap();
        let after_clear =
            remove_dormant_skills_in_pack_internal(&env.store, pack_key, false).unwrap();
        assert!(!after_clear.pack_note_preserved);
        assert!(after_clear.removed.iter().any(|r| r.skill_id == "s-restore-me"));
    }

    #[test]
    fn r1_curation_note_canonical_keys_lock_first_existence_and_error_kinds() {
        let env = test_env();
        seed_skill(&env.store, "s-race", "https://github.com/acme/tools.git", &[]);
        env.store
            .insert_scenario(&ScenarioRecord {
                id: "p-race".to_string(),
                name: "RacePreset".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Non-canonical pack keys fail with `InvalidInput`.
        for bad in [
            "https://github.com/acme/tools",
            "github.com/acme/tools",
            "Acem Tools",
            "typo-label",
        ] {
            let err = set_curation_note_internal(&env.store, "pack", bad, "Note").unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput, "bad pack key {bad:?}");
        }
        // Canonical empty pack key succeeds.
        assert!(
            set_curation_note_internal(&env.store, "pack", "repo:github.com/acme/retired", "Ok")
                .is_ok()
        );

        // Missing pack returns `NotFound` for BOTH `dry_run: true` and `dry_run: false`.
        let dry_nf = remove_dormant_skills_in_pack_internal(
            &env.store,
            "repo:github.com/acme/nonexistent",
            true,
        )
        .unwrap_err();
        assert_eq!(dry_nf.kind, ErrorKind::NotFound);
        let live_nf = remove_dormant_skills_in_pack_internal(
            &env.store,
            "repo:github.com/acme/nonexistent",
            false,
        )
        .unwrap_err();
        assert_eq!(live_nf.kind, ErrorKind::NotFound);

        // Lock-first existence check: hold `RepoLock`, delete skill & preset while locked,
        // release lock -> concurrent `set_curation_note_internal` waiting on `RepoLock` sees
        // them gone and returns `NotFound` without writing any orphan note file!
        let db_path = env._tmp.path().join("repo/test.db");
        let lock = crate::core::repo_lock::RepoLock::acquire_foreground("test holder").unwrap();
        let db_path_skill = db_path.clone();
        let t_skill = std::thread::spawn(move || {
            let thread_store = SkillStore::new(&db_path_skill).unwrap();
            set_curation_note_internal(&thread_store, "skill", "s-race", "Should fail")
        });
        let db_path_preset = db_path.clone();
        let t_preset = std::thread::spawn(move || {
            let thread_store = SkillStore::new(&db_path_preset).unwrap();
            set_curation_note_internal(&thread_store, "preset", "p-race", "Should fail")
        });
        std::thread::sleep(std::time::Duration::from_millis(80));
        env.store.delete_skill("s-race").unwrap();
        env.store.delete_scenario("p-race").unwrap();
        drop(lock);

        let skill_err = t_skill.join().unwrap().unwrap_err();
        assert_eq!(skill_err.kind, ErrorKind::NotFound);
        let preset_err = t_preset.join().unwrap().unwrap_err();
        assert_eq!(preset_err.kind, ErrorKind::NotFound);
        assert!(curation_notes::get_curation_note(CurationNoteScope::Skill, "s-race")
            .unwrap()
            .is_none());
        assert!(curation_notes::get_curation_note(CurationNoteScope::Preset, "p-race")
            .unwrap()
            .is_none());
    }

    #[test]
    fn r1_managed_skill_dto_propagates_preset_membership_db_errors() {
        let env = test_env();
        seed_skill(&env.store, "s-preset-err", "https://github.com/acme/tools.git", &[]);
        env.store
            .in_write_transaction(|conn| conn.execute_batch("DROP TABLE scenario_skills;"))
            .unwrap();

        let err_all = crate::commands::skills::get_managed_skills_internal(&env.store).unwrap_err();
        assert_eq!(err_all.kind, ErrorKind::Database);
        let err_one =
            crate::commands::skills::managed_skill_by_id(&env.store, "s-preset-err").unwrap_err();
        assert_eq!(err_one.kind, ErrorKind::Database);
    }
}
