//! Tauri IPC commands for Stage 2 Track 4 curation surfaces (`B-9`, `B-10`, `B-14`, `F19`).
//!
//! Thin wrappers over `core::{packs, tag_facets, curation_notes, usage_signals}`
//! executing on blocking threads so UI responsiveness is preserved.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use tauri::State;

use crate::commands::skills as skills_cmd;
use crate::core::audit_log::AuditDraft;
use crate::core::curation_notes::{self, CurationNoteRecord, CurationNoteScope};
use crate::core::error::AppError;
use crate::core::folder_retire;
use crate::core::packs::{self, PackSummaryDto};
use crate::core::pinning;
use crate::core::skill_store::{SkillRecord, SkillStore};
use crate::core::sync_engine;
use crate::core::sync_metadata;
use crate::core::tag_facets::{self, TagFacetMigrationPlan, TagFacetMigrationReport};
use crate::core::target_registry::SkillDeploymentProjection;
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
    packs::summarize_packs(store).map_err(|err| AppError::internal(format!("{err:#}")))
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

pub fn set_curation_note_internal(
    store: &SkillStore,
    scope: &str,
    target_key: &str,
    note: &str,
) -> Result<CurationNoteRecord, AppError> {
    let parsed_scope = parse_scope(scope)?;
    let trimmed_key = target_key.trim();
    if trimmed_key.is_empty() {
        return Err(AppError::invalid_input(
            "Target key for curation note cannot be empty",
        ));
    }
    if note.trim().is_empty() {
        return Err(AppError::invalid_input(
            "Curation note cannot be empty; use clear_curation_note to remove it",
        ));
    }

    match parsed_scope {
        CurationNoteScope::Skill => {
            if store
                .get_skill_by_id(trimmed_key)
                .map_err(AppError::db)?
                .is_none()
            {
                return Err(AppError::not_found(format!(
                    "Skill not found: {trimmed_key}"
                )));
            }
        }
        CurationNoteScope::Preset => {
            let exists = store
                .get_all_scenarios()
                .map_err(AppError::db)?
                .into_iter()
                .any(|scenario| scenario.id == trimmed_key);
            if !exists {
                return Err(AppError::not_found(format!(
                    "Preset not found: {trimmed_key}"
                )));
            }
        }
        CurationNoteScope::Pack => {
            // Pack notes are intentionally allowed even after a pack's last skill
            // was removed so rejection/curation context can be recorded (`B-14`).
        }
    }

    let written = curation_notes::set_curation_note(parsed_scope, trimmed_key, note)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))?;
    written.ok_or_else(|| {
        AppError::internal("set_curation_note unexpectedly cleared a non-empty note")
    })
}

pub fn clear_curation_note_internal(
    scope: &str,
    target_key: &str,
) -> Result<bool, AppError> {
    let parsed_scope = parse_scope(scope)?;
    let trimmed_key = target_key.trim();
    if trimmed_key.is_empty() {
        return Err(AppError::invalid_input(
            "Target key for curation note cannot be empty",
        ));
    }
    curation_notes::clear_curation_note(parsed_scope, trimmed_key)
        .map_err(|err| AppError::invalid_input(format!("{err:#}")))
}

pub fn prune_unused_pack_curation_notes_internal(
    store: &SkillStore,
    dry_run: bool,
) -> Result<PrunePackNotesResultDto, AppError> {
    let pruned_pack_keys = curation_notes::prune_unused_pack_notes(store, dry_run)
        .map_err(|err| AppError::internal(format!("{err:#}")))?;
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
        .map_err(|err| AppError::internal(format!("{err:#}")))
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
                .map_err(|err| AppError::invalid_input(format!("{err:#}")))
        }
        (None, true) => {
            let computed = tag_facets::plan_tag_facet_migration(store, drop_profile_tags)
                .map_err(|err| AppError::internal(format!("{err:#}")))?;
            tag_facets::apply_tag_facet_migration(store, Some(computed.actions), true)
                .map_err(|err| AppError::invalid_input(format!("{err:#}")))
        }
        (None, false) => tag_facets::plan_and_apply_tag_facet_migration(store, drop_profile_tags)
            .map_err(|err| AppError::invalid_input(format!("{err:#}"))),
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

fn classify_pack_members_for_dormant_removal(
    store: &SkillStore,
    member_skills: &[SkillRecord],
) -> Result<(Vec<PackDormantCandidate>, Vec<PackSkippedMember>), AppError> {
    let projections = store
        .list_all_skill_deployment_projections()
        .map_err(AppError::db)?;
    let mut deployments_by_skill: HashMap<String, Vec<SkillDeploymentProjection>> = HashMap::new();
    for proj in projections {
        deployments_by_skill
            .entry(proj.skill_id.clone())
            .or_default()
            .push(proj);
    }
    let in_any_preset =
        packs::compute_skills_in_any_preset(store).map_err(|err| AppError::internal(format!("{err:#}")))?;

    let mut eligible = Vec::new();
    let mut skipped = Vec::new();
    for skill in member_skills {
        let deps = deployments_by_skill
            .get(&skill.id)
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
        } else if in_preset {
            skipped.push(PackSkippedMember {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                reason: "in_preset".to_string(),
            });
        } else if pinned {
            skipped.push(PackSkippedMember {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                reason: "pinned".to_string(),
            });
        } else {
            eligible.push(PackDormantCandidate {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
            });
        }
    }

    eligible.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
    skipped.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
    Ok((eligible, skipped))
}

