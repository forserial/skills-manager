use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::State;

use crate::core::{
    error::AppError,
    installer, scanner, skill_identity,
    skill_store::{DiscoveredSkillRecord, SkillRecord, SkillStore},
    sync_metadata,
    target_registry::{self, DeploymentTargetRecord, OwnershipClass, UserDisposition},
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

/// Project actionable unmanaged `target_entries` into `DiscoveredSkillRecord`
/// rows without writing to the retired `discovered_skills` table (`F6`).
fn project_actionable_target_entries(
    store: &SkillStore,
) -> Result<Vec<DiscoveredSkillRecord>, AppError> {
    let targets = store.list_deployment_targets().map_err(AppError::db)?;
    let enabled_targets: HashMap<String, DeploymentTargetRecord> = targets
        .into_iter()
        .filter(|t| t.enabled && !t.hidden)
        .map(|t| (t.id.clone(), t))
        .collect();
    let entries = store.list_target_entries(None).map_err(AppError::db)?;
    let managed_skills = store.get_all_skills().map_err(AppError::db)?;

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

        let already_seen = projected.iter().any(|existing| {
            target_registry::same_platform_path(&existing.found_path, &entry.found_path)
                || skill_identity::same_physical_entry_non_waking(
                    Path::new(&existing.found_path),
                    Path::new(&entry.found_path),
                )
        });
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
    let source = Path::new(source_path);
    for entry in entries {
        if entry.user_disposition != UserDisposition::Inbox {
            continue;
        }
        if target_registry::same_platform_path(&entry.found_path, source_path)
            || skill_identity::same_physical_entry_non_waking(Path::new(&entry.found_path), source)
        {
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
/// Clears any leftover rows in the retired `discovered_skills` table and never
/// repopulates it, returning only actionable unmanaged `Inbox` entries
/// (`AgentAuthored`, `LibraryDiverged`, `LibraryMatch`) while excluding
/// `.bundled_manifest` vendor skills, `ExternalOwned` stubs, and `BrokenLink`s.
pub fn scan_local_skills_internal(store: &SkillStore) -> Result<ScanResultDto, AppError> {
    store.clear_discovered().map_err(AppError::db)?;

    let summaries = inbox::scan_all_deployment_targets_internal(store, false)?;
    let tools_scanned = summaries.iter().filter(|s| !s.skipped_offline).count();
    let projected = project_actionable_target_entries(store)?;
    let skills_found = projected.len();
    let groups = scanner::group_discovered(&projected);

    Ok(ScanResultDto {
        tools_scanned,
        skills_found,
        groups,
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
    let mut combined = store.get_all_discovered()?;
    if let Ok(projected) = project_actionable_target_entries(store) {
        for item in projected {
            if !combined
                .iter()
                .any(|existing| target_registry::same_platform_path(&existing.found_path, &item.found_path))
            {
                combined.push(item);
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
}
