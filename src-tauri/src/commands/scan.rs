use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::State;

use crate::core::{
    error::AppError,
    installer, scanner,
    skill_identity::{self, NonWakingPathStatus},
    skill_store::{DiscoveredSkillRecord, SkillRecord, SkillStore},
    sync_metadata,
    target_registry::{
        self, DeploymentTargetRecord, OwnershipClass, TargetKind, UserDisposition,
    },
    target_sync, tool_adapters,
};

#[path = "inbox.rs"]
pub mod inbox;

fn canonicalize_lossy(path: &str) -> PathBuf {
    skill_identity::canonicalize_existing_non_waking(Path::new(path))
        .unwrap_or_else(|| PathBuf::from(path))
}

fn match_imported_skill_id(
    rec: &DiscoveredSkillRecord,
    managed_skills: &[SkillRecord],
) -> Option<String> {
    let found_path = canonicalize_lossy(&rec.found_path);
    if let Some(existing) = managed_skills.iter().find(|skill| {
        skill.source_ref.as_deref().map(canonicalize_lossy).as_ref() == Some(&found_path)
            || skill
                .source_ref_resolved
                .as_deref()
                .map(canonicalize_lossy)
                .as_ref()
                == Some(&found_path)
    }) {
        return Some(existing.id.clone());
    }

    if let Some(fingerprint) = rec.fingerprint.as_deref() {
        if let Some(existing) = managed_skills
            .iter()
            .find(|skill| skill.content_hash.as_deref() == Some(fingerprint))
        {
            return Some(existing.id.clone());
        }
    }

    None
}

fn entry_leaf_name(relative_path: &str) -> &str {
    relative_path
        .rsplit('/')
        .next()
        .unwrap_or(relative_path)
}

fn paths_match_exact_or_physical(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    skill_identity::same_physical_entry_non_waking(Path::new(a), Path::new(b))
}

fn dir_is_reachable_non_waking(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || skill_identity::is_offline_or_stopped_wsl_path(trimmed).is_some() {
        return false;
    }
    matches!(
        skill_identity::resolve_path_non_waking(Path::new(trimmed), true, false),
        NonWakingPathStatus::Resolved { is_dir: true, .. }
    )
}

/// Idempotently seed `global:<adapter.key>` scanner targets for enabled,
/// installed adapters on first run before unified target scanning (`AGY-W8-W2-1`,
/// `CODEX-W8-W2-3`).
///
/// Honors `disabled_tools`, preserves existing `enabled`/`hidden` user toggles,
/// never auto-seeds opt-in `shared:user_agents`, never wakes stopped WSL distros,
/// and avoids duplicating roots already covered by another registered target.
fn ensure_installed_global_scan_targets(store: &SkillStore) -> Result<(), AppError> {
    let disabled: HashSet<String> = store
        .get_setting("disabled_tools")
        .map_err(AppError::db)?
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
        .into_iter()
        .collect();

    let existing_targets = store.list_deployment_targets().map_err(AppError::db)?;
    let existing_ids: HashSet<String> = existing_targets.iter().map(|t| t.id.clone()).collect();
    let mut covered_roots: Vec<PathBuf> = existing_targets
        .iter()
        .filter_map(|target| {
            let eff = skill_identity::effective_target_skills_dir(store, target);
            dir_is_reachable_non_waking(&eff).then(|| PathBuf::from(eff))
        })
        .collect();

    let now = chrono::Utc::now().timestamp_millis();
    for adapter in tool_adapters::all_tool_adapters(store) {
        if disabled.contains(&adapter.key) {
            continue;
        }
        let target_id = target_registry::global_target_id(&adapter.key);
        if existing_ids.contains(&target_id) {
            continue;
        }
        if !adapter.is_installed() {
            continue;
        }

        let skills_dir = adapter.skills_dir();
        let skills_dir_str = skills_dir.to_string_lossy().to_string();
        if !dir_is_reachable_non_waking(&skills_dir_str) {
            continue;
        }
        if covered_roots
            .iter()
            .any(|root| skill_identity::same_physical_dir_root_non_waking(root, &skills_dir))
        {
            continue;
        }

        let stored_skills_dir = if adapter.override_skills_dir.is_some() || adapter.is_custom {
            skills_dir_str
        } else {
            format!("global://{}", adapter.key)
        };
        let record = DeploymentTargetRecord {
            id: target_id,
            kind: TargetKind::GlobalAgent,
            agent_key: adapter.key.clone(),
            instance_key: None,
            project_id: None,
            display_name: adapter.display_name.clone(),
            skills_dir: stored_skills_dir,
            disabled_dir: None,
            recursive_scan: adapter.recursive_scan || adapter.key == "hermes",
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: if adapter.is_custom {
                "custom_tool".to_string()
            } else {
                "builtin".to_string()
            },
            enabled: true,
            hidden: false,
            created_at: now,
            updated_at: now,
        };
        store
            .upsert_discovered_target_preserving_prefs(&record)
            .map_err(AppError::db)?;
        covered_roots.push(skills_dir);
    }

    Ok(())
}

struct RegisteredTargetGuardEntry {
    target_id: String,
    effective_root: String,
    incomplete: bool,
    canon_root: Option<Option<PathBuf>>,
    protection_block_reason: Option<Option<String>>,
}

struct ContainingTargetGuard {
    entries: Vec<RegisteredTargetGuardEntry>,
}

impl ContainingTargetGuard {
    fn from_targets(
        store: &SkillStore,
        targets: &[DeploymentTargetRecord],
        incomplete_targets: &std::collections::BTreeSet<String>,
    ) -> Self {
        let entries = targets
            .iter()
            .filter_map(|target| {
                let effective_root = skill_identity::effective_target_skills_dir(store, target);
                if effective_root.trim().is_empty() {
                    return None;
                }
                Some(RegisteredTargetGuardEntry {
                    target_id: target.id.clone(),
                    effective_root,
                    incomplete: incomplete_targets.contains(&target.id),
                    canon_root: None,
                    protection_block_reason: None,
                })
            })
            .collect();
        Self { entries }
    }