/// Remove (or preview removal of) truly dormant, unpinned skills in a canonical pack.
///
/// Safety guarantees:
/// - `dry_run = true` performs strictly read-only queries and creates zero lock/DB/disk writes.
/// - `dry_run = false` acquires `RepoLock`, re-verifies dormancy, preset membership, pin
///   status, and library path containment inside the lock, retires folders safely, clears
///   skill-scoped fork files (including `fork-curation-note.<skill_id>.json`), records
///   `sync_metadata` edits, and ALWAYS preserves `fork-pack-note.<hash16>.json`.
pub fn remove_dormant_skills_in_pack_internal(
    store: &SkillStore,
    resolved_pack_key: &str,
    pack_note_preserved: bool,
    dry_run: bool,
) -> Result<PackRemoveDormantReport, AppError> {
    if dry_run {
        let member_skills: Vec<SkillRecord> = store
            .get_all_skills()
            .map_err(AppError::db)?
            .into_iter()
            .filter(|s| packs::derive_skill_pack(s).pack_key == resolved_pack_key)
            .collect();
        if member_skills.is_empty() {
            return Err(AppError::not_found(format!(
                "Pack has no live skills: {resolved_pack_key}"
            )));
        }
        let (would_remove, skipped) =
            classify_pack_members_for_dormant_removal(store, &member_skills)?;
        return Ok(PackRemoveDormantReport {
            ok: true,
            pack_key: resolved_pack_key.to_string(),
            dry_run: true,
            would_remove,
            removed: Vec::new(),
            skipped,
            errors: Vec::new(),
            pack_note_preserved,
        });
    }

    let resolved_key = resolved_pack_key.to_string();
    sync_metadata::with_repo_lock("packs remove-dormant", || {
        let live_skills = store.get_all_skills()?;
        let member_skills: Vec<SkillRecord> = live_skills
            .into_iter()
            .filter(|s| packs::derive_skill_pack(s).pack_key == resolved_key)
            .collect();
        if member_skills.is_empty() {
            anyhow::bail!("Pack has no live skills: {resolved_key}");
        }

        let (candidates, mut skipped) =
            classify_pack_members_for_dormant_removal(store, &member_skills)
                .map_err(|e| anyhow::anyhow!(e.message))?;
        let mut removed = Vec::new();
        let mut errors = Vec::new();
        let mut deleted_ids: Vec<String> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        for candidate in candidates {
            if !seen_ids.insert(candidate.skill_id.clone()) {
                continue;
            }
            let Some(skill) = store.get_skill_by_id(&candidate.skill_id)? else {
                skipped.push(PackSkippedMember {
                    skill_id: candidate.skill_id,
                    name: candidate.name,
                    reason: "already_removed".to_string(),
                });
                continue;
            };

            let central = match skills_cmd::library_dir(&skill.central_path) {
                Ok(path) => path,
                Err(error) => {
                    store.log_audit(
                        AuditDraft::new("remove")
                            .skill(skill.id.clone(), skill.name.clone())
                            .fail(error.message.clone()),
                    );
                    errors.push(PackRemoveError {
                        skill_id: skill.id,
                        name: skill.name,
                        reason: error.message,
                    });
                    continue;
                }
            };

            let retired = match folder_retire::retire(&central) {
                Ok(retired) => retired,
                Err(err) => {
                    let failure = folder_retire::kept_failure(store, &skill.id, &skill.name, &err);
                    errors.push(PackRemoveError {
                        skill_id: skill.id,
                        name: skill.name,
                        reason: failure.reason,
                    });
                    continue;
                }
            };

            let targets = store.get_targets_for_skill(&skill.id)?;
            for target in &targets {
                sync_engine::remove_recorded_target_or_warn(
                    &PathBuf::from(&target.target_path),
                    &target.mode,
                );
            }

            if let Err(err) = store.delete_skill(&skill.id) {
                retired.restore();
                errors.push(PackRemoveError {
                    skill_id: skill.id,
                    name: skill.name,
                    reason: format!("{err:#}"),
                });
                continue;
            }
            retired.discard();
            crate::core::fork_files::remove_all_for_unlocked(&skill.id)?;
            crate::core::baseline::forget_base_content(&skill.id);
            crate::core::skill_update_merge::cleanup::forget(&skill.id);
            store.log_audit(
                AuditDraft::new("remove")
                    .skill(skill.id.clone(), skill.name.clone())
                    .ok(),
            );
            deleted_ids.push(skill.id.clone());
            removed.push(PackDormantCandidate {
                skill_id: skill.id,
                name: skill.name,
            });
        }

        if !deleted_ids.is_empty() {
            sync_metadata::write_all_from_db_unlocked(store)?;
            for skill_id in &deleted_ids {
                sync_metadata::note_skill_edit_unlocked(
                    store,
                    skill_id,
                    sync_metadata::SkillEdit::Deleted,
                )?;
            }
        }

        skipped.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
        Ok(PackRemoveDormantReport {
            ok: errors.is_empty(),
            pack_key: resolved_key,
            dry_run: false,
            would_remove: Vec::new(),
            removed,
            skipped,
            errors,
            pack_note_preserved,
        })
    })
    .map_err(|err| AppError::internal(format!("{err:#}")))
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
}
