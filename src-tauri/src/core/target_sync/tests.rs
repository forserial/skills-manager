use super::*;
use crate::core::central_repo::{self, Scratch};
use crate::core::target_registry::TargetKind;
use std::fs;
use std::path::{Path, PathBuf};

struct Fixture {
    scratch: Scratch,
    store: SkillStore,
}

impl Fixture {
    fn new() -> Self {
        let scratch = Scratch::new();
        central_repo::ensure_central_repo(false).unwrap();
        let db_path = central_repo::base_dir().join("skills-manager.db");
        let store = SkillStore::new(&db_path).unwrap();
        Self { scratch, store }
    }

    fn create_skill(&self, id: &str, name: &str, source_type: &str, files: &[(&str, &str)]) -> SkillRecord {
        let dir = central_repo::skills_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        for (rel, body) in files {
            let full = dir.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, body).unwrap();
        }
        let hash = content_hash::hash_directory(&dir).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let record = SkillRecord {
            id: id.to_string(),
            name: name.to_string(),
            description: Some(format!("Test skill {name}")),
            source_type: source_type.to_string(),
            source_ref: if source_type == "git" {
                Some("https://example.com/repo.git".to_string())
            } else {
                None
            },
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: if source_type == "git" {
                Some("1111111111111111111111111111111111111111".to_string())
            } else {
                None
            },
            remote_revision: None,
            central_path: dir.to_string_lossy().to_string(),
            content_hash: Some(hash),
            enabled: true,
            created_at: now,
            updated_at: now,
            status: "ok".to_string(),
            update_status: if source_type == "git" {
                "up_to_date".to_string()
            } else {
                "local_only".to_string()
            },
            last_checked_at: None,
            last_check_error: None,
        };
        self.store.insert_skill(&record).unwrap();
        if baseline::is_checkpoint_source(source_type) {
            baseline::record_checkpoint_unlocked(&record.id, &dir, None).unwrap();
        } else if baseline::is_git_source(source_type) {
            baseline::record(
                &record.id,
                record.source_revision.as_deref().unwrap(),
                baseline::Origin::Install,
                &dir,
            )
            .unwrap();
        }
        record
    }

    fn create_target(
        &self,
        id: &str,
        kind: TargetKind,
        agent_key: &str,
        skills_dir: &Path,
        sync_mode_override: Option<&str>,
        auto_link_identical: bool,
    ) -> DeploymentTargetRecord {
        fs::create_dir_all(skills_dir).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let target = DeploymentTargetRecord {
            id: id.to_string(),
            kind,
            agent_key: agent_key.to_string(),
            instance_key: match kind {
                TargetKind::AgentInstance => Some(format!("profile:{id}")),
                TargetKind::ProjectDir => Some(".agents/skills".to_string()),
                _ => None,
            },
            project_id: None,
            display_name: format!("Target {id}"),
            skills_dir: skills_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: agent_key == "hermes",
            sync_mode_override: sync_mode_override.map(str::to_string),
            auto_link_identical,
            discovery_source: "hermes_profile".to_string(),
            enabled: true,
            hidden: false,
            created_at: now,
            updated_at: now,
        };
        self.store.upsert_deployment_target(&target).unwrap()
    }

    fn deploy_copy(
        &self,
        dep_id: &str,
        skill: &SkillRecord,
        target: &DeploymentTargetRecord,
        relative_path: &str,
    ) -> DeploymentRecord {
        let target_path = safety::join_rel_segments(Path::new(&target.skills_dir), relative_path);
        let initial = DeploymentRecord {
            id: dep_id.to_string(),
            skill_id: skill.id.clone(),
            target_id: target.id.clone(),
            relative_path: relative_path.to_string(),
            target_path: target_path.to_string_lossy().to_string(),
            mode: "copy".to_string(),
            enabled: true,
            status: "ok".to_string(),
            synced_at: None,
            last_error: None,
            source_hash: None,
            deployed_tree_oid: None,
        };
        sync_engine::deploy_and_record_deployment(
            &self.store,
            &initial,
            Path::new(&skill.central_path),
            sync_engine::SyncMode::Copy,
            sync_engine::ReplacePolicy::UserConfirmed,
            sync_engine::LinkFallback::Copy,
            skill.content_hash.clone(),
        )
        .unwrap()
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }
}