    fn block_reason(&mut self, source_path: &str) -> Option<String> {
        let mut canon_source: Option<Option<PathBuf>> = None;

        for entry in &mut self.entries {
            let lexically_inside =
                target_registry::strip_lexical_prefix(source_path, &entry.effective_root)
                    .is_some()
                    || (target_registry::is_wsl_unc_path(source_path)
                        && target_registry::is_wsl_unc_path(&entry.effective_root)
                        && target_registry::strip_lexical_prefix(
                            &skill_identity::canonical_wsl_or_local_dir_key(source_path),
                            &skill_identity::canonical_wsl_or_local_dir_key(&entry.effective_root),
                        )
                        .is_some());
            let physically_inside = if lexically_inside
                || skill_identity::is_offline_or_stopped_wsl_path(&entry.effective_root).is_some()
            {
                false
            } else {
                let src = canon_source.get_or_insert_with(|| {
                    skill_identity::canonicalize_dir_non_waking(Path::new(source_path))
                });
                src.as_ref().is_some_and(|src_path| {
                    let root = entry.canon_root.get_or_insert_with(|| {
                        skill_identity::canonicalize_dir_non_waking(Path::new(
                            &entry.effective_root,
                        ))
                    });
                    root.as_ref()
                        .is_some_and(|root_path| src_path.starts_with(root_path))
                })
            };

            if !lexically_inside && !physically_inside {
                continue;
            }

            if entry.incomplete {
                return Some(format!(
                    "Refusing to import '{source_path}': owning target '{}' had an incomplete scan; re-scan when target metadata is accessible",
                    entry.target_id
                ));
            }

            let protection_block = entry.protection_block_reason.get_or_insert_with(|| {
                if !dir_is_reachable_non_waking(&entry.effective_root) {
                    return Some(format!(
                        "owning target '{}' is offline or unreachable",
                        entry.target_id
                    ));
                }
                match target_sync::TargetProtectionGuard::load(Path::new(&entry.effective_root)) {
                    Ok(_) => None,
                    Err(err) => Some(format!(
                        "owning target '{}' protection metadata could not be verified ({err:#})",
                        entry.target_id
                    )),
                }
            });
            if let Some(reason) = protection_block {
                return Some(format!("Refusing to import '{source_path}': {reason}"));
            }
        }

        None
    }
}

fn source_blocked_by_any_containing_target(
    store: &SkillStore,
    targets: &[DeploymentTargetRecord],
    incomplete_targets: &std::collections::BTreeSet<String>,
    source_path: &str,
) -> Option<String> {
    ContainingTargetGuard::from_targets(store, targets, incomplete_targets)
        .block_reason(source_path)
}

/// Project actionable unmanaged `target_entries` into `DiscoveredSkillRecord`
/// rows without writing to the retired `discovered_skills` table (`F6`).
///
/// Excludes disabled/hidden targets, offline/stopped-WSL or incomplete targets,
/// and entries whose live path is offline, inaccessible, or contained in ANY
/// registered target with an incomplete scan or unverifiable protection
/// metadata (`AGY-W8-W2-3`, `CODEX-W8-W2-4`, `CODEX-W8-W2-5`).
fn project_actionable_target_entries(
    store: &SkillStore,
    allowed_target_ids: Option<&HashSet<String>>,
) -> Result<Vec<DiscoveredSkillRecord>, AppError> {
    let incomplete_targets = store.list_incomplete_scan_targets().map_err(AppError::db)?;
    let targets = store.list_deployment_targets().map_err(AppError::db)?;
    let mut containing_guard =
        ContainingTargetGuard::from_targets(store, &targets, &incomplete_targets);
    let enabled_targets: HashMap<String, DeploymentTargetRecord> = targets
        .into_iter()
        .filter(|t| t.enabled && !t.hidden)
        .filter(|t| !incomplete_targets.contains(&t.id))
        .filter(|t| allowed_target_ids.is_none_or(|allowed| allowed.contains(&t.id)))
        .map(|t| (t.id.clone(), t))
        .collect();
    let entries = store.list_target_entries(None).map_err(AppError::db)?;
    let managed_skills = store.get_all_skills().map_err(AppError::db)?;

    let mut root_reachable_cache: HashMap<String, bool> = HashMap::new();
    let mut projected: Vec<DiscoveredSkillRecord> = Vec::new();
    for entry in entries {
        if entry.user_disposition != UserDisposition::Inbox {
            continue;
        }
        if !matches!(
            entry.ownership_class,
            OwnershipClass::AgentAuthored
                | OwnershipClass::LibraryDiverged
                | OwnershipClass::LibraryMatch
        ) {
            continue;
        }
        let Some(target) = enabled_targets.get(&entry.target_id) else {
            continue;
        };

        let root_ok = *root_reachable_cache
            .entry(target.id.clone())
            .or_insert_with(|| {
                let effective_root = skill_identity::effective_target_skills_dir(store, target);
                dir_is_reachable_non_waking(&effective_root)
                    && target_sync::TargetProtectionGuard::load(Path::new(&effective_root)).is_ok()
            });
        if !root_ok
            || !dir_is_reachable_non_waking(&entry.found_path)
            || containing_guard.block_reason(&entry.found_path).is_some()
        {
            continue;
        }

        let already_seen = projected
            .iter()
            .any(|existing| paths_match_exact_or_physical(&existing.found_path, &entry.found_path));
        if already_seen {
            continue;
        }

        let name_guess = entry
            .frontmatter_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| Some(entry_leaf_name(&entry.relative_path).to_string()));
        let mut rec = DiscoveredSkillRecord {
            id: entry.id,
            tool: target.agent_key.clone(),
            found_path: entry.found_path,
            name_guess,
            fingerprint: entry.fingerprint,
            found_at: entry.first_seen_at,
            imported_skill_id: None,
        };
        rec.imported_skill_id = if entry.ownership_class == OwnershipClass::LibraryMatch {
            entry
                .matched_skill_id
                .or_else(|| match_imported_skill_id(&rec, &managed_skills))
        } else {
            match_imported_skill_id(&rec, &managed_skills)
        };
        projected.push(rec);
    }

    Ok(projected)
}

fn retire_imported_target_entries(store: &SkillStore, source_path: &str) {
    let Ok(entries) = store.list_target_entries(None) else {
        return;
    };
    for entry in entries {
        if entry.user_disposition != UserDisposition::Inbox {
            continue;
        }
        if paths_match_exact_or_physical(&entry.found_path, source_path) {
            let _ = store.delete_target_entry(&entry.id);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ScanResultDto {
    pub tools_scanned: usize,
    pub skills_found: usize,
    pub groups: Vec<scanner::DiscoveredGroup>,
}

/// Unified local skill scanner delegating to registered `deployment_targets`
/// + `target_entries` (`F6`, Owner Decision #4).
///
/// Seeds missing `global:<key>` targets for enabled, installed adapters on first
/// run, clears any leftover rows in the retired `discovered_skills` table and
/// never repopulates it, and returns only actionable unmanaged `Inbox` entries
/// from reachable, complete scans.
pub fn scan_local_skills_internal(store: &SkillStore) -> Result<ScanResultDto, AppError> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        store.clear_discovered().map_err(AppError::db)?;
        ensure_installed_global_scan_targets(store)?;

        let summaries = inbox::scan_all_deployment_targets_internal(store, false)?;
        let tools_scanned = summaries.iter().filter(|s| !s.skipped_offline).count();
        let complete_target_ids: HashSet<String> = summaries
            .iter()
            .filter(|s| !s.skipped_offline && s.complete)
            .map(|s| s.target_id.clone())
            .collect();
        let projected = skill_identity::with_physical_path_cache(|| {
            project_actionable_target_entries(store, Some(&complete_target_ids))
        })?;
        let skills_found = projected.len();
        let groups = scanner::group_discovered(&projected);

        Ok(ScanResultDto {
            tools_scanned,
            skills_found,
            groups,
        })
    })
}

