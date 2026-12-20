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
    self, BatchTargetDeployOutcome, TargetDeployOptions, TargetDeployOutcome,
    TargetUndeployOptions, TargetUndeployOutcome,
};
use crate::core::target_registry::{self, DeploymentRecord, DeploymentTargetRecord};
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
    mute_target_root_if_live(store, target_id, opts.dry_run);
    target_deploy::deploy_skill_to_target(store, skill_id, target_id, opts)
}

pub fn undeploy_skill_from_target_internal(
    store: &SkillStore,
    skill_id: &str,
    target_id: &str,
    opts: TargetUndeployOptions,
) -> Result<TargetUndeployOutcome, AppError> {
    mute_target_root_if_live(store, target_id, opts.dry_run);
    target_deploy::undeploy_skill_from_target(store, skill_id, target_id, opts)
}

pub fn batch_deploy_to_target_internal(
    store: &SkillStore,
    skill_ids: &[String],
    target_id: &str,
    opts: TargetDeployOptions,
) -> Result<BatchTargetDeployOutcome, AppError> {
    mute_target_root_if_live(store, target_id, opts.dry_run);
    target_deploy::batch_deploy_to_target(store, skill_ids, target_id, opts)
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
) -> Result<Option<DeploymentRecord>, AppError> {
    crate::core::target_sync::forget_deployment_locked(store, deployment_id, mark_external_owned)
        .map_err(|err| AppError::internal(format!("{err:#}")))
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
    store: State<'_, Arc<SkillStore>>,
) -> Result<Option<DeploymentRecord>, AppError> {
    let store = store.inner().clone();
    let mark_external_owned = mark_external_owned.unwrap_or(true);
    tauri::async_runtime::spawn_blocking(move || {
        forget_deployment_db_only_internal(&store, &deployment_id, mark_external_owned)
    })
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

        let removed = forget_deployment_db_only_internal(&store, &dep_id, true)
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
        assert!(forget_deployment_db_only_internal(&store, &dep_id, true)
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

        let removed_b = forget_deployment_db_only_internal(&store, &dep_b_id, false)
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
}