#[test]
fn copy_deploy_records_base_tree_and_classifies_all_five_states() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "skill-1",
        "alpha",
        "local",
        &[("SKILL.md", "---\nname: alpha\n---\nline1\nline2\nline3\nline4\nline5\n")],
    );
    let target_root = fx.scratch.path().join("hermes-profile").join("skills");
    let target = fx.create_target(
        "hermes:profile:dev",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-alpha", &skill, &target, "creative/alpha");

    assert!(dep.deployed_tree_oid.is_some(), "copy deploy must record deployed_tree_oid");
    let base_oid = dep.deployed_tree_oid.clone().unwrap();
    assert!(baseline::read_deployment_tree(&base_oid).unwrap().is_some());

    // 1. InSync
    let status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(status.state, TargetSyncState::InSync);
    assert!(status.has_base_tree);
    assert!(status.differing_files.is_empty());

    // 2. TargetEdited
    let target_skill_md = PathBuf::from(&dep.target_path).join("SKILL.md");
    fs::write(
        &target_skill_md,
        "---\nname: alpha\n---\nline1\nline2\nline3\nline4\nline5-target\n",
    )
    .unwrap();
    let status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(status.state, TargetSyncState::TargetEdited);
    assert_eq!(status.target_changed_files, vec!["SKILL.md"]);
    assert!(status.library_changed_files.is_empty());
    assert!(status.clean_auto_mergeable);

    // 3. Diverged (disjoint edits -> clean_auto_mergeable == true)
    let central_skill_md = PathBuf::from(&skill.central_path).join("SKILL.md");
    fs::write(
        &central_skill_md,
        "---\nname: alpha\n---\nline1-library\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    let status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(status.state, TargetSyncState::Diverged);
    assert!(status.clean_auto_mergeable);
    assert!(status.conflicting_files.is_empty());

    // 3b. Diverged (overlapping edits -> clean_auto_mergeable == false)
    fs::write(
        &central_skill_md,
        "---\nname: alpha\n---\nline1\nline2\nline3\nline4\nline5-library-clash\n",
    )
    .unwrap();
    let status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(status.state, TargetSyncState::Diverged);
    assert!(!status.clean_auto_mergeable);
    assert_eq!(status.conflicting_files, vec!["SKILL.md"]);

    // 4. LibraryAhead (restore target back to base)
    fs::write(
        &target_skill_md,
        "---\nname: alpha\n---\nline1\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    let status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(status.state, TargetSyncState::LibraryAhead);
    assert_eq!(status.library_changed_files, vec!["SKILL.md"]);
    assert!(status.target_changed_files.is_empty());

    // 5. DivergedNoBase (clear deployed_tree_oid: never guesses via mtime)
    let mut no_base = dep.clone();
    no_base.deployed_tree_oid = None;
    fx.store.upsert_deployment(&no_base).unwrap();
    let status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(status.state, TargetSyncState::DivergedNoBase);
    assert!(!status.has_base_tree);
    assert!(!status.clean_auto_mergeable);
    assert_eq!(status.differing_files, vec!["SKILL.md"]);

    // 6. Missing & ForeignReplaced
    fs::remove_dir_all(&dep.target_path).unwrap();
    let status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(status.state, TargetSyncState::Missing);

    fs::write(&dep.target_path, "not a dir").unwrap();
    let status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(status.state, TargetSyncState::ForeignReplaced);
}

#[test]
fn sweep_base_store_prunes_orphan_deployment_refs() {
    let fx = Fixture::new();
    let skill = fx.create_skill("skill-sweep", "sweep", "local", &[("SKILL.md", "# sweep\n")]);
    let root_a = fx.scratch.path().join("t-a");
    let root_b = fx.scratch.path().join("t-b");
    let target_a = fx.create_target("t-a", TargetKind::AgentInstance, "hermes", &root_a, Some("copy"), false);
    let target_b = fx.create_target("t-b", TargetKind::AgentInstance, "hermes", &root_b, Some("copy"), false);

    let dep_a = fx.deploy_copy("dep-keep", &skill, &target_a, "sweep");
    let dep_b = fx.deploy_copy("dep-drop", &skill, &target_b, "sweep");

    fx.store.delete_deployment(&dep_b.id).unwrap();
    baseline::sweep_base_store(&fx.store);

    let repo = git2::Repository::open_bare(central_repo::cache_dir().join("baselines.git")).unwrap();
    assert!(repo.find_reference(&format!("refs/deployments/{}", dep_a.id)).is_ok());
    assert!(repo.find_reference(&format!("refs/deployments/{}", dep_b.id)).is_err());
}

#[test]
fn pull_from_target_handles_fast_forward_dry_run_force_siblings_and_checkpoints() {
    let fx = Fixture::new();
    let skill = fx.create_skill("skill-pull", "pull-me", "local", &[("SKILL.md", "# v1\n")]);
    let root_primary = fx.scratch.path().join("profile-primary");
    let root_clean_sib = fx.scratch.path().join("profile-clean");
    let root_dirty_sib = fx.scratch.path().join("profile-dirty");

    let t_primary = fx.create_target("p1", TargetKind::AgentInstance, "hermes", &root_primary, Some("copy"), false);
    let t_clean = fx.create_target("p2", TargetKind::AgentInstance, "hermes", &root_clean_sib, Some("copy"), false);
    let t_dirty = fx.create_target("p3", TargetKind::AgentInstance, "hermes", &root_dirty_sib, Some("copy"), false);

    let dep_primary = fx.deploy_copy("dep-p1", &skill, &t_primary, "pull-me");
    let dep_clean = fx.deploy_copy("dep-p2", &skill, &t_clean, "pull-me");
    let dep_dirty = fx.deploy_copy("dep-p3", &skill, &t_dirty, "pull-me");

    // Edit primary target and also diverge dirty sibling.
    fs::write(PathBuf::from(&dep_primary.target_path).join("SKILL.md"), "# v2 from profile\n").unwrap();
    fs::write(PathBuf::from(&dep_dirty.target_path).join("SKILL.md"), "# custom sibling\n").unwrap();

    // Dry-run must create ZERO temp dirs inside skills_dir() or target.skills_dir.
    let skills_before = Fixture::dir_entries(&central_repo::skills_dir());
    let target_before = Fixture::dir_entries(&root_primary);
    let preview = pull_from_target(&fx.store, &dep_primary.id, false, true).unwrap();
    assert!(preview.dry_run);
    assert!(preview.changed);
    assert_eq!(preview.state_before, TargetSyncState::TargetEdited);
    assert_eq!(preview.refreshed_siblings, vec![dep_clean.target_path.clone()]);
    assert_eq!(preview.skipped_siblings, vec![dep_dirty.target_path.clone()]);
    assert_eq!(Fixture::dir_entries(&central_repo::skills_dir()), skills_before);
    assert_eq!(Fixture::dir_entries(&root_primary), target_before);
    assert_eq!(
        fs::read_to_string(PathBuf::from(&skill.central_path).join("SKILL.md")).unwrap(),
        "# v1\n"
    );

    // Real pull updates central, advances checkpoint, refreshes clean sibling, skips dirty sibling.
    let result = pull_from_target(&fx.store, &dep_primary.id, false, false).unwrap();
    assert!(!result.dry_run);
    assert!(result.changed);
    assert!(result.checkpoint_updated);
    assert_eq!(result.refreshed_siblings, vec![dep_clean.target_path.clone()]);
    assert_eq!(result.skipped_siblings, vec![dep_dirty.target_path.clone()]);
    assert_eq!(
        fs::read_to_string(PathBuf::from(&skill.central_path).join("SKILL.md")).unwrap(),
        "# v2 from profile\n"
    );
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep_clean.target_path).join("SKILL.md")).unwrap(),
        "# v2 from profile\n"
    );
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep_dirty.target_path).join("SKILL.md")).unwrap(),
        "# custom sibling\n"
    );
    let checkpoint = baseline::load_checkpoint_record(&skill.id).unwrap().unwrap();
    assert!(
        checkpoint
            .checkpoint_note
            .as_deref()
            .is_some_and(|n| n.contains("pulled from Target p1"))
    );

    // Now edit central -> LibraryAhead; pull without force must refuse, force succeeds.
    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# v3 central\n").unwrap();
    let err = pull_from_target(&fx.store, &dep_primary.id, false, false).unwrap_err();
    assert!(format!("{err:#}").contains("--force"), "{err:#}");

    let forced = pull_from_target(&fx.store, &dep_primary.id, true, false).unwrap();
    assert!(forced.changed);
    assert_eq!(
        fs::read_to_string(PathBuf::from(&skill.central_path).join("SKILL.md")).unwrap(),
        "# v2 from profile\n"
    );

    // Git-sourced skill must NOT overwrite upstream baseline on pull.
    let git_skill = fx.create_skill("skill-git", "git-skill", "git", &[("SKILL.md", "# upstream\n")]);
    let dep_git = fx.deploy_copy("dep-git", &git_skill, &t_primary, "git-skill");
    fs::write(PathBuf::from(&dep_git.target_path).join("SKILL.md"), "# local tweak\n").unwrap();
    let git_pull = pull_from_target(&fx.store, &dep_git.id, false, false).unwrap();
    assert!(!git_pull.checkpoint_updated);
    assert!(baseline::load_checkpoint_record(&git_skill.id).unwrap().is_none());
    let upstream_base = baseline::load(&git_skill.id).unwrap().unwrap();
    assert_eq!(upstream_base.origin, baseline::Origin::Install);
}