#[tauri::command]
pub async fn scan_local_skills(
    store: State<'_, Arc<SkillStore>>,
) -> Result<ScanResultDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || scan_local_skills_internal(&store)).await?
}

#[tauri::command]
pub async fn import_existing_skill(
    source_path: String,
    name: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        sync_metadata::with_repo_lock("import existing skill", || {
            import_existing_skill_unlocked(&store, source_path, name)
        })
        .map_err(AppError::io)?;

        Ok(())
    })
    .await?
}

/// The body of [`import_existing_skill`]; the caller holds the repo lock.
pub(crate) fn import_existing_skill_unlocked(
    store: &SkillStore,
    source_path: String,
    name: Option<String>,
) -> anyhow::Result<()> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        import_existing_skill_unlocked_in_pass(store, source_path, name)
    })
}

fn import_existing_skill_unlocked_in_pass(
    store: &SkillStore,
    source_path: String,
    name: Option<String>,
) -> anyhow::Result<()> {
    skill_identity::ensure_path_not_offline(&source_path)?;
    match skill_identity::resolve_path_non_waking(Path::new(&source_path), true, false) {
        NonWakingPathStatus::Resolved { is_dir: true, .. } => {}
        NonWakingPathStatus::UnavailableOffline { reason } => anyhow::bail!("{reason}"),
        other => anyhow::bail!(
            "Import source '{}' is unavailable or not an accessible skill directory ({other:?})",
            source_path
        ),
    }

    // Fail closed if `source_path` resides inside any registered target whose
    // last scan was incomplete or whose protection metadata cannot be verified
    // non-waking (`CODEX-W8-W2-4`).
    let incomplete_targets = store.list_incomplete_scan_targets()?;
    let targets = store.list_deployment_targets()?;
    if let Some(reason) = source_blocked_by_any_containing_target(
        store,
        &targets,
        &incomplete_targets,
        &source_path,
    ) {
        anyhow::bail!("{reason}");
    }

    let path = PathBuf::from(&source_path);
    let resolved_name = installer::resolve_local_skill_name(&path, name.as_deref())?;

    let result = installer::install_from_local(&path, Some(&resolved_name))?;
    let created_folder = result.created_folder;

    if store
        .get_skill_by_central_path(&result.central_path.to_string_lossy())?
        .is_some()
    {
        retire_imported_target_entries(store, &source_path);
        return Ok(());
    }

    let now = chrono::Utc::now().timestamp_millis();
    let id = uuid::Uuid::new_v4().to_string();

    let record = SkillRecord {
        id: id.clone(),
        name: result.name,
        description: result.description,
        source_type: "import".to_string(),
        source_ref: Some(source_path.clone()),
        source_ref_resolved: None,
        source_subpath: None,
        source_branch: None,
        source_revision: None,
        remote_revision: None,
        central_path: result.central_path.to_string_lossy().to_string(),
        content_hash: Some(result.content_hash),
        enabled: true,
        created_at: now,
        updated_at: now,
        status: "ok".to_string(),
        update_status: "local_only".to_string(),
        last_checked_at: Some(now),
        last_check_error: None,
    };

    // Row and metadata file together, undone on failure (sm-69q.20).
    crate::core::skill_placement::register_new_skill_unlocked(
        &store,
        &record,
        created_folder,
    )?;

    retire_imported_target_entries(store, &source_path);
    sync_metadata::write_all_from_db_unlocked(&store)
}

#[tauri::command]
pub async fn import_all_discovered(store: State<'_, Arc<SkillStore>>) -> Result<(), AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        sync_metadata::with_repo_lock("import all discovered skills", || {
            import_all_discovered_unlocked(&store)
        })
        .map_err(AppError::io)?;

        Ok(())
    })
    .await?
}

/// The body of [`import_all_discovered`]; the caller holds the repo lock.
pub(crate) fn import_all_discovered_unlocked(store: &SkillStore) -> anyhow::Result<()> {
    crate::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        import_all_discovered_unlocked_in_pass(store)
    })
}

