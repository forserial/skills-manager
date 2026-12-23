//! Tauri IPC command wrappers for unified multi-instance target deployment,
//! shared `~/.agents/skills` registration, non-waking running-WSL discovery,
//! and library/target skill identity auditing (Stage 2 Track 1 · `W2-B`/`W2-C`).

use std::path::Path;
use std::sync::Arc;
use tauri::State;

use crate::core::error::AppError;
use crate::core::skill_identity::{
    self, IdentityCollisionWarningDto, LibraryIdentityReportDto, NonWakingPathStatus,
};
use crate::core::skill_store::SkillStore;
use crate::core::target_deploy::{
    self, BatchTargetDeployOutcome, TargetDeployDescriptorDto, TargetDeployOptions,
    TargetDeployOutcome, TargetUndeployOptions, TargetUndeployOutcome,
};
use crate::core::target_registry::{
    self, hermes_profiles, DeploymentRecord, DeploymentTargetRecord,
};
use crate::core::wsl_discovery::{self, WslDiscoveryOptions, WslDiscoveryReportDto};
use crate::core::file_watcher;

/// Mute file-watcher self-write echoes for `target_id`'s effective root on live
/// mutations without touching disk or waking stopped WSL distributions.
fn mute_target_root_if_live(store: &SkillStore, target_id: &str, dry_run: bool) {
    if dry_run {
        return;
    }
    let effective_dir = match store.get_deployment_target(target_id) {
        Ok(Some(target)) => skill_identity::effective_target_skills_dir(store, &target),
        Ok(None) if target_id == target_registry::SHARED_USER_AGENTS_TARGET_ID => {
            match target_registry::preview_shared_user_agents_target() {
                Ok(preview) => preview.skills_dir,
                Err(_) => return,
            }
        }
        _ => return,
    };
    if effective_dir.trim().is_empty()
        || skill_identity::is_offline_or_stopped_wsl_path(&effective_dir).is_some()
    {
        return;
    }
    let root = Path::new(&effective_dir);
    if matches!(
        skill_identity::resolve_path_non_waking(root, true, true),
        NonWakingPathStatus::Resolved { is_dir: true, .. }
            | NonWakingPathStatus::MissingTail { .. }
    ) {
        file_watcher::mute_self_writes(root);
    }
}

pub fn deploy_skill_to_target_internal(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    opts: TargetDeployOptions,
) -> Result<TargetDeployOutcome, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            mute_target_root_if_live(store, target_id, opts.dry_run);
            target_deploy::deploy_skill_to_target(store, skill_id, target_id, opts)
        })
    })
}

pub fn undeploy_skill_from_target_internal(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    opts: TargetUndeployOptions,
) -> Result<TargetUndeployOutcome, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            mute_target_root_if_live(store, target_id, opts.dry_run);
            target_deploy::undeploy_skill_from_target(store, skill_id, target_id, opts)
        })
    })
}

pub fn batch_deploy_to_target_internal(
    store: &SkillStore,
    skill_ids: &[String],
    target_id: &str,
    opts: TargetDeployOptions,
) -> Result<BatchTargetDeployOutcome, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            mute_target_root_if_live(store, target_id, opts.dry_run);
            target_deploy::batch_deploy_to_target(store, skill_ids, target_id, opts)
        })
    })
}

pub fn ensure_shared_user_agents_target_internal(
    store: &SkillStore,
) -> Result<DeploymentTargetRecord, AppError> {
    target_registry::ensure_shared_user_agents_target(store)
        .map_err(|err| AppError::io(format!("{err:#}")))
}

pub fn discover_wsl_targets_internal(
    store: &SkillStore,
    dry_run: bool,
) -> Result<WslDiscoveryReportDto, AppError> {
    wsl_discovery::discover_running_wsl_targets(store, WslDiscoveryOptions { dry_run })
}

pub fn audit_library_skill_identity_internal(
    store: &SkillStore,
) -> Result<LibraryIdentityReportDto, AppError> {
    skill_identity::audit_library_identity(store)
}

pub fn check_target_deploy_identity_internal(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    dest_rel_path: Option<&str>,
) -> Result<Vec<IdentityCollisionWarningDto>, AppError> {
    let resolved_rel = match dest_rel_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(rel) => rel.to_string(),
        None => {
            let skill = store
                .get_skill_by_id(skill_id)
                .map_err(AppError::db)?
                .ok_or_else(|| AppError::not_found(format!("Skill not found: {skill_id}")))?;
            skill_identity::folder_slug_from_path(&skill.central_path, &skill.name)
        }
    };
    skill_identity::check_target_deploy_collisions(store, skill_id, target_id, &resolved_rel)
}

pub fn forget_deployment_db_only_internal(
    store: &SkillStore,
    deployment_id: &str,
    mark_external_owned: bool,
    require_missing_on_disk: bool,
) -> Result<Option<DeploymentRecord>, AppError> {
    crate::core::target_sync::forget_deployment_locked_checked(
        store,
        deployment_id,
        mark_external_owned,
        require_missing_on_disk,
    )
}

pub fn relink_tracked_deployment_internal(
    store: &SkillStore,
    deployment_id: &str,
    expected_link_target: Option<&str>,
    expect_broken_link: Option<bool>,
) -> Result<TargetDeployOutcome, AppError> {
    hermes_profiles::with_wsl_probe_pass(|| {
        skill_identity::with_physical_path_cache(|| {
            if let Ok(Some(dep)) = store.get_deployment(deployment_id) {
                mute_target_root_if_live(store, &dep.target_id, false);
            }
            target_deploy::relink_tracked_deployment(
                store,
                deployment_id,
                expected_link_target,
                expect_broken_link,
            )
        })
    })
}