#[test]
fn push_to_target_enforces_force_dry_run_git_metadata_and_local_only_guards() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "skill-push",
        "push-me",
        "local",
        &[
            ("SKILL.md", "# base\n"),
            (".gitignore", "secret.env\n"),
        ],
    );
    let target_root = fx.scratch.path().join("hermes-push");
    let target = fx.create_target("push-t", TargetKind::AgentInstance, "hermes", &target_root, Some("copy"), false);
    let dep = fx.deploy_copy("dep-push", &skill, &target, "creative/push-me");

    // Edit central -> LibraryAhead.
    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# updated library\n").unwrap();

    // Dry-run leaves zero temp files in skills_dir() and target_root.
    let lib_before = Fixture::dir_entries(&central_repo::skills_dir());
    let tgt_before = Fixture::dir_entries(&target_root);
    let preview = push_to_target(&fx.store, &dep.id, false, true).unwrap();
    assert!(preview.dry_run);
    assert!(preview.changed);
    assert_eq!(Fixture::dir_entries(&central_repo::skills_dir()), lib_before);
    assert_eq!(Fixture::dir_entries(&target_root), tgt_before);
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep.target_path).join("SKILL.md")).unwrap(),
        "# base\n"
    );

    // Guard 1: Target `.git` metadata MUST refuse push (even with --force!).
    let target_git = PathBuf::from(&dep.target_path).join(".GIT");
    fs::create_dir_all(&target_git).unwrap();
    fs::write(target_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let git_err = push_to_target(&fx.store, &dep.id, true, false).unwrap_err();
    assert!(format!("{git_err:#}").to_lowercase().contains(".git"), "{git_err:#}");
    fs::remove_dir_all(&target_git).unwrap();

    // Guard 2: Target local-only ignored file + library drops `.gitignore` rule -> MUST refuse!
    let target_secret = PathBuf::from(&dep.target_path).join("secret.env");
    fs::write(&target_secret, "TOKEN=do-not-expose\n").unwrap();
    fs::remove_file(PathBuf::from(&skill.central_path).join(".gitignore")).unwrap();
    let exp_err = push_to_target(&fx.store, &dep.id, true, false).unwrap_err();
    assert!(
        format!("{exp_err:#}").contains("no backup holds")
            || format!("{exp_err:#}").contains("ignore rules"),
        "{exp_err:#}"
    );
    assert_eq!(fs::read_to_string(&target_secret).unwrap(), "TOKEN=do-not-expose\n");

    // Restore `.gitignore` rule in central -> because `secret.env` is local-only
    // (gitignored), the target's managed tree matches base (`LibraryAhead`), so an
    // unforced push succeeds and preserves `secret.env` (`CODEX-W2-2`)!
    fs::write(PathBuf::from(&skill.central_path).join(".gitignore"), "secret.env\n").unwrap();
    let pushed = push_to_target(&fx.store, &dep.id, false, false).unwrap();
    assert!(pushed.changed);
    assert_eq!(pushed.preserved_local_only, vec!["secret.env"]);
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep.target_path).join("SKILL.md")).unwrap(),
        "# updated library\n"
    );
    assert_eq!(fs::read_to_string(&target_secret).unwrap(), "TOKEN=do-not-expose\n");

    // A real tracked target edit (`TargetEdited`) MUST still refuse unforced push and succeed with --force!
    fs::write(PathBuf::from(&dep.target_path).join("SKILL.md"), "# target edit\n").unwrap();
    let need_force = push_to_target(&fx.store, &dep.id, false, false).unwrap_err();
    assert!(format!("{need_force:#}").contains("--force"), "{need_force:#}");
    let forced = push_to_target(&fx.store, &dep.id, true, false).unwrap();
    assert!(forced.changed);
    assert_eq!(fs::read_to_string(&target_secret).unwrap(), "TOKEN=do-not-expose\n");

    // Missing target with nested category path is recreated cleanly on push without force.
    fs::remove_dir_all(&target_root).unwrap();
    fs::create_dir_all(&target_root).unwrap();
    let recreated = push_to_target(&fx.store, &dep.id, false, false).unwrap();
    assert_eq!(recreated.state_before, TargetSyncState::Missing);
    assert!(PathBuf::from(&dep.target_path).join("SKILL.md").is_file());
}