fn import_all_discovered_unlocked_in_pass(store: &SkillStore) -> anyhow::Result<()> {
    let mut combined = project_actionable_target_entries(store, None)
        .map_err(|err| anyhow::anyhow!("{err}"))?;

    // Unified `target_entries` is authoritative whenever `deployment_targets`
    // is populated. Only fall back to legacy `discovered_skills` rows when a
    // library has zero registered targets, and still guard every legacy path
    // with the non-waking resolver (`AGY-W8-W2-3`, `CODEX-W8-W2-4`).
    let all_targets = store.list_deployment_targets()?;
    let incomplete_targets = store.list_incomplete_scan_targets()?;
    let mut containing_guard =
        ContainingTargetGuard::from_targets(store, &all_targets, &incomplete_targets);
    if all_targets.is_empty() {
        for legacy in store.get_all_discovered()? {
            if !dir_is_reachable_non_waking(&legacy.found_path) {
                continue;
            }
            if !combined
                .iter()
                .any(|existing| paths_match_exact_or_physical(&existing.found_path, &legacy.found_path))
            {
                combined.push(legacy);
            }
        }
    }
    let groups = scanner::group_discovered(&combined);

    let mut changed = false;

    for group in groups {
        if group.imported {
            continue;
        }
        if let Some(first) = group.locations.first() {
            if !dir_is_reachable_non_waking(&first.found_path)
                || containing_guard.block_reason(&first.found_path).is_some()
            {
                continue;
            }
            let path = PathBuf::from(&first.found_path);

            if let Ok(result) = installer::install_from_local(&path, Some(&group.name)) {
                let created_folder = result.created_folder;
                if store
                    .get_skill_by_central_path(&result.central_path.to_string_lossy())?
                    .is_some()
                {
                    retire_imported_target_entries(store, &first.found_path);
                    continue;
                }

                let now = chrono::Utc::now().timestamp_millis();
                let id = uuid::Uuid::new_v4().to_string();
                let record = SkillRecord {
                    id: id.clone(),
                    name: result.name,
                    description: result.description,
                    source_type: "import".to_string(),
                    source_ref: Some(first.found_path.clone()),
                    source_ref_resolved: None,
                    source_subpath: None,
                    source_branch: None,
                    source_revision: None,
                    remote_revision: None,
                    central_path: result.central_path.to_string_lossy().to_string(),
                    content_hash: Some(result.content_hash),
                    enabled: true,
                    created_at: now,
                    updated_at: now,
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: Some(now),
                    last_check_error: None,
                };
                // Each skill gets its metadata file as it lands, not
                // only after the whole loop (sm-69q.20).
                crate::core::skill_placement::register_new_skill_unlocked(
                    &store,
                    &record,
                    created_folder,
                )?;
                retire_imported_target_entries(store, &first.found_path);
                changed = true;
            }
        }
    }

    if changed {
        sync_metadata::write_all_from_db_unlocked(&store)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::match_imported_skill_id;
    use crate::core::skill_store::{DiscoveredSkillRecord, SkillRecord};

    fn managed_skill(
        id: &str,
        name: &str,
        source_ref: Option<&str>,
        source_ref_resolved: Option<&str>,
        content_hash: Option<&str>,
    ) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            source_type: "import".to_string(),
            source_ref: source_ref.map(str::to_string),
            source_ref_resolved: source_ref_resolved.map(str::to_string),
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: format!("/central/{name}"),
            content_hash: content_hash.map(str::to_string),
            enabled: true,
            created_at: 0,
            updated_at: 0,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    fn discovered(path: &str, name: &str, fingerprint: Option<&str>) -> DiscoveredSkillRecord {
        DiscoveredSkillRecord {
            id: "discovered-1".to_string(),
            tool: "cursor".to_string(),
            found_path: path.to_string(),
            name_guess: Some(name.to_string()),
            fingerprint: fingerprint.map(str::to_string),
            found_at: 0,
            imported_skill_id: None,
        }
    }

    #[test]
    fn does_not_mark_same_name_as_imported_without_path_or_hash_match() {
        let rec = discovered("/tmp/local/foo", "same-name", None);
        let managed = vec![managed_skill(
            "skill-1",
            "same-name",
            Some("/tmp/other/foo"),
            None,
            None,
        )];

        assert_eq!(match_imported_skill_id(&rec, &managed), None);
    }

    #[test]
    fn marks_same_fingerprint_as_imported() {
        let rec = discovered("/tmp/local/foo", "same-name", Some("abc123"));
        let managed = vec![managed_skill(
            "skill-1",
            "different-name",
            Some("/tmp/other/foo"),
            None,
            Some("abc123"),
        )];

        assert_eq!(
            match_imported_skill_id(&rec, &managed),
            Some("skill-1".to_string())
        );
    }

    #[test]
    fn marks_same_source_path_as_imported() {
        let rec = discovered("/tmp/local/foo", "same-name", None);
        let managed = vec![managed_skill(
            "skill-1",
            "different-name",
            Some("/tmp/local/foo"),
            None,
            None,
        )];

        assert_eq!(
            match_imported_skill_id(&rec, &managed),
            Some("skill-1".to_string())
        );
    }

    #[test]
    fn unified_scan_local_skills_projects_actionable_entries_excludes_noise_and_clears_legacy_table()
    {
        use super::{import_existing_skill_unlocked, scan_local_skills_internal};
        use crate::commands::inbox::register_agent_instance_target_internal;
        use crate::core::central_repo;
        use crate::core::skill_store::SkillStore;
        use crate::core::target_registry::hermes_profiles;
        use std::fs;
        use std::path::Path;

        let scratch = central_repo::Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let write_skill = |dir: &Path, name: &str, body: &str| {
            fs::create_dir_all(dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {name} desc\n---\n{body}\n"),
            )
            .unwrap();
        };

        let root = scratch.path().join("hermes-unified-scan");
        // 1. Untouched .bundled_manifest skill -> VendorBundled / ExternalOwned (MUST be excluded).
        let bundled_dir = root.join("stock-bundled");
        write_skill(&bundled_dir, "stock-bundled", "# stock");
        let bundled_hash = hermes_profiles::hermes_dir_hash(&bundled_dir, "/", false).unwrap();
        fs::write(
            root.join(".bundled_manifest"),
            format!("\u{feff}stock-bundled:{bundled_hash}\n"),
        )
        .unwrap();

        // 2. Orca external link -> ThirdParty / ExternalOwned (MUST be excluded).
        let shared_orca = crate::core::target_registry::effective_home_dir()
            .unwrap()
            .join(".agents")
            .join("skills")
            .join("orca-cli");
        write_skill(&shared_orca, "orca-cli", "# orca");
        let orca_link = root.join("orca-cli");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&shared_orca, &orca_link).is_err() {
                junction::create(&shared_orca, &orca_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&shared_orca, &orca_link).unwrap();
        }

        // 3. Dangling link -> BrokenLink (MUST be excluded from local import scan).
        let gone = scratch.path().join("gone-scan-target");
        write_skill(&gone, "gone-scan", "# gone");
        let broken_link = root.join("broken-scan-link");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&gone, &broken_link).is_err() {
                junction::create(&gone, &broken_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&gone, &broken_link).unwrap();
        }
        fs::remove_dir_all(&gone).unwrap();

        // 4. Genuine AgentAuthored real skill dir -> MUST be returned!
        let authored_dir = root.join("my-authored-skill");
        write_skill(&authored_dir, "my-authored-skill", "# mine");

        register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:unified-scan",
            "Hermes (unified-scan)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // Seed a stale legacy discovered_skills row to prove scan_local_skills clears it and leaves 0 rows.
        store
            .insert_discovered(&discovered("/stale/openclaw/aws-skill", "aws-skill", None))
            .unwrap();
        assert_eq!(store.get_all_discovered().unwrap().len(), 1);

        let result = scan_local_skills_internal(&store).unwrap();
        assert_eq!(result.skills_found, 1);
        assert_eq!(result.groups.len(), 1);
        assert_eq!(result.groups[0].name, "my-authored-skill");
        assert!(!result.groups[0].imported);
        assert!(
            store.get_all_discovered().unwrap().is_empty(),
            "retired discovered_skills table must stay at 0 rows"
        );

        // Importing the projected item registers the skill and retires its Inbox target_entries row.
        let found_path = result.groups[0].locations[0].found_path.clone();
        import_existing_skill_unlocked(&store, found_path, None).unwrap();
        assert_eq!(store.get_all_skills().unwrap().len(), 1);
        let remaining_inbox: Vec<_> = store
            .list_target_entries(None)
            .unwrap()
            .into_iter()
            .filter(|e| e.relative_path == "my-authored-skill")
            .collect();
        assert!(remaining_inbox.is_empty());
    }

    #[test]
    fn w2_r1_first_run_scan_local_discovers_installed_enabled_global_adapter_and_excludes_disabled()
    {
        use super::scan_local_skills_internal;
        use crate::core::central_repo;
        use crate::core::skill_store::SkillStore;
        use crate::core::target_registry;
        use std::fs;

        let _scratch = central_repo::Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        assert!(
            store.list_deployment_targets().unwrap().is_empty(),
            "fresh library starts with 0 deployment_targets"
        );

        let home = target_registry::effective_home_dir().unwrap();
        let claude_skill = home.join(".claude").join("skills").join("my-skill");
        fs::create_dir_all(&claude_skill).unwrap();
        fs::write(
            claude_skill.join("SKILL.md"),
            "---\nname: my-skill\ndescription: first run personal skill\n---\n# body\n",
        )
        .unwrap();

        // Seed a skill in a disabled tool (`openclaw`) and mark it disabled in settings.
        let openclaw_skill = home.join(".openclaw").join("skills").join("disabled-skill");
        fs::create_dir_all(&openclaw_skill).unwrap();
        fs::write(
            openclaw_skill.join("SKILL.md"),
            "---\nname: disabled-skill\ndescription: excluded\n---\n# body\n",
        )
        .unwrap();
        store
            .set_setting("disabled_tools", r#"["openclaw"]"#)
            .unwrap();

        let result = scan_local_skills_internal(&store).unwrap();
        assert!(result.tools_scanned >= 1);
        assert_eq!(result.skills_found, 1);
        assert_eq!(result.groups.len(), 1);
        assert_eq!(result.groups[0].name, "my-skill");
        assert!(
            store.get_all_discovered().unwrap().is_empty(),
            "discovered_skills must remain at 0 rows"
        );
        assert!(
            store
                .get_deployment_target(target_registry::SHARED_USER_AGENTS_TARGET_ID)
                .unwrap()
                .is_none(),
            "opt-in shared:user_agents must not be auto-seeded"
        );
        assert!(
            store
                .get_deployment_target("global:openclaw")
                .unwrap()
                .is_none(),
            "disabled tools must not be seeded"
        );
        let entries = store.list_target_entries(Some("global:claude_code")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "my-skill");

        // Disabling global:claude_code must be preserved across future scans.
        let mut target = store
            .get_deployment_target("global:claude_code")
            .unwrap()
            .unwrap();
        target.enabled = false;
        store.upsert_deployment_target(&target).unwrap();

        let after_disable = scan_local_skills_internal(&store).unwrap();
        assert_eq!(after_disable.skills_found, 0);
        assert!(
            !store
                .get_deployment_target("global:claude_code")
                .unwrap()
                .unwrap()
                .enabled,
            "disabled toggle on global:claude_code must be preserved"
        );
    }

    #[test]
    fn w2_r1_scan_and_import_exclude_offline_and_incomplete_targets_without_waking() {
        use super::{
            import_all_discovered_unlocked, import_existing_skill_unlocked,
            scan_local_skills_internal,
        };
        use crate::commands::inbox::register_agent_instance_target_internal;
        use crate::core::central_repo;
        use crate::core::skill_identity::{FsAccessLogGuard, OfflineRootGuard};
        use crate::core::skill_store::SkillStore;
        use crate::core::target_registry;
        use std::fs;

        let scratch = central_repo::Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let offline_root = scratch.path().join("simulated-wsl-root");
        let offline_skill = offline_root.join("wsl-authored");
        fs::create_dir_all(&offline_skill).unwrap();
        fs::write(
            offline_skill.join("SKILL.md"),
            "---\nname: wsl-authored\ndescription: wsl skill\n---\n# wsl\n",
        )
        .unwrap();

        register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:offline-test",
            "Hermes (offline-test)",
            &offline_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // First scan while reachable populates target_entries.
        let online_scan = scan_local_skills_internal(&store).unwrap();
        assert_eq!(online_scan.skills_found, 1);

        // Also seed a second local target whose `.hub` links into `offline_root`
        // so its scan is incomplete (`complete == false`).
        let incomplete_root = scratch.path().join("incomplete-local-root");
        let incomplete_skill = incomplete_root.join("incomplete-authored");
        fs::create_dir_all(&incomplete_skill).unwrap();
        fs::write(
            incomplete_skill.join("SKILL.md"),
            "---\nname: incomplete-authored\ndescription: incomplete\n---\n# inc\n",
        )
        .unwrap();
        let hub_link = incomplete_root.join(".hub");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &hub_link).is_err() {
                junction::create(&offline_root, &hub_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&offline_root, &hub_link).unwrap();
        }
        register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:incomplete-test",
            "Hermes (incomplete-test)",
            &incomplete_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // Manually seed a stale discovered_skills row pointing at the offline root.
        store
            .insert_discovered(&discovered(
                &offline_skill.to_string_lossy(),
                "wsl-authored",
                None,
            ))
            .unwrap();

        // Now mark `offline_root` offline and record all OS syscalls.
        let _offline_guard = OfflineRootGuard::new(vec![offline_root.clone()]);
        let access_log = FsAccessLogGuard::start();

        let offline_scan = scan_local_skills_internal(&store).unwrap();
        assert_eq!(
            offline_scan.skills_found, 0,
            "both offline and incomplete targets must be excluded from scan projection"
        );

        // Re-seed stale discovered_skills row after scan cleared it, then run bulk import.
        store
            .insert_discovered(&discovered(
                &offline_skill.to_string_lossy(),
                "wsl-authored",
                None,
            ))
            .unwrap();
        import_all_discovered_unlocked(&store).unwrap();
        assert!(
            store
                .get_all_skills()
                .unwrap()
                .iter()
                .all(|s| s.name != "wsl-authored"),
            "offline skill must never be imported during bulk import"
        );

        let direct_err =
            import_existing_skill_unlocked(&store, offline_skill.to_string_lossy().to_string(), None)
                .unwrap_err();
        assert!(
            direct_err.to_string().to_lowercase().contains("offline"),
            "direct import must fail closed on offline root: {direct_err}"
        );

        let offline_str = offline_root.to_string_lossy();
        let touched_offline: Vec<_> = access_log
            .snapshot()
            .into_iter()
            .filter(|p| {
                let ps = p.to_string_lossy();
                target_registry::same_platform_path(&ps, &offline_str)
                    || target_registry::strip_lexical_prefix(&ps, &offline_str).is_some()
            })
            .collect();
        assert!(
            touched_offline.is_empty(),
            "zero OS syscalls may touch offline root: {touched_offline:?}"
        );
    }

    #[test]
    fn w2_r1_scan_projection_and_retirement_keep_eszett_and_ss_distinct() {
        use super::{import_existing_skill_unlocked, scan_local_skills_internal};
        use crate::commands::inbox::register_agent_instance_target_internal;
        use crate::core::central_repo;
        use crate::core::skill_store::SkillStore;
        use std::fs;

        let scratch = central_repo::Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let root = scratch.path().join("eszett-scan-root");
        let dir_eszett = root.join("Straße");
        let dir_ss = root.join("STRASSE");
        fs::create_dir_all(&dir_eszett).unwrap();
        fs::create_dir_all(&dir_ss).unwrap();
        fs::write(
            dir_eszett.join("SKILL.md"),
            "---\nname: Straße\ndescription: eszett\n---\n# eszett\n",
        )
        .unwrap();
        fs::write(
            dir_ss.join("SKILL.md"),
            "---\nname: STRASSE\ndescription: ss\n---\n# ss\n",
        )
        .unwrap();

        // Skip if host FS conflated the two spellings into one physical dir.
        if crate::core::skill_identity::same_physical_entry_non_waking(&dir_eszett, &dir_ss) {
            return;
        }

        register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:eszett-scan",
            "Hermes (eszett-scan)",
            &root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        let scanned = scan_local_skills_internal(&store).unwrap();
        assert_eq!(
            scanned.skills_found, 2,
            "distinct coexisting Straße and STRASSE must both appear in projection"
        );

        import_existing_skill_unlocked(&store, dir_eszett.to_string_lossy().to_string(), None)
            .unwrap();

        let remaining: Vec<String> = store
            .list_target_entries(None)
            .unwrap()
            .into_iter()
            .map(|e| e.relative_path)
            .collect();
        assert_eq!(
            remaining,
            vec!["STRASSE".to_string()],
            "importing Straße must retire only Straße and leave STRASSE intact"
        );
    }

    #[test]
    fn w2_r2_item_b_shared_agents_dir_never_seeds_uninstalled_cline_or_warp() {
        use super::*;
        use crate::core::central_repo;
        use std::fs;

        let scratch = central_repo::Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        let home = scratch.path().join("home");

        // Create `~/.agents/skills/shared-only/SKILL.md` with NO `~/.cline` and NO `~/.warp`.
        let shared_skill = home.join(".agents").join("skills").join("shared-only");
        fs::create_dir_all(&shared_skill).unwrap();
        fs::write(
            shared_skill.join("SKILL.md"),
            "---\nname: shared-only\ndescription: shared agents skill\n---\n# shared\n",
        )
        .unwrap();

        // Create installed Claude (`~/.claude` + `~/.claude/skills/claude-skill`).
        let claude_skill = home.join(".claude").join("skills").join("claude-skill");
        fs::create_dir_all(&claude_skill).unwrap();
        fs::write(
            claude_skill.join("SKILL.md"),
            "---\nname: claude-skill\ndescription: claude skill\n---\n# claude\n",
        )
        .unwrap();

        // Confirm precondition: `cline` and `warp` report NOT installed while `claude_code` IS installed.
        let adapters = tool_adapters::all_tool_adapters(&store);
        let cline = adapters.iter().find(|a| a.key == "cline").unwrap();
        let warp = adapters.iter().find(|a| a.key == "warp").unwrap();
        let claude = adapters.iter().find(|a| a.key == "claude_code").unwrap();
        assert!(!cline.is_installed(), "cline must not be installed");
        assert!(!warp.is_installed(), "warp must not be installed");
        assert!(claude.is_installed(), "claude_code must be installed");

        // Fresh store (`0` rows in `deployment_targets`).
        assert!(store.list_deployment_targets().unwrap().is_empty());

        let result = scan_local_skills_internal(&store).unwrap();
        let target_ids: Vec<String> = store
            .list_deployment_targets()
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();

        assert!(
            target_ids.contains(&"global:claude_code".to_string()),
            "installed global:claude_code must be seeded: {target_ids:?}"
        );
        assert!(
            !target_ids.contains(&"global:cline".to_string()),
            "uninstalled global:cline must NOT be seeded over ~/.agents/skills: {target_ids:?}"
        );
        assert!(
            !target_ids.contains(&"global:warp".to_string()),
            "uninstalled global:warp must NOT be seeded over ~/.agents/skills: {target_ids:?}"
        );
        assert!(
            !target_ids.contains(&target_registry::SHARED_USER_AGENTS_TARGET_ID.to_string()),
            "opt-in shared:user_agents must NOT be auto-seeded: {target_ids:?}"
        );

        let discovered_names: Vec<String> = result.groups.iter().map(|g| g.name.clone()).collect();
        assert_eq!(discovered_names, vec!["claude-skill".to_string()]);
    }

    #[test]
    fn w2_r2_item_c_incomplete_walk_target_excluded_from_bulk_and_direct_import() {
        use super::*;
        use crate::commands::scan::inbox::register_agent_instance_target_internal;
        use crate::core::central_repo;
        use crate::core::skill_identity::{FsAccessLogGuard, OfflineRootGuard};
        use std::fs;

        let scratch = central_repo::Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let t2_root = scratch.path().join("t2-hermes-skills");
        let authored_dir = t2_root.join("incomplete-authored");
        fs::create_dir_all(&authored_dir).unwrap();
        fs::write(
            authored_dir.join("SKILL.md"),
            "---\nname: incomplete-authored\ndescription: authored before hub broke\n---\n# body\n",
        )
        .unwrap();

        let target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:t2-incomplete",
            "Hermes (t2-incomplete)",
            &t2_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // 1. Healthy online scan persists `incomplete-authored` into `target_entries`.
        let first_scan = scan_local_skills_internal(&store).unwrap();
        assert_eq!(first_scan.skills_found, 1);
        assert!(!store
            .list_incomplete_scan_targets()
            .unwrap()
            .contains(&target.id));

        // 2. Replace `<T2>/.hub` with a symlink pointing into an offline root.
        let offline_root = scratch.path().join("offline-hub-root");
        fs::create_dir_all(&offline_root).unwrap();
        let hub_link = t2_root.join(".hub");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &hub_link).is_err() {
                junction::create(&offline_root, &hub_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&offline_root, &hub_link).unwrap();
        }

        let _offline = OfflineRootGuard::new(vec![offline_root.clone()]);
        let access_log = FsAccessLogGuard::start();

        // 3. Scan Local returns 0 skills and records T2 as incomplete.
        let second_scan = scan_local_skills_internal(&store).unwrap();
        assert_eq!(second_scan.skills_found, 0);
        assert!(store
            .list_incomplete_scan_targets()
            .unwrap()
            .contains(&target.id));

        // 4. Standalone bulk import MUST import 0 skills from the incomplete target.
        import_all_discovered_unlocked(&store).unwrap();
        assert!(
            store.get_all_skills().unwrap().is_empty(),
            "bulk import must NOT import stale rows from an incomplete-walk target"
        );

        // 5. Direct import of a path inside the incomplete target MUST fail closed.
        let direct_err = import_existing_skill_unlocked(
            &store,
            authored_dir.to_string_lossy().to_string(),
            None,
        )
        .unwrap_err();
        assert!(
            direct_err.to_string().contains("incomplete")
                || direct_err.to_string().contains("protection metadata"),
            "unexpected direct import error: {direct_err:#}"
        );
        assert!(store.get_all_skills().unwrap().is_empty());

        // 6. Zero OS accesses to `offline_root`!
        let offline_str = offline_root.to_string_lossy().to_ascii_lowercase();
        let bad_accesses: Vec<String> = access_log
            .snapshot()
            .into_iter()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|p| p.to_ascii_lowercase().starts_with(&offline_str))
            .collect();
        assert!(
            bad_accesses.is_empty(),
            "expected zero accesses to offline_root, got: {bad_accesses:?}"
        );
    }

    #[test]
    fn signoff_delta_overlapping_import_roots() {
        use super::*;
        use crate::commands::scan::inbox::register_agent_instance_target_internal;
        use crate::core::central_repo;
        use crate::core::skill_identity::{FsAccessLogGuard, OfflineRootGuard};
        use std::fs;

        let scratch = central_repo::Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let top_root = scratch.path().join("top");
        let team_root = top_root.join("team");
        let example_dir = team_root.join("example");
        fs::create_dir_all(&example_dir).unwrap();
        fs::write(
            example_dir.join("SKILL.md"),
            "---\nname: nested-example\ndescription: Nested overlapping target skill\n---\n# body\n",
        )
        .unwrap();

        let top_target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:top",
            "Hermes (top)",
            &top_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        let team_target = register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:team",
            "Hermes (team)",
            &team_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // 1. Both targets healthy: scan populates observations under both roots.
        let initial = scan_local_skills_internal(&store).unwrap();
        assert_eq!(initial.skills_found, 1);
        assert!(!store
            .list_incomplete_scan_targets()
            .unwrap()
            .contains(&top_target.id));
        assert!(!store
            .list_incomplete_scan_targets()
            .unwrap()
            .contains(&team_target.id));

        // 2. Corrupt inner `top/team/.hub/lock.json` (unreadable-as-JSON) and
        //    rescan only `top/team`: outer `top` still holds its observation,
        //    but ALL three import/projection entry points must fail closed!
        fs::create_dir_all(team_root.join(".hub")).unwrap();
        fs::write(team_root.join(".hub").join("lock.json"), "{ invalid json").unwrap();
        let _ = inbox::scan_deployment_target_internal(&store, &team_target.id).unwrap();

        assert!(
            project_actionable_target_entries(&store, None)
                .unwrap()
                .is_empty(),
            "outer target observation must not bypass inner corrupt protection metadata"
        );
        let after_corrupt_scan = scan_local_skills_internal(&store).unwrap();
        assert_eq!(after_corrupt_scan.skills_found, 0);

        let direct_err = import_existing_skill_unlocked(
            &store,
            example_dir.to_string_lossy().to_string(),
            None,
        )
        .unwrap_err();
        assert!(
            direct_err.to_string().contains("incomplete")
                || direct_err.to_string().contains("protection metadata"),
            "unexpected direct import error: {direct_err:#}"
        );

        import_all_discovered_unlocked(&store).unwrap();
        assert!(
            store.get_all_skills().unwrap().is_empty(),
            "standalone bulk import must NOT import skills inside an overlapping target with corrupt .hub/lock.json"
        );

        // 3. Also test inner target marked incomplete via an offline `.hub`
        //    symlink: rescanning `top/team` marks `team_target` incomplete and
        //    outer `top`'s observation still cannot smuggle `top/team/example`
        //    into projection, direct import, or standalone bulk import.
        fs::remove_dir_all(team_root.join(".hub")).unwrap();
        let offline_root = scratch.path().join("offline-nested-hub");
        fs::create_dir_all(&offline_root).unwrap();
        let hub_link = team_root.join(".hub");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &hub_link).is_err() {
                junction::create(&offline_root, &hub_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&offline_root, &hub_link).unwrap();
        }

        let _offline = OfflineRootGuard::new(vec![offline_root.clone()]);
        let access_log = FsAccessLogGuard::start();

        let team_rescan = inbox::scan_deployment_target_internal(&store, &team_target.id).unwrap();
        assert!(!team_rescan.complete);
        assert!(store
            .list_incomplete_scan_targets()
            .unwrap()
            .contains(&team_target.id));

        assert!(project_actionable_target_entries(&store, None)
            .unwrap()
            .is_empty());
        assert_eq!(scan_local_skills_internal(&store).unwrap().skills_found, 0);
        assert!(import_existing_skill_unlocked(
            &store,
            example_dir.to_string_lossy().to_string(),
            None,
        )
        .is_err());
        import_all_discovered_unlocked(&store).unwrap();
        assert!(store.get_all_skills().unwrap().is_empty());

        let offline_str = offline_root.to_string_lossy().to_ascii_lowercase();
        let bad_accesses: Vec<String> = access_log
            .snapshot()
            .into_iter()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|p| p.to_ascii_lowercase().starts_with(&offline_str))
            .collect();
        assert!(
            bad_accesses.is_empty(),
            "expected zero accesses to offline_root, got: {bad_accesses:?}"
        );
    }

    #[test]
    fn w3c_aliased_home_scan_excludes_offline_incomplete_and_avoids_duplicate_seed() {
        use super::{
            import_all_discovered_unlocked, import_existing_skill_unlocked,
            scan_local_skills_internal,
        };
        use crate::commands::inbox::register_agent_instance_target_internal;
        use crate::core::central_repo;
        use crate::core::skill_identity::{FsAccessLogGuard, OfflineRootGuard};
        use crate::core::skill_store::SkillStore;
        use crate::core::target_registry;
        use std::fs;

        let scratch = central_repo::Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        // Reproduce macOS `/var -> /private/var` and Windows CI 8.3 short paths
        // (`RUNNER~1 -> runneradmin`) deterministically with an `alias_home -> real_home`
        // directory junction/symlink.
        let real_home = scratch.path().join("real-home");
        let alias_home = scratch.path().join("alias-home");
        fs::create_dir_all(&real_home).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&real_home, &alias_home).is_err() {
                junction::create(&real_home, &alias_home).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_home, &alias_home).unwrap();
        }
        central_repo::set_test_home_dir_override(Some(alias_home.clone()));

        let alias_offline_root = alias_home.join("simulated-wsl-root");
        let real_offline_root = real_home.join("simulated-wsl-root");
        let offline_skill = alias_offline_root.join("wsl-authored");
        fs::create_dir_all(&offline_skill).unwrap();
        fs::write(
            offline_skill.join("SKILL.md"),
            "---\nname: wsl-authored\ndescription: wsl skill\n---\n# wsl\n",
        )
        .unwrap();

        // Registration canonicalizes `alias_offline_root` to `real_offline_root`.
        register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:alias-offline",
            "Hermes (alias-offline)",
            &alias_offline_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        let online_scan = scan_local_skills_internal(&store).unwrap();
        assert_eq!(online_scan.skills_found, 1);

        // Seed an incomplete target whose `.hub` links to the aliased offline root.
        let incomplete_root = alias_home.join("incomplete-local-root");
        let incomplete_skill = incomplete_root.join("incomplete-authored");
        fs::create_dir_all(&incomplete_skill).unwrap();
        fs::write(
            incomplete_skill.join("SKILL.md"),
            "---\nname: incomplete-authored\ndescription: incomplete\n---\n# inc\n",
        )
        .unwrap();
        let hub_link = incomplete_root.join(".hub");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&alias_offline_root, &hub_link).is_err() {
                junction::create(&alias_offline_root, &hub_link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&alias_offline_root, &hub_link).unwrap();
        }
        register_agent_instance_target_internal(
            &store,
            "hermes",
            "profile:alias-incomplete",
            "Hermes (alias-incomplete)",
            &incomplete_root.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();

        // Also register an existing Claude skills root via `real_home` so
        // `ensure_installed_global_scan_targets` under `alias_home` must not double-seed it.
        let real_claude_skills = real_home.join(".claude").join("skills");
        fs::create_dir_all(&real_claude_skills).unwrap();
        register_agent_instance_target_internal(
            &store,
            "claude_code",
            "profile:existing-claude",
            "Existing Claude",
            &real_claude_skills.to_string_lossy(),
            false,
            Some("copy".to_string()),
        )
        .unwrap();

        let _offline_guard = OfflineRootGuard::new(vec![alias_offline_root.clone()]);
        let access_log = FsAccessLogGuard::start();

        let offline_scan = scan_local_skills_internal(&store).unwrap();
        assert_eq!(
            offline_scan.skills_found, 0,
            "aliased offline and incomplete targets must both yield 0 skills"
        );
        assert!(
            store
                .get_deployment_target("global:claude_code")
                .unwrap()
                .is_none(),
            "ensure_installed_global_scan_targets must not double-seed a root already covered via real_home"
        );

        // ContainingTargetGuard must block direct import via BOTH alias and real paths.
        let real_incomplete_skill = real_home
            .join("incomplete-local-root")
            .join("incomplete-authored");
        assert!(
            import_existing_skill_unlocked(
                &store,
                incomplete_skill.to_string_lossy().to_string(),
                None
            )
            .is_err(),
            "direct import via alias path must be blocked by incomplete target"
        );
        assert!(
            import_existing_skill_unlocked(
                &store,
                real_incomplete_skill.to_string_lossy().to_string(),
                None
            )
            .is_err(),
            "direct import via canonical real path must be blocked by incomplete target"
        );

        import_all_discovered_unlocked(&store).unwrap();
        assert!(store.get_all_skills().unwrap().is_empty());

        let alias_off_str = alias_offline_root.to_string_lossy();
        let real_off_str = real_offline_root.to_string_lossy();
        let touched_offline: Vec<_> = access_log
            .snapshot()
            .into_iter()
            .filter(|p| {
                let ps = p.to_string_lossy();
                target_registry::same_platform_path(&ps, &alias_off_str)
                    || target_registry::strip_lexical_prefix(&ps, &alias_off_str).is_some()
                    || target_registry::same_platform_path(&ps, &real_off_str)
                    || target_registry::strip_lexical_prefix(&ps, &real_off_str).is_some()
            })
            .collect();
        assert!(
            touched_offline.is_empty(),
            "zero OS syscalls may touch offline root via alias or real path: {touched_offline:?}"
        );
    }

    #[test]
    fn scan_local_skills_internal_shares_single_wsl_probe_across_scan_and_projection() {
        use super::scan_local_skills_internal;
        use crate::commands::inbox::register_agent_instance_target_internal;
        use crate::core::central_repo;
        use crate::core::skill_store::SkillStore;
        use crate::core::target_registry::{hermes_profiles, DeploymentTargetRecord, TargetKind};
        use std::fs;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let scratch = central_repo::Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        let fake_home = scratch.path().join("fake-home");
        fs::create_dir_all(&fake_home).unwrap();
        central_repo::set_test_home_dir_override(Some(fake_home));

        let probe_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&probe_calls);
        let _runner = hermes_profiles::scoped_test_wsl_probe_runner(Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            hermes_profiles::WslRunningProbeResult::Confirmed(Vec::new())
        }));

        // Register a local target with multiple unmanaged skills PLUS two unrelated
        // stopped WSL targets so projection's `ContainingTargetGuard` checks every
        // local entry against every WSL target.
        let local_root = scratch.path().join("local-scan-root");
        for idx in 0..4 {
            let dir = local_root.join(format!("unmanaged-{idx}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: unmanaged-{idx}\n---\n# body\n"),
            )
            .unwrap();
        }
        register_agent_instance_target_internal(
            &store,
            "codex",
            "profile:scan-local",
            "Scan Local",
            &local_root.to_string_lossy(),
            false,
            Some("copy".to_string()),
        )
        .unwrap();
        for distro in ["freehand", "ubuntu"] {
            store
                .upsert_deployment_target(&DeploymentTargetRecord {
                    id: format!("instance:hermes:wsl:{distro}"),
                    kind: TargetKind::AgentInstance,
                    agent_key: "hermes".to_string(),
                    instance_key: Some(format!("wsl:{distro}")),
                    project_id: None,
                    display_name: format!("Hermes (WSL {distro})"),
                    skills_dir: format!(r"\\wsl.localhost\{distro}\home\u\.hermes\skills"),
                    disabled_dir: None,
                    recursive_scan: true,
                    sync_mode_override: Some("copy".to_string()),
                    auto_link_identical: false,
                    discovery_source: "wsl_manual".to_string(),
                    enabled: true,
                    hidden: false,
                    created_at: 1,
                    updated_at: 1,
                })
                .unwrap();
        }

        probe_calls.store(0, Ordering::SeqCst);
        let first = scan_local_skills_internal(&store).unwrap();
        assert_eq!(first.skills_found, 4);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "scan_local_skills_internal must invoke WSL probe at most once across scan + projection"
        );

        let second = scan_local_skills_internal(&store).unwrap();
        assert_eq!(second.skills_found, 4);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            2,
            "back-to-back scan_local_skills_internal must start a fresh probe pass"
        );
    }
}