pub fn list_target_deploy_descriptors_internal(
    store: &SkillStore,
) -> Result<Vec<TargetDeployDescriptorDto>, AppError> {
    target_deploy::list_target_deploy_descriptors(store)
}

// ── Tauri command entry points ──

#[tauri::command]
pub async fn deploy_skill_to_target(
    skill_id: String,
    target_id: String,
    mode_override: Option<String>,
    category_rel_dir: Option<String>,
    force_overwrite_diverged: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetDeployOutcome, AppError> {
    let store = store.inner().clone();
    let opts = TargetDeployOptions {
        category_rel_dir,
        mode_override,
        dry_run: dry_run.unwrap_or(false),
        force_overwrite_diverged: force_overwrite_diverged.unwrap_or(false),
    };
    tauri::async_runtime::spawn_blocking(move || {
        deploy_skill_to_target_internal(&store, &skill_id, &target_id, opts)
    })
    .await?
}

#[tauri::command]
pub async fn undeploy_skill_from_target(
    skill_id: String,
    target_id: String,
    discard_unpushed_copy_edits: Option<bool>,
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetUndeployOutcome, AppError> {
    let store = store.inner().clone();
    let opts = TargetUndeployOptions {
        dry_run: dry_run.unwrap_or(false),
        allow_discard_unpushed_copy_edits: discard_unpushed_copy_edits.unwrap_or(false),
    };
    tauri::async_runtime::spawn_blocking(move || {
        undeploy_skill_from_target_internal(&store, &skill_id, &target_id, opts)
    })
    .await?
}

#[tauri::command]
pub async fn batch_deploy_to_target(
    skill_ids: Vec<String>,
    target_id: String,
    opts: Option<TargetDeployOptions>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<BatchTargetDeployOutcome, AppError> {
    let store = store.inner().clone();
    let opts = opts.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        batch_deploy_to_target_internal(&store, &skill_ids, &target_id, opts)
    })
    .await?
}

#[tauri::command]
pub async fn ensure_shared_user_agents_target(
    store: State<'_, Arc<SkillStore>>,
) -> Result<DeploymentTargetRecord, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || ensure_shared_user_agents_target_internal(&store))
        .await?
}

#[tauri::command]
pub async fn discover_wsl_targets(
    dry_run: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<WslDiscoveryReportDto, AppError> {
    let store = store.inner().clone();
    let dry_run = dry_run.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || discover_wsl_targets_internal(&store, dry_run))
        .await?
}

#[tauri::command]
pub async fn audit_library_skill_identity(
    store: State<'_, Arc<SkillStore>>,
) -> Result<LibraryIdentityReportDto, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || audit_library_skill_identity_internal(&store))
        .await?
}

#[tauri::command]
pub async fn check_target_deploy_identity(
    skill_id: String,
    target_id: String,
    dest_rel_path: Option<String>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<IdentityCollisionWarningDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        check_target_deploy_identity_internal(&store, &skill_id, &target_id, dest_rel_path.as_deref())
    })
    .await?
}

#[tauri::command]
pub async fn forget_deployment_db_only(
    deployment_id: String,
    mark_external_owned: Option<bool>,
    require_missing_on_disk: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Option<DeploymentRecord>, AppError> {
    let store = store.inner().clone();
    let mark_external_owned = mark_external_owned.unwrap_or(true);
    let require_missing_on_disk = require_missing_on_disk.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        forget_deployment_db_only_internal(
            &store,
            &deployment_id,
            mark_external_owned,
            require_missing_on_disk,
        )
    })
    .await?
}

#[tauri::command]
pub async fn relink_tracked_deployment(
    deployment_id: String,
    expected_link_target: Option<String>,
    expect_broken_link: Option<bool>,
    store: State<'_, Arc<SkillStore>>,
) -> Result<TargetDeployOutcome, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        relink_tracked_deployment_internal(
            &store,
            &deployment_id,
            expected_link_target.as_deref(),
            expect_broken_link,
        )
    })
    .await?
}