#[test]
fn merge_with_target_auto_merges_disjoint_and_resolves_overlapping_conflicts() {
    let fx = Fixture::new();
    let base_text = "header\nline-a\nmiddle-1\nmiddle-2\nmiddle-3\nline-b\nfooter\n";
    let skill = fx.create_skill("skill-merge", "merge-me", "local", &[("SKILL.md", base_text)]);
    let target_root = fx.scratch.path().join("hermes-merge");
    let target = fx.create_target("merge-t", TargetKind::AgentInstance, "hermes", &target_root, Some("copy"), false);
    let dep = fx.deploy_copy("dep-merge", &skill, &target, "merge-me");

    // 1. Disjoint edits on both sides -> clean auto-merge into BOTH sides.
    let central_md = PathBuf::from(&skill.central_path).join("SKILL.md");
    let target_md = PathBuf::from(&dep.target_path).join("SKILL.md");
    fs::write(
        &central_md,
        "header\nline-a-library\nmiddle-1\nmiddle-2\nmiddle-3\nline-b\nfooter\n",
    )
    .unwrap();
    fs::write(
        &target_md,
        "header\nline-a\nmiddle-1\nmiddle-2\nmiddle-3\nline-b-target\nfooter\n",
    )
    .unwrap();

    let merged = merge_with_target(&fx.store, &dep.id, None, None, false).unwrap();
    match merged {
        TargetMergeOutcome::Merged {
            auto_merged_files,
            deployed_tree_oid,
            ..
        } => {
            assert_eq!(auto_merged_files, vec!["SKILL.md"]);
            assert!(deployed_tree_oid.is_some());
        }
        other => panic!("expected clean auto-merge, got {other:?}"),
    }

    let expected_merged = "header\nline-a-library\nmiddle-1\nmiddle-2\nmiddle-3\nline-b-target\nfooter\n";
    assert_eq!(fs::read_to_string(&central_md).unwrap(), expected_merged);
    assert_eq!(fs::read_to_string(&target_md).unwrap(), expected_merged);
    assert!(!expected_merged.contains("<<<<<<<"));
    assert_eq!(
        classify_deployment_sync(&fx.store, &dep.id).unwrap().state,
        TargetSyncState::InSync
    );

    // 2. Overlapping edits -> returns Conflicts without modifying either side.
    let lib_clash = "header\nCLASH-LIBRARY\nmiddle-1\nmiddle-2\nmiddle-3\nline-b-target\nfooter\n";
    let tgt_clash = "header\nCLASH-TARGET\nmiddle-1\nmiddle-2\nmiddle-3\nline-b-target\nfooter\n";
    fs::write(&central_md, lib_clash).unwrap();
    fs::write(&target_md, tgt_clash).unwrap();

    let held = merge_with_target(&fx.store, &dep.id, None, None, false).unwrap();
    match held {
        TargetMergeOutcome::Conflicts { conflicts, .. } => {
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0].path, "SKILL.md");
            assert_eq!(conflicts[0].base_content.as_deref(), Some(expected_merged));
            assert_eq!(conflicts[0].library_content.as_deref(), Some(lib_clash));
            assert_eq!(conflicts[0].target_content.as_deref(), Some(tgt_clash));
        }
        other => panic!("expected Conflicts, got {other:?}"),
    }
    // Neither side was touched and zero conflict markers were written.
    assert_eq!(fs::read_to_string(&central_md).unwrap(), lib_clash);
    assert_eq!(fs::read_to_string(&target_md).unwrap(), tgt_clash);

    // Supplying conflict markers in CustomContent is refused.
    let bad_custom = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "SKILL.md".to_string(),
            choice: TargetResolutionChoice::CustomContent {
                content: "<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\n".to_string(),
            },
        }]),
        None,
        false,
    );
    assert!(bad_custom.is_err());

    // Resolving with KeepTarget commits cleanly to BOTH sides.
    let resolved = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "SKILL.md".to_string(),
            choice: TargetResolutionChoice::KeepTarget,
        }]),
        None,
        false,
    )
    .unwrap();
    match resolved {
        TargetMergeOutcome::Merged { resolved_files, .. } => {
            assert_eq!(resolved_files, vec!["SKILL.md"]);
        }
        other => panic!("expected Merged, got {other:?}"),
    }
    assert_eq!(fs::read_to_string(&central_md).unwrap(), tgt_clash);
    assert_eq!(fs::read_to_string(&target_md).unwrap(), tgt_clash);
    assert_eq!(
        classify_deployment_sync(&fx.store, &dep.id).unwrap().state,
        TargetSyncState::InSync
    );

    // Resolving a second clash with KeepLibrary and CustomContent works cleanly too.
    fs::write(&central_md, "header\nLIB-CHOICE\nfooter\n").unwrap();
    fs::write(&target_md, "header\nTGT-CHOICE\nfooter\n").unwrap();
    let keep_lib = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "SKILL.md".to_string(),
            choice: TargetResolutionChoice::KeepLibrary,
        }]),
        None,
        false,
    )
    .unwrap();
    assert!(matches!(keep_lib, TargetMergeOutcome::Merged { .. }));
    assert_eq!(fs::read_to_string(&target_md).unwrap(), "header\nLIB-CHOICE\nfooter\n");

    fs::write(&central_md, "header\nLIB-CUSTOM\nfooter\n").unwrap();
    fs::write(&target_md, "header\nTGT-CUSTOM\nfooter\n").unwrap();
    let custom = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "SKILL.md".to_string(),
            choice: TargetResolutionChoice::CustomContent {
                content: "header\nHAND-MERGED\nfooter\n".to_string(),
            },
        }]),
        None,
        false,
    )
    .unwrap();
    assert!(matches!(custom, TargetMergeOutcome::Merged { .. }));
    assert_eq!(fs::read_to_string(&central_md).unwrap(), "header\nHAND-MERGED\nfooter\n");
    assert_eq!(fs::read_to_string(&target_md).unwrap(), "header\nHAND-MERGED\nfooter\n");
}