#[tauri::command]
pub async fn list_target_deploy_descriptors(
    store: State<'_, Arc<SkillStore>>,
) -> Result<Vec<TargetDeployDescriptorDto>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || list_target_deploy_descriptors_internal(&store))
        .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::central_repo;
    use crate::core::content_hash;
    use crate::core::skill_store::SkillRecord;
    use crate::core::target_registry::{TargetKind, SHARED_USER_AGENTS_TARGET_ID};
    use std::fs;

    fn seed_skill(store: &SkillStore, slug: &str, frontmatter_name: &str) -> SkillRecord {
        let dir = central_repo::skills_dir().join(slug);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {frontmatter_name}\ndescription: {slug} desc\n---\n# {slug}\n"),
        )
        .unwrap();
        let hash = content_hash::hash_directory(&dir).unwrap();
        let rec = SkillRecord {
            id: format!("skill-{slug}"),
            name: frontmatter_name.to_string(),
            description: Some(format!("{slug} desc")),
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: dir.to_string_lossy().to_string(),
            content_hash: Some(hash),
            enabled: true,
            created_at: 100,
            updated_at: 100,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        store.insert_skill(&rec).unwrap();
        rec
    }

    #[test]
    fn wrappers_deploy_undeploy_shared_target_identity_and_wsl_discovery() {
        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let skill_a = seed_skill(&store, "handoff", "handoff");
        let skill_b = seed_skill(&store, "handoff-2", "handoff");

        // 1. ensure_shared_user_agents_target_internal registers shared:user_agents idempotently.
        let shared = ensure_shared_user_agents_target_internal(&store).unwrap();
        assert_eq!(shared.id, SHARED_USER_AGENTS_TARGET_ID);
        assert_eq!(shared.kind, TargetKind::SharedDir);
        let shared_again = ensure_shared_user_agents_target_internal(&store).unwrap();
        assert_eq!(shared_again.id, shared.id);

        // 2. deploy_skill_to_target_internal dry_run -> live -> undeploy.
        let dry = deploy_skill_to_target_internal(
            &store,
            &skill_a.id,
            &shared.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(dry.ok && dry.dry_run && dry.changed);
        assert!(store.list_deployments_for_target(&shared.id).unwrap().is_empty());

        let live = deploy_skill_to_target_internal(
            &store,
            &skill_a.id,
            &shared.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(live.ok && !live.dry_run && live.changed);
        assert_eq!(store.list_deployments_for_target(&shared.id).unwrap().len(), 1);

        // 3. check_target_deploy_identity_internal flags same-frontmatter-name collision for handoff-2.
        let warnings =
            check_target_deploy_identity_internal(&store, &skill_b.id, &shared.id, None).unwrap();
        assert!(
            warnings.iter().any(|w| w.frontmatter_name == "handoff"),
            "expected handoff collision warning, got {warnings:?}"
        );

        // 4. audit_library_skill_identity_internal reports handoff / handoff-2 collision & slug mismatch.
        let audit = audit_library_skill_identity_internal(&store).unwrap();
        assert_eq!(audit.duplicate_frontmatter_groups.len(), 1);
        assert_eq!(audit.duplicate_frontmatter_groups[0].frontmatter_name, "handoff");
        assert_eq!(audit.slug_name_mismatches.len(), 1);
        assert_eq!(audit.slug_name_mismatches[0].folder_slug, "handoff-2");

        // 5. batch_deploy_to_target_internal (dry_run) handles multiple skills cleanly.
        let batch = batch_deploy_to_target_internal(
            &store,
            &[skill_a.id.clone(), skill_b.id.clone()],
            &shared.id,
            TargetDeployOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(batch.ok && batch.dry_run);
        assert_eq!(batch.deployed.len(), 2);

        // 6. undeploy_skill_from_target_internal removes live deployment cleanly.
        let undeploy = undeploy_skill_from_target_internal(
            &store,
            &skill_a.id,
            &shared.id,
            TargetUndeployOptions::default(),
        )
        .unwrap();
        assert!(undeploy.ok && undeploy.removed_db_record);
        assert!(store.list_deployments_for_target(&shared.id).unwrap().is_empty());

        // 7. WSL discovery wrapper with injected synthetic provider discovers running distro roots.
        let wsl_sim = scratch.path().join("wsl-wrapper-sim");
        fs::create_dir_all(wsl_sim.join("openclaw/home/dev/.hermes/skills")).unwrap();
        let wsl_report = wsl_discovery::discover_wsl_targets_with_provider(
            &store,
            &["openclaw".to_string()],
            |d| wsl_sim.join(d),
            WslDiscoveryOptions { dry_run: true },
        )
        .unwrap();
        assert_eq!(wsl_report.running_distros, vec!["openclaw"]);
        assert_eq!(wsl_report.discovered.len(), 1);
        assert_eq!(wsl_report.discovered[0].status, "would_create");

        // Also exercise discover_wsl_targets_internal with empty test hook so no real wsl.exe runs.
        crate::core::target_registry::hermes_profiles::set_test_running_wsl_distros(Some(vec![]));
        let hook_report = discover_wsl_targets_internal(&store, true).unwrap();
        crate::core::target_registry::hermes_profiles::set_test_running_wsl_distros(None);
        assert!(hook_report.dry_run);
        assert!(hook_report.discovered.is_empty());
    }

    #[test]
    fn forget_deployment_db_only_wrapper_clears_db_syncs_legacy_and_keeps_disk() {
        use crate::core::skill_store::SkillTargetRecord;
        use crate::core::target_registry::{
            global_target_id, OwnershipClass, UserDisposition,
        };

        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let skill = seed_skill(&store, "orca-cli", "orca-cli");
        let claude_root = scratch.path().join(".claude").join("skills");
        let deployed_dir = claude_root.join("orca-cli");
        fs::create_dir_all(&deployed_dir).unwrap();
        fs::write(
            deployed_dir.join("SKILL.md"),
            "---\nname: orca-cli\ndescription: external copy\n---\n# external-owner\n",
        )
        .unwrap();

        let global_id = global_target_id("claude_code");
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: global_id.clone(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 100,
                updated_at: 100,
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "legacy-orca-cli".to_string(),
                skill_id: skill.id.clone(),
                tool: "claude_code".to_string(),
                target_path: deployed_dir.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "foreign_replaced".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: skill.content_hash.clone(),
            })
            .unwrap();

        let deps = store.list_deployments_for_skill(&skill.id).unwrap();
        assert_eq!(deps.len(), 1);
        let dep_id = deps[0].id.clone();

        let removed = forget_deployment_db_only_internal(&store, &dep_id, true, false)
            .unwrap()
            .expect("deployment should be forgotten");
        assert_eq!(removed.id, dep_id);

        // SQLite deployments + legacy skill_targets are cleared.
        assert!(store.list_deployments_for_skill(&skill.id).unwrap().is_empty());
        assert!(store.get_targets_for_skill(&skill.id).unwrap().is_empty());

        // Disk content is completely untouched.
        assert!(deployed_dir.join("SKILL.md").is_file());
        assert!(fs::read_to_string(deployed_dir.join("SKILL.md"))
            .unwrap()
            .contains("# external-owner"));

        // External ownership is recorded in target_entries.
        let entries = store.list_target_entries(Some(&global_id)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "orca-cli");
        assert_eq!(entries[0].ownership_class, OwnershipClass::ThirdParty);
        assert_eq!(entries[0].user_disposition, UserDisposition::ExternalOwned);

        // Idempotent second call returns Ok(None).
        assert!(forget_deployment_db_only_internal(&store, &dep_id, true, false)
            .unwrap()
            .is_none());

        // When mark_external_owned is false, no target_entry is written for a fresh deployment.
        let skill_b = seed_skill(&store, "no-mark", "no-mark");
        let shared = ensure_shared_user_agents_target_internal(&store).unwrap();
        let dep_b = deploy_skill_to_target_internal(
            &store,
            &skill_b.id,
            &shared.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let dep_b_id = dep_b.deployment_id.expect("deployment id");
        let dep_b_path = std::path::PathBuf::from(&dep_b.target_path);

        let removed_b = forget_deployment_db_only_internal(&store, &dep_b_id, false, false)
            .unwrap()
            .expect("second deployment should be forgotten");
        assert_eq!(removed_b.id, dep_b_id);
        assert!(store.list_deployments_for_skill(&skill_b.id).unwrap().is_empty());
        assert!(store.list_target_entries(Some(&shared.id)).unwrap().is_empty());
        assert!(
            dep_b_path.symlink_metadata().is_ok(),
            "forget_deployment_db_only must leave deployed entry untouched on disk"
        );
    }

    fn make_dir_link_for_test(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(target, link).is_err() {
                junction::create(target, link).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
    }

    #[test]
    fn w3_r1_forget_deployment_require_missing_refuses_restored_and_preserves_sibling_and_no_external_mark() {
        use crate::core::error::ErrorKind;
        use crate::core::skill_identity::OfflineRootGuard;
        use crate::core::skill_store::SkillTargetRecord;
        use crate::core::target_registry::{global_target_id, DeploymentTargetRecord, TargetKind};

        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let skill = seed_skill(&store, "guarded-forget", "guarded-forget");
        let claude_dir = scratch.path().join("claude-skills");
        fs::create_dir_all(&claude_dir).unwrap();
        let global_id = global_target_id("claude_code");
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: global_id.clone(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: claude_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // Seed two placements for the same (skill_id, target_id):
        // - `dep-restored` currently restored on disk (must REFUSE when require_missing_on_disk=true)
        // - `dep-stale` genuinely absent on disk (must succeed and PRESERVE `skill_targets` because `dep-restored` survives!)
        let live_slot = claude_dir.join("guarded-forget");
        make_dir_link_for_test(Path::new(&skill.central_path), &live_slot);
        let stale_slot = claude_dir.join("guarded-forget-old");

        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-restored".to_string(),
                skill_id: skill.id.clone(),
                target_id: global_id.clone(),
                relative_path: "guarded-forget".to_string(),
                target_path: live_slot.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(200),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-stale".to_string(),
                skill_id: skill.id.clone(),
                target_id: global_id.clone(),
                relative_path: "guarded-forget-old".to_string(),
                target_path: stale_slot.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "missing".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: "dep-stale".to_string(),
                skill_id: skill.id.clone(),
                tool: "claude_code".to_string(),
                target_path: stale_slot.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "missing".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: skill.content_hash.clone(),
            })
            .unwrap();

        // 1. Restored slot MUST fail closed with TargetConflict without mutating DB or disk.
        let err = forget_deployment_db_only_internal(&store, "dep-restored", false, true)
            .expect_err("restored deployment must be refused when require_missing_on_disk=true");
        assert_eq!(err.kind, ErrorKind::TargetConflict);
        assert!(err.message.contains("no longer missing on disk"));
        assert!(store.get_deployment("dep-restored").unwrap().is_some());
        assert!(live_slot.symlink_metadata().is_ok());

        // 2. Offline target MUST fail closed without mutating DB.
        {
            let _offline = OfflineRootGuard::new(vec![claude_dir.clone()]);
            let offline_err = forget_deployment_db_only_internal(&store, "dep-stale", false, true)
                .expect_err("offline target must refuse require_missing_on_disk");
            assert_eq!(offline_err.kind, ErrorKind::TargetConflict);
            assert!(store.get_deployment("dep-stale").unwrap().is_some());
        }

        // 3. Truly missing slot succeeds with mark_external_owned=false, creates NO target_entries row,
        //    and preserves legacy `skill_targets` because sibling `dep-restored` survives!
        let removed = forget_deployment_db_only_internal(&store, "dep-stale", false, true)
            .unwrap()
            .expect("stale deployment should be forgotten");
        assert_eq!(removed.id, "dep-stale");
        assert!(store.get_deployment("dep-stale").unwrap().is_none());
        assert!(store.get_deployment("dep-restored").unwrap().is_some());
        assert!(
            store.list_target_entries(Some(&global_id)).unwrap().is_empty(),
            "mark_external_owned=false must not create external_owned row on absent slot"
        );
        let legacy = store.get_targets_for_skill(&skill.id).unwrap();
        assert_eq!(
            legacy.len(),
            1,
            "surviving sibling deployment must keep legacy skill_targets row"
        );
        assert_eq!(legacy[0].id, "dep-restored");
        assert!(live_slot.symlink_metadata().is_ok());
    }

    #[test]
    fn w3_r1_relink_tracked_deployment_repairs_foreign_and_broken_links_preserves_foreign_dir_and_enforces_witness() {
        use crate::core::error::ErrorKind;
        use crate::core::target_registry::{DeploymentTargetRecord, TargetKind};

        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let skill = seed_skill(&store, "orca-cli", "orca-cli");
        let target_dir = scratch.path().join("claude-relink");
        fs::create_dir_all(&target_dir).unwrap();
        let target_id = "global:claude_code".to_string();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: target_id.clone(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: target_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        // 1. Foreign link pointing to an external Orca directory.
        let foreign_dir = scratch.path().join("orca-foreign-dir");
        fs::create_dir_all(&foreign_dir).unwrap();
        fs::write(foreign_dir.join("SKILL.md"), "---\nname: orca-cli\n---\n# Orca\n").unwrap();
        fs::write(foreign_dir.join("keep.txt"), "foreign-data-must-survive").unwrap();
        let slot = target_dir.join("orca-cli");
        make_dir_link_for_test(&foreign_dir, &slot);

        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-orca-relink".to_string(),
                skill_id: skill.id.clone(),
                target_id: target_id.clone(),
                relative_path: "orca-cli".to_string(),
                target_path: slot.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "foreign_replaced".to_string(),
                synced_at: Some(50),
                last_error: Some("replaced by foreign link".to_string()),
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        // Stale witness must fail closed.
        let witness_err = relink_tracked_deployment_internal(
            &store,
            "dep-orca-relink",
            Some("/some/other/link/target"),
            Some(false),
        )
        .expect_err("changed witness must refuse re-link");
        assert_eq!(witness_err.kind, ErrorKind::TargetConflict);

        // Matching witness succeeds, restores link to central library, sets status='ok',
        // AND preserves 100% of `foreign_dir` on disk!
        let foreign_str = foreign_dir.to_string_lossy().to_string();
        let outcome = relink_tracked_deployment_internal(
            &store,
            "dep-orca-relink",
            Some(&foreign_str),
            Some(false),
        )
        .expect("relink with matching witness should succeed");
        assert!(outcome.ok && outcome.changed);
        assert_eq!(outcome.deployment_id.as_deref(), Some("dep-orca-relink"));
        assert_eq!(
            store.get_deployment("dep-orca-relink").unwrap().unwrap().status,
            "ok"
        );
        assert_eq!(
            fs::read_to_string(foreign_dir.join("keep.txt")).unwrap(),
            "foreign-data-must-survive",
            "re-linking must NEVER delete or mutate the foreign destination directory"
        );
        assert!(
            crate::core::skill_identity::same_physical_entry_non_waking(
                &fs::canonicalize(&slot).unwrap(),
                Path::new(&skill.central_path),
            ),
            "re-linked slot must now resolve to central library skill"
        );

        // 2. Tracked broken link: expect_broken_link=true succeeds after destination is removed.
        let gone_dir = scratch.path().join("gone-target-dir");
        fs::create_dir_all(&gone_dir).unwrap();
        let broken_skill = seed_skill(&store, "broken-tracked", "broken-tracked");
        let broken_slot = target_dir.join("broken-tracked");
        make_dir_link_for_test(&gone_dir, &broken_slot);
        fs::remove_dir_all(&gone_dir).unwrap();

        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-broken-relink".to_string(),
                skill_id: broken_skill.id.clone(),
                target_id: target_id.clone(),
                relative_path: "broken-tracked".to_string(),
                target_path: broken_slot.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "missing".to_string(),
                synced_at: Some(50),
                last_error: None,
                source_hash: broken_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        let broken_outcome = relink_tracked_deployment_internal(
            &store,
            "dep-broken-relink",
            Some(&gone_dir.to_string_lossy()),
            Some(true),
        )
        .expect("tracked broken link should re-link cleanly");
        assert!(broken_outcome.ok);
        assert_eq!(
            store.get_deployment("dep-broken-relink").unwrap().unwrap().status,
            "ok"
        );

        // 3. Real directory occupying slot must be refused without deleting it.
        let real_skill = seed_skill(&store, "real-dir-slot", "real-dir-slot");
        let real_slot = target_dir.join("real-dir-slot");
        fs::create_dir_all(&real_slot).unwrap();
        fs::write(real_slot.join("user-note.txt"), "keep-me").unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-real-dir".to_string(),
                skill_id: real_skill.id.clone(),
                target_id: target_id.clone(),
                relative_path: "real-dir-slot".to_string(),
                target_path: real_slot.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "foreign_replaced".to_string(),
                synced_at: Some(50),
                last_error: None,
                source_hash: real_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        let real_err = relink_tracked_deployment_internal(
            &store,
            "dep-real-dir",
            Some("/some/foreign/link"),
            Some(false),
        )
        .expect_err("real directory slot must refuse re-link");
        assert_eq!(real_err.kind, ErrorKind::TargetConflict);
        assert!(real_err.message.contains("not a symlink or junction"));
        assert_eq!(fs::read_to_string(real_slot.join("user-note.txt")).unwrap(), "keep-me");
    }

    #[test]
    fn w3_r2_forget_deployment_require_missing_refuses_reconfigured_root_with_restored_original() {
        use crate::core::error::ErrorKind;
        use crate::core::target_registry::{global_target_id, DeploymentTargetRecord, TargetKind};

        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let skill = seed_skill(&store, "reconf-forget", "reconf-forget");
        let root_a = scratch.path().join("claude-root-a");
        let root_b = scratch.path().join("claude-root-b");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        let global_id = global_target_id("claude_code");
        // Target is currently configured to root B, while deployment was recorded at root A.
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: global_id.clone(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: root_b.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        let slot_a = root_a.join("reconf-forget");
        make_dir_link_for_test(Path::new(&skill.central_path), &slot_a);
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-root-a".to_string(),
                skill_id: skill.id.clone(),
                target_id: global_id.clone(),
                relative_path: "reconf-forget".to_string(),
                target_path: slot_a.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "missing".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        // Root B's slot is empty, but recorded root A's placement exists on disk -> MUST refuse!
        let err = forget_deployment_db_only_internal(&store, "dep-root-a", false, true)
            .expect_err("reconfigured target root with restored root A placement must refuse");
        assert_eq!(err.kind, ErrorKind::TargetConflict);
        assert!(store.get_deployment("dep-root-a").unwrap().is_some());
        assert!(slot_a.symlink_metadata().is_ok());

        // Even if root A's placement is removed, root A != root B disagreement MUST still refuse!
        #[cfg(windows)]
        let _ = fs::remove_dir(&slot_a);
        #[cfg(not(windows))]
        let _ = fs::remove_file(&slot_a);
        let root_mismatch_err =
            forget_deployment_db_only_internal(&store, "dep-root-a", false, true)
                .expect_err("recorded path at root A must refuse when target root is root B");
        assert_eq!(root_mismatch_err.kind, ErrorKind::TargetConflict);
        assert!(store.get_deployment("dep-root-a").unwrap().is_some());

        // Distinguish sibling roots `Key` vs Kelvin `Key` (U+212A) whose lowercase
        // strings collide on Windows, while STILL accepting a real aliased junction root
        // (`CODEX-W8-W3-1`).
        let root_ascii_key = scratch.path().join("Key");
        let root_kelvin_key = scratch.path().join("\u{212A}ey");
        fs::create_dir_all(&root_ascii_key).unwrap();
        if fs::create_dir_all(&root_kelvin_key).is_ok()
            && crate::core::skill_identity::physical_entry_id_for_test(&root_ascii_key)
                != crate::core::skill_identity::physical_entry_id_for_test(&root_kelvin_key)
        {
            store
                .upsert_deployment_target(&DeploymentTargetRecord {
                    id: global_id.clone(),
                    kind: TargetKind::GlobalAgent,
                    agent_key: "claude_code".to_string(),
                    instance_key: None,
                    project_id: None,
                    display_name: "Claude Code".to_string(),
                    skills_dir: root_kelvin_key.to_string_lossy().to_string(),
                    disabled_dir: None,
                    recursive_scan: false,
                    sync_mode_override: None,
                    auto_link_identical: false,
                    discovery_source: "builtin".to_string(),
                    enabled: true,
                    hidden: false,
                    created_at: 1,
                    updated_at: 2,
                })
                .unwrap();

            let recorded_under_ascii = root_ascii_key.join("skill-a");
            store
                .upsert_deployment(&DeploymentRecord {
                    id: "dep-kelvin-mismatch".to_string(),
                    skill_id: skill.id.clone(),
                    target_id: global_id.clone(),
                    relative_path: "skill-a".to_string(),
                    target_path: recorded_under_ascii.to_string_lossy().to_string(),
                    mode: "symlink".to_string(),
                    enabled: true,
                    status: "missing".to_string(),
                    synced_at: Some(100),
                    last_error: None,
                    source_hash: skill.content_hash.clone(),
                    deployed_tree_oid: None,
                })
                .unwrap();

            let kelvin_err =
                forget_deployment_db_only_internal(&store, "dep-kelvin-mismatch", false, true)
                    .expect_err("Key vs Kelvin Key sibling roots must refuse with TargetConflict");
            assert_eq!(kelvin_err.kind, ErrorKind::TargetConflict);
            assert!(store.get_deployment("dep-kelvin-mismatch").unwrap().is_some());
        }

        // Aliased junction/symlink root pointing to the same physical dir with identical
        // absent tail `["skill-a"]` MUST succeed.
        let alias_skill = seed_skill(&store, "alias-forget", "alias-forget");
        let real_root = scratch.path().join("real-forget-root");
        let alias_root = scratch.path().join("alias-forget-root");
        fs::create_dir_all(&real_root).unwrap();
        make_dir_link_for_test(&real_root, &alias_root);
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: global_id.clone(),
                kind: TargetKind::GlobalAgent,
                agent_key: "claude_code".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Claude Code".to_string(),
                skills_dir: alias_root.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 3,
            })
            .unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-alias-match".to_string(),
                skill_id: alias_skill.id.clone(),
                target_id: global_id.clone(),
                relative_path: "skill-a".to_string(),
                target_path: real_root.join("skill-a").to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "missing".to_string(),
                synced_at: Some(100),
                last_error: None,
                source_hash: alias_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();
        let forgotten = forget_deployment_db_only_internal(&store, "dep-alias-match", false, true)
            .expect("aliased root sharing physical ancestor ID and exact missing tail must succeed");
        assert!(forgotten.is_some());
        assert!(store.get_deployment("dep-alias-match").unwrap().is_none());
    }

    #[test]
    fn w3_r3_relink_tracked_deployment_refuses_kelvin_sibling_slot_and_repointed_destination() {
        use crate::core::error::ErrorKind;
        use crate::core::target_registry::{DeploymentTargetRecord, TargetKind};

        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let skill = seed_skill(&store, "kelvin-relink", "kelvin-relink");
        let root_ascii_key = scratch.path().join("Key");
        let root_kelvin_key = scratch.path().join("\u{212A}ey");
        fs::create_dir_all(&root_ascii_key).unwrap();
        if fs::create_dir_all(&root_kelvin_key).is_err()
            || crate::core::skill_identity::physical_entry_id_for_test(&root_ascii_key)
                == crate::core::skill_identity::physical_entry_id_for_test(&root_kelvin_key)
        {
            return;
        }

        let dest_parent = scratch.path().join("dest");
        let dest_ascii_key = dest_parent.join("Key");
        let dest_kelvin_key = dest_parent.join("\u{212A}ey");
        fs::create_dir_all(&dest_ascii_key).unwrap();
        fs::create_dir_all(&dest_kelvin_key).unwrap();
        fs::write(dest_ascii_key.join("SKILL.md"), "---\nname: kelvin-relink\n---\n").unwrap();
        fs::write(dest_kelvin_key.join("SKILL.md"), "---\nname: kelvin-relink\n---\n").unwrap();

        let slot_ascii = root_ascii_key.join("skill-a");
        let slot_kelvin = root_kelvin_key.join("skill-a");
        make_dir_link_for_test(&dest_ascii_key, &slot_ascii);
        make_dir_link_for_test(&dest_ascii_key, &slot_kelvin);

        let target_id = "global:claude_code".to_string();
        let make_target = |dir: &Path| DeploymentTargetRecord {
            id: target_id.clone(),
            kind: TargetKind::GlobalAgent,
            agent_key: "claude_code".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "Claude Code".to_string(),
            skills_dir: dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "builtin".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };

        // Case 1: Deployment recorded at `Key/skill-a`, target reconfigured to `Key`,
        // where `Key/skill-a` is a distinct physical link pointing to the same foreign dir.
        store
            .upsert_deployment_target(&make_target(&root_kelvin_key))
            .unwrap();
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-kelvin-slot".to_string(),
                skill_id: skill.id.clone(),
                target_id: target_id.clone(),
                relative_path: "skill-a".to_string(),
                target_path: slot_ascii.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "foreign_replaced".to_string(),
                synced_at: Some(50),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        let dest_ascii_str = dest_ascii_key.to_string_lossy().to_string();
        let slot_err = relink_tracked_deployment_internal(
            &store,
            "dep-kelvin-slot",
            Some(&dest_ascii_str),
            Some(false),
        )
        .expect_err("distinct physical links under Key vs Key must refuse relink");
        assert_eq!(slot_err.kind, ErrorKind::TargetConflict);
        assert_eq!(
            crate::core::ownership_classifier::clean_link_target_display(
                &fs::read_link(&slot_ascii).unwrap()
            ),
            dest_ascii_str
        );
        assert_eq!(
            crate::core::ownership_classifier::clean_link_target_display(
                &fs::read_link(&slot_kelvin).unwrap()
            ),
            dest_ascii_str
        );

        // Case 2: Link under `Key/skill-a` was repointed from `dest/Key` to `dest/Key`
        // after inspection; witness still says `dest/Key` -> MUST refuse with TargetConflict!
        store
            .upsert_deployment_target(&make_target(&root_ascii_key))
            .unwrap();
        #[cfg(windows)]
        let _ = fs::remove_dir(&slot_ascii);
        #[cfg(not(windows))]
        let _ = fs::remove_file(&slot_ascii);
        make_dir_link_for_test(&dest_kelvin_key, &slot_ascii);

        let dest_kelvin_str = dest_kelvin_key.to_string_lossy().to_string();
        let witness_err = relink_tracked_deployment_internal(
            &store,
            "dep-kelvin-slot",
            Some(&dest_ascii_str),
            Some(false),
        )
        .expect_err("link repointed from dest/Key to dest/Key must refuse relink");
        assert_eq!(witness_err.kind, ErrorKind::TargetConflict);
        assert_eq!(
            crate::core::ownership_classifier::clean_link_target_display(
                &fs::read_link(&slot_ascii).unwrap()
            ),
            dest_kelvin_str
        );
    }

    #[test]
    fn w3_r2_relink_tracked_deployment_enforces_mandatory_witnesses_paused_root_and_live_foreign() {
        use crate::core::error::ErrorKind;
        use crate::core::target_registry::{DeploymentTargetRecord, TargetKind};

        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let skill = seed_skill(&store, "strict-relink", "strict-relink");
        let root_a = scratch.path().join("relink-root-a");
        let root_b = scratch.path().join("relink-root-b");
        let foreign_dir = scratch.path().join("foreign-strict");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();
        fs::create_dir_all(&foreign_dir).unwrap();
        fs::write(foreign_dir.join("SKILL.md"), "---\nname: strict-relink\n---\n").unwrap();

        let slot_a = root_a.join("strict-relink");
        let slot_b = root_b.join("strict-relink");
        make_dir_link_for_test(&foreign_dir, &slot_a);
        make_dir_link_for_test(&foreign_dir, &slot_b);

        let target_id = "global:claude_code".to_string();
        let make_target = |dir: &Path, enabled: bool| DeploymentTargetRecord {
            id: target_id.clone(),
            kind: TargetKind::GlobalAgent,
            agent_key: "claude_code".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "Claude Code".to_string(),
            skills_dir: dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: None,
            auto_link_identical: false,
            discovery_source: "builtin".to_string(),
            enabled,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&make_target(&root_a, true)).unwrap();

        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-strict".to_string(),
                skill_id: skill.id.clone(),
                target_id: target_id.clone(),
                relative_path: "strict-relink".to_string(),
                target_path: slot_a.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "foreign_replaced".to_string(),
                synced_at: Some(50),
                last_error: None,
                source_hash: skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        let foreign_str = foreign_dir.to_string_lossy().to_string();

        // (a) Missing/empty witnesses MUST be refused.
        for (exp_target, exp_broken) in [
            (None, Some(false)),
            (Some(""), Some(false)),
            (Some(foreign_str.as_str()), None),
            (None, None),
        ] {
            let err = relink_tracked_deployment_internal(&store, "dep-strict", exp_target, exp_broken)
                .expect_err("missing witness must refuse relink");
            assert_eq!(err.kind, ErrorKind::TargetConflict);
        }

        // (b) Paused target (`enabled = false`) MUST be refused even with valid witnesses.
        store.upsert_deployment_target(&make_target(&root_a, false)).unwrap();
        let paused_err = relink_tracked_deployment_internal(
            &store,
            "dep-strict",
            Some(&foreign_str),
            Some(false),
        )
        .expect_err("paused target must refuse relink");
        assert_eq!(paused_err.kind, ErrorKind::TargetConflict);
        assert!(paused_err.message.to_ascii_lowercase().contains("paused"));

        // (c) Reconfigured target root B vs recorded dep.target_path at root A MUST be refused
        //     even when root B has a foreign link pointing to the same destination!
        store.upsert_deployment_target(&make_target(&root_b, true)).unwrap();
        let root_err = relink_tracked_deployment_internal(
            &store,
            "dep-strict",
            Some(&foreign_str),
            Some(false),
        )
        .expect_err("reconfigured target root must refuse relink");
        assert_eq!(root_err.kind, ErrorKind::TargetConflict);

        // (d) `expect_broken_link = Some(false)` MUST refuse when foreign destination disappeared.
        store.upsert_deployment_target(&make_target(&root_a, true)).unwrap();
        fs::remove_dir_all(&foreign_dir).unwrap();
        let disappeared_err = relink_tracked_deployment_internal(
            &store,
            "dep-strict",
            Some(&foreign_str),
            Some(false),
        )
        .expect_err("live-foreign expectation must refuse when destination disappeared");
        assert_eq!(disappeared_err.kind, ErrorKind::TargetConflict);
        assert!(disappeared_err
            .message
            .to_ascii_lowercase()
            .contains("no longer present"));
    }

    #[test]
    fn w3_r1_list_target_deploy_descriptors_matches_mode_rules_and_non_waking_reachability() {
        use crate::core::skill_identity::FsAccessLogGuard;
        use crate::core::target_registry::{DeploymentTargetRecord, TargetKind};

        let scratch = central_repo::Scratch::new();
        fs::create_dir_all(central_repo::base_dir()).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();

        let local_non_hermes = scratch.path().join("codex-inst");
        let local_hermes = scratch.path().join("hermes-inst");
        let override_dir = scratch.path().join("override-inst");
        fs::create_dir_all(&local_non_hermes).unwrap();
        fs::create_dir_all(&local_hermes).unwrap();
        fs::create_dir_all(&override_dir).unwrap();

        let missing_deep = scratch.path().join("no-such-parent").join("skills");

        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:codex:work".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "codex".to_string(),
                instance_key: Some("work".to_string()),
                project_id: None,
                display_name: "Codex Work".to_string(),
                skills_dir: local_non_hermes.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:default".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("default".to_string()),
                project_id: None,
                display_name: "Hermes Local".to_string(),
                skills_dir: local_hermes.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:symlink-override".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("symlink-override".to_string()),
                project_id: None,
                display_name: "Hermes Override".to_string(),
                skills_dir: override_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: Some("symlink".to_string()),
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:hermes:wsl:stopped".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "hermes".to_string(),
                instance_key: Some("wsl:stopped".to_string()),
                project_id: None,
                display_name: "Hermes WSL Stopped".to_string(),
                skills_dir: r"\\wsl.localhost\StoppedDistro\home\dev\.hermes\skills".to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "wsl".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "instance:codex:missing".to_string(),
                kind: TargetKind::AgentInstance,
                agent_key: "codex".to_string(),
                instance_key: Some("missing".to_string()),
                project_id: None,
                display_name: "Codex Missing".to_string(),
                skills_dir: missing_deep.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: true,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "manual".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();

        crate::core::target_registry::hermes_profiles::set_test_running_wsl_distros(Some(vec![]));
        store.set_setting("sync_mode", "symlink").unwrap();
        let fs_log = FsAccessLogGuard::start();
        let descriptors = list_target_deploy_descriptors_internal(&store).unwrap();
        let probed = fs_log.snapshot();
        crate::core::target_registry::hermes_profiles::set_test_running_wsl_distros(None);

        assert!(
            !probed
                .iter()
                .any(|p| p.to_string_lossy().contains("StoppedDistro")),
            "descriptor check must never probe stopped WSL UNC path: {probed:?}"
        );

        let by_id: std::collections::HashMap<_, _> = descriptors
            .into_iter()
            .map(|d| (d.target_id.clone(), d))
            .collect();

        let codex_inst = &by_id["instance:codex:work"];
        assert_eq!(codex_inst.effective_sync_mode, "symlink");
        assert_eq!(codex_inst.mode_source, "global_setting");
        assert_eq!(codex_inst.reachability, "online");

        let hermes_inst = &by_id["instance:hermes:default"];
        assert_eq!(hermes_inst.effective_sync_mode, "copy");
        assert_eq!(hermes_inst.mode_source, "hermes_default_copy");
        assert_eq!(hermes_inst.reachability, "online");

        let hermes_override = &by_id["instance:hermes:symlink-override"];
        assert_eq!(hermes_override.effective_sync_mode, "symlink");
        assert_eq!(hermes_override.mode_source, "override");

        let wsl_stopped = &by_id["instance:hermes:wsl:stopped"];
        assert_eq!(wsl_stopped.effective_sync_mode, "copy");
        assert_eq!(wsl_stopped.mode_source, "wsl_copy_only");
        assert!(wsl_stopped.is_wsl);
        assert_eq!(wsl_stopped.reachability, "offline");
        assert!(wsl_stopped.reachability_reason.is_some());

        let missing_inst = &by_id["instance:codex:missing"];
        assert_eq!(missing_inst.reachability, "offline");

        // Switching global sync_mode to copy flips local non-Hermes instance to copy.
        store.set_setting("sync_mode", "copy").unwrap();
        let descriptors_copy = list_target_deploy_descriptors_internal(&store).unwrap();
        let codex_copy = descriptors_copy
            .iter()
            .find(|d| d.target_id == "instance:codex:work")
            .unwrap();
        assert_eq!(codex_copy.effective_sync_mode, "copy");
        assert_eq!(codex_copy.mode_source, "global_setting");
    }
}