#[test]
fn merge_with_target_aborts_and_rolls_back_on_concurrent_mid_stage_write() {
    let fx = Fixture::new();
    let base_text = "top\na\nb\nc\nd\nbottom\n";
    let skill = fx.create_skill("skill-race", "race-me", "local", &[("SKILL.md", base_text)]);
    let target_root = fx.scratch.path().join("hermes-race");
    let target = fx.create_target("race-t", TargetKind::AgentInstance, "hermes", &target_root, Some("copy"), false);
    let dep = fx.deploy_copy("dep-race", &skill, &target, "race-me");

    let central_md = PathBuf::from(&skill.central_path).join("SKILL.md");
    let target_md = PathBuf::from(&dep.target_path).join("SKILL.md");
    let lib_v2 = "top-lib\na\nb\nc\nd\nbottom\n";
    let tgt_v2 = "top\na\nb\nc\nd\nbottom-tgt\n";
    fs::write(&central_md, lib_v2).unwrap();
    fs::write(&target_md, tgt_v2).unwrap();

    // Simulate live Hermes editing target right before publish.
    let target_dir_for_hook = PathBuf::from(&dep.target_path);
    let target_md_for_hook = target_md.clone();
    let _hook = safety::on_before_publish(move |dir| {
        if dir == target_dir_for_hook {
            fs::write(&target_md_for_hook, "CONCURRENT HERMES LIVE EDIT\n").unwrap();
        }
    });

    let err = merge_with_target(&fx.store, &dep.id, None, None, false).unwrap_err();
    assert!(format!("{err:#}").contains("changed externally"), "{err:#}");

    // Central MUST stay at lib_v2 (rolled back / untouched) and target MUST keep the concurrent edit.
    assert_eq!(fs::read_to_string(&central_md).unwrap(), lib_v2);
    assert_eq!(
        fs::read_to_string(&target_md).unwrap(),
        "CONCURRENT HERMES LIVE EDIT\n"
    );
}

#[test]
fn convert_copy_to_symlink_and_link_identical_respect_bundled_hub_unc_and_nested_paths() {
    let fx = Fixture::new();
    let s_nested = fx.create_skill("s-nested", "foo", "local", &[("SKILL.md", "# foo\n")]);
    let s_inbox = fx.create_skill("s-inbox", "bar", "local", &[("SKILL.md", "# bar\n")]);
    let s_bundled = fx.create_skill("s-bundled", "hermes-bundled", "local", &[("SKILL.md", "# bundled\n")]);
    let s_hub = fx.create_skill("s-hub", "hub-skill", "local", &[("SKILL.md", "# hub\n")]);
    let s_diverged = fx.create_skill("s-div", "div-skill", "local", &[("SKILL.md", "# div-lib\n")]);

    let profile_skills = fx.scratch.path().join("hermes-profiles").join("lumen").join("skills");
    let target = fx.create_target(
        "hermes:profile:lumen",
        TargetKind::AgentInstance,
        "hermes",
        &profile_skills,
        Some("copy"),
        true,
    );

    // Seed Hermes `.bundled_manifest` and `.hub/lock.json`.
    fs::write(
        profile_skills.join(".bundled_manifest"),
        "hermes-bundled:d41d8cd98f00b204e9800998ecf8427e\n",
    )
    .unwrap();
    fs::create_dir_all(profile_skills.join(".hub")).unwrap();
    fs::write(
        profile_skills.join(".hub").join("lock.json"),
        serde_json::json!({
            "skills": {
                "hub-skill": {
                    "install_path": "hub-skill"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let dep_nested = fx.deploy_copy("dep-nested", &s_nested, &target, "creative/foo");
    let dep_bundled = fx.deploy_copy("dep-bundled", &s_bundled, &target, "hermes-bundled");
    let dep_hub = fx.deploy_copy("dep-hub", &s_hub, &target, "hub-skill");
    let dep_div = fx.deploy_copy("dep-div", &s_diverged, &target, "div-skill");
    fs::write(PathBuf::from(&dep_div.target_path).join("SKILL.md"), "# div-target\n").unwrap();

    // Unmanaged `LibraryMatch` + `Inbox` entry at nested `taught/bar`.
    let inbox_dir = profile_skills.join("taught").join("bar");
    fs::create_dir_all(&inbox_dir).unwrap();
    fs::write(inbox_dir.join("SKILL.md"), "# bar\n").unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let entry = fx
        .store
        .upsert_target_entry(&target_registry::TargetEntryRecord {
            id: "entry-bar".to_string(),
            target_id: target.id.clone(),
            relative_path: "taught/bar".to_string(),
            found_path: inbox_dir.to_string_lossy().to_string(),
            frontmatter_name: Some("bar".to_string()),
            fingerprint: s_inbox.content_hash.clone(),
            ownership_class: OwnershipClass::LibraryMatch,
            matched_skill_id: Some(s_inbox.id.clone()),
            user_disposition: UserDisposition::Inbox,
            owner_hint: None,
            link_target: None,
            first_seen_at: now,
            last_seen_at: now,
        })
        .unwrap();

    // Single convert MUST refuse bundled, hub, and diverged copies.
    assert!(convert_copy_to_symlink(&fx.store, &dep_bundled.id, false).is_err());
    assert!(convert_copy_to_symlink(&fx.store, &dep_hub.id, false).is_err());
    assert!(convert_copy_to_symlink(&fx.store, &dep_div.id, false).is_err());

    // WSL UNC target MUST be refused by both single convert and bulk link_identical.
    let wsl_target = DeploymentTargetRecord {
        id: "hermes:wsl:openclaw".to_string(),
        kind: TargetKind::AgentInstance,
        agent_key: "hermes".to_string(),
        instance_key: Some("wsl:openclaw".to_string()),
        project_id: None,
        display_name: "Hermes (WSL openclaw)".to_string(),
        skills_dir: r"\\wsl.localhost\openclaw\home\openclaw\.hermes\skills".to_string(),
        disabled_dir: None,
        recursive_scan: true,
        sync_mode_override: Some("copy".to_string()),
        auto_link_identical: true,
        discovery_source: "wsl_probe".to_string(),
        enabled: true,
        hidden: false,
        created_at: now,
        updated_at: now,
    };
    fx.store.upsert_deployment_target(&wsl_target).unwrap();

    // Antigravity project_dir target MUST also be refused.
    let agy_root = fx.scratch.path().join("proj-agy").join(".agents").join("skills");
    let agy_target = fx.create_target(
        "project:p1:.agents/skills",
        TargetKind::ProjectDir,
        sync_engine::ANTIGRAVITY,
        &agy_root,
        Some("copy"),
        true,
    );
    let dep_agy = fx.deploy_copy("dep-agy", &s_nested, &agy_target, "foo");
    assert!(convert_copy_to_symlink(&fx.store, &dep_agy.id, false).is_err());

    // Bulk link_identical --dry-run (target_id = None -> processes auto_link_identical targets).
    let dry = link_identical_for_target(&fx.store, None, true).unwrap();
    assert!(dry.ok);
    assert!(dry.dry_run);
    assert_eq!(dry.linked.len(), 2, "expected creative/foo + taught/bar: {dry:?}");
    assert_eq!(dry.skipped_bundled_or_hub.len(), 2);
    assert_eq!(dry.skipped_diverged.len(), 1);
    assert_eq!(dry.skipped_unsupported_target.len(), 2, "WSL UNC + Antigravity project_dir");
    // Dry-run left disk and DB completely unchanged.
    assert!(fs::symlink_metadata(&dep_nested.target_path).unwrap().file_type().is_dir());
    assert!(!fs::symlink_metadata(&dep_nested.target_path).unwrap().file_type().is_symlink());
    assert_eq!(fx.store.list_target_entries(Some(&target.id)).unwrap().len(), 1);

    // Real bulk link_identical run matches dry-run parity!
    let real = link_identical_for_target(&fx.store, None, false).unwrap();
    assert!(real.ok);
    assert!(!real.dry_run);
    assert_eq!(real.linked.len(), dry.linked.len());
    assert_eq!(real.skipped_bundled_or_hub.len(), dry.skipped_bundled_or_hub.len());
    assert_eq!(real.skipped_diverged.len(), dry.skipped_diverged.len());
    assert_eq!(real.skipped_unsupported_target.len(), dry.skipped_unsupported_target.len());

    // creative/foo is now a symlink, deployed_tree_oid cleared, ref pruned.
    assert!(fs::symlink_metadata(&dep_nested.target_path).unwrap().file_type().is_symlink());
    let updated_nested = fx.store.get_deployment(&dep_nested.id).unwrap().unwrap();
    assert_eq!(updated_nested.mode, "symlink");
    assert_eq!(updated_nested.relative_path, "creative/foo");
    assert!(updated_nested.deployed_tree_oid.is_none());
    assert_eq!(
        classify_deployment_sync(&fx.store, &dep_nested.id).unwrap().state,
        TargetSyncState::LinkedInSync
    );
    let repo = git2::Repository::open_bare(central_repo::cache_dir().join("baselines.git")).unwrap();
    assert!(repo.find_reference(&format!("refs/deployments/{}", dep_nested.id)).is_err());

    // taught/bar is now a managed symlink deployment and its target_entries row was deleted.
    assert!(fs::symlink_metadata(&inbox_dir).unwrap().file_type().is_symlink());
    assert!(fx.store.list_target_entries(Some(&target.id)).unwrap().is_empty());
    let bar_deps = fx.store.list_deployments_for_skill(&s_inbox.id).unwrap();
    assert_eq!(bar_deps.len(), 1);
    assert_eq!(bar_deps[0].relative_path, "taught/bar");
    assert_eq!(bar_deps[0].mode, "symlink");
    assert!(entry.id == "entry-bar");

    // Bundled, Hub, and diverged remained untouched real directories!
    assert!(!fs::symlink_metadata(&dep_bundled.target_path).unwrap().file_type().is_symlink());
    assert!(!fs::symlink_metadata(&dep_hub.target_path).unwrap().file_type().is_symlink());
    assert!(!fs::symlink_metadata(&dep_div.target_path).unwrap().file_type().is_symlink());
}

#[test]
fn containment_rejects_traversal_and_outside_paths() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-escape", "escape", "local", &[("SKILL.md", "# ok\n")]);
    let target_root = fx.scratch.path().join("confined-target");
    let target = fx.create_target("t-esc", TargetKind::AgentInstance, "hermes", &target_root, Some("copy"), false);
    let outside = fx.scratch.path().join("outside-secret");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("SKILL.md"), "# outside\n").unwrap();

    let bad_dep = DeploymentRecord {
        id: "dep-bad".to_string(),
        skill_id: skill.id.clone(),
        target_id: target.id.clone(),
        relative_path: "../outside-secret".to_string(),
        target_path: outside.to_string_lossy().to_string(),
        mode: "copy".to_string(),
        enabled: true,
        status: "ok".to_string(),
        synced_at: None,
        last_error: None,
        source_hash: None,
        deployed_tree_oid: None,
    };
    let err = classify_deployment_sync_records(&bad_dep, &target, &skill).unwrap_err();
    assert!(
        format!("{err:#}").contains("forbidden segment")
            || format!("{err:#}").contains("escapes"),
        "{err:#}"
    );

    // Symlinked intermediate category ancestor escaping target.skills_dir must also be refused.
    let link_parent = target_root.join("linked-cat");
    let link_created = sync_engine::create_dir_link_only(
        &outside,
        &link_parent,
        sync_engine::LinkFallback::JunctionThenCopy,
    )
    .is_ok();
    if link_created {
        let escaped_target_path = link_parent.join("escape");
        let symlink_ancestor_dep = DeploymentRecord {
            id: "dep-sym-anc".to_string(),
            skill_id: skill.id.clone(),
            target_id: target.id.clone(),
            relative_path: "linked-cat/escape".to_string(),
            target_path: escaped_target_path.to_string_lossy().to_string(),
            mode: "copy".to_string(),
            enabled: true,
            status: "ok".to_string(),
            synced_at: None,
            last_error: None,
            source_hash: None,
            deployed_tree_oid: None,
        };
        let sym_err =
            classify_deployment_sync_records(&symlink_ancestor_dep, &target, &skill).unwrap_err();
        assert!(
            format!("{sym_err:#}").contains("is a symlink"),
            "{sym_err:#}"
        );
    }
}

#[test]
fn pull_and_commands_wrappers_enforce_central_exposure_and_gitignore_merge() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-cmd",
        "cmd-skill",
        "local",
        &[
            ("SKILL.md", "top\na\nb\nc\nbottom\n"),
            (".gitignore", "base.log\n"),
        ],
    );
    let target_root = fx.scratch.path().join("cmd-target");
    let target = fx.create_target("t-cmd", TargetKind::AgentInstance, "hermes", &target_root, Some("copy"), false);
    let dep = fx.deploy_copy("dep-cmd", &skill, &target, "cmd-skill");

    // Verify commands::target_sync::*_internal wrappers round-trip cleanly.
    let statuses = crate::commands::target_sync::classify_target_deployments_internal(&fx.store, &target.id).unwrap();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, TargetSyncState::InSync);

    // Central has a local-only ignored file; target removes `.gitignore` -> pull MUST refuse.
    let central_secret = PathBuf::from(&skill.central_path).join("base.log");
    fs::write(&central_secret, "private central log\n").unwrap();
    fs::remove_file(PathBuf::from(&dep.target_path).join(".gitignore")).unwrap();
    let pull_err = crate::commands::target_sync::pull_from_target_internal(&fx.store, &dep.id, true, false).unwrap_err();
    assert!(
        pull_err.message.contains("no backup holds") || pull_err.message.contains("ignore rules"),
        "{}",
        pull_err.message
    );
    assert_eq!(fs::read_to_string(&central_secret).unwrap(), "private central log\n");

    // Clean up local-only file and establish a shared multi-line `.gitignore` base.
    fs::remove_file(&central_secret).unwrap();
    fs::write(
        PathBuf::from(&skill.central_path).join(".gitignore"),
        "a\nb\nc\nd\ne\n",
    )
    .unwrap();
    crate::commands::target_sync::push_to_target_internal(&fx.store, &dep.id, true, false).unwrap();

    fs::write(
        PathBuf::from(&skill.central_path).join(".gitignore"),
        "a-lib\nb\nc\nd\ne\n",
    )
    .unwrap();
    fs::write(
        PathBuf::from(&dep.target_path).join(".gitignore"),
        "a\nb\nc\nd\ne-tgt\n",
    )
    .unwrap();

    // If a local-only file `e` exists in central, merging target's `e -> e-tgt`
    // would uncover it and MUST be refused!
    let central_ignored_e = PathBuf::from(&skill.central_path).join("e");
    fs::write(&central_ignored_e, "secret-e\n").unwrap();
    let expose_err =
        crate::commands::target_sync::merge_with_target_internal(&fx.store, &dep.id, None, None, false)
            .unwrap_err();
    assert!(
        expose_err.message.contains("no backup holds"),
        "{}",
        expose_err.message
    );
    fs::remove_file(&central_ignored_e).unwrap();

    let merged = crate::commands::target_sync::merge_with_target_internal(&fx.store, &dep.id, None, None, false).unwrap();
    assert!(matches!(merged, TargetMergeOutcome::Merged { .. }));
    assert_eq!(
        fs::read_to_string(PathBuf::from(&skill.central_path).join(".gitignore")).unwrap(),
        "a-lib\nb\nc\nd\ne-tgt\n"
    );
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep.target_path).join(".gitignore")).unwrap(),
        "a-lib\nb\nc\nd\ne-tgt\n"
    );

    // Convert to symlink via command wrapper succeeds now that both sides are InSync.
    let conv = crate::commands::target_sync::convert_copy_to_symlink_internal(&fx.store, &dep.id, false).unwrap();
    assert!(conv.changed);
    assert_eq!(conv.mode, "symlink");
}

#[path = "tests_r1.rs"]
mod tests_r1;

#[path = "tests_r2.rs"]
mod tests_r2;
