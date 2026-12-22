//! Post-Round-2 closed-list regression tests (`R2-02`..`R2-07`, `R2-10`, `R2-12`,
//! `R2-14`) reproducing the exact Round 2 reviewer boundary probes.

use super::*;
use crate::core::baseline;
use crate::core::central_repo;
use crate::core::scenario_service;
use crate::core::sync_engine;
use crate::core::target_registry::{self, OwnershipClass, TargetEntryRecord, TargetKind, UserDisposition};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// ── R2-02: Merge rollback moves aside before comparison & reports both restore results ──

#[test]
fn review_boundary_edit_between_rollback_check_and_set_aside() {
    let fx = Fixture::new();
    let base_text = "top\na\nb\nc\nd\nbottom\n";
    let skill = fx.create_skill("s-r202a", "r202a-skill", "local", &[("SKILL.md", base_text)]);
    let target_root = fx.scratch.path().join("hermes-r202a");
    let target = fx.create_target(
        "t-r202a",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-r202a", &skill, &target, "r202a-skill");

    let central_dir = PathBuf::from(&skill.central_path);
    let target_dir = PathBuf::from(&dep.target_path);
    fs::write(central_dir.join("SKILL.md"), "top-lib\na\nb\nc\nd\nbottom\n").unwrap();
    fs::write(target_dir.join("SKILL.md"), "top\na\nb\nc\nd\nbottom-tgt\n").unwrap();

    // Phase 2 aborts because target changes after Phase 1, while central looks
    // untouched during rollback's initial check, THEN an editor writes `late-note.txt`
    // into central RIGHT BEFORE rollback renames central aside (`R2-02`)!
    let _after_p1 = safety::on_after_central_publish(move |_c_dest, t_dest| {
        fs::write(t_dest.join("SKILL.md"), "CONCURRENT TARGET WRITE\n").unwrap();
    });
    let central_for_hook = central_dir.clone();
    let _before_aside = safety::on_before_rollback_set_aside(move |dest| {
        if dest == central_for_hook {
            fs::write(dest.join("late-note.txt"), "LATE USER EDIT MUST SURVIVE\n").unwrap();
        }
    });

    let err = merge_with_target(&fx.store, &dep.id, None, None, false).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("partial rollback") && msg.contains("preserved at"),
        "expected partial-rollback error with recovery path, got: {msg}"
    );
    assert!(
        !msg.contains("both library and target were left untouched"),
        "must NEVER claim both sides were left untouched when late edit was parked: {msg}"
    );

    // Central was restored to its pre-merge state, AND `late-note.txt` survived
    // inside `cache_dir()/merge-recovery/`!
    assert_eq!(
        fs::read_to_string(central_dir.join("SKILL.md")).unwrap(),
        "top-lib\na\nb\nc\nd\nbottom\n"
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("SKILL.md")).unwrap(),
        "CONCURRENT TARGET WRITE\n"
    );

    let recovery_dir = central_repo::cache_dir().join("merge-recovery");
    let recovered_dirs: Vec<PathBuf> = fs::read_dir(&recovery_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(
        recovered_dirs.len(),
        1,
        "expected exactly one parked recovery dir under {recovery_dir:?}"
    );
    assert_eq!(
        fs::read_to_string(recovered_dirs[0].join("late-note.txt")).unwrap(),
        "LATE USER EDIT MUST SURVIVE\n"
    );
    assert!(
        msg.contains(&recovered_dirs[0].to_string_lossy().to_string()),
        "error message must name exact recovery path {}: {msg}",
        recovered_dirs[0].display()
    );
}

#[test]
fn review_r2_merge_target_restore_failure_reported_independently_and_control() {
    let fx = Fixture::new();
    let base_text = "top\na\nb\nc\nd\nbottom\n";
    let skill = fx.create_skill("s-r202b", "r202b-skill", "local", &[("SKILL.md", base_text)]);
    let target_root = fx.scratch.path().join("hermes-r202b");
    let target = fx.create_target(
        "t-r202b",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-r202b", &skill, &target, "r202b-skill");

    let central_dir = PathBuf::from(&skill.central_path);
    let target_dir = PathBuf::from(&dep.target_path);
    fs::write(central_dir.join("SKILL.md"), "top-lib\na\nb\nc\nd\nbottom\n").unwrap();
    fs::write(target_dir.join("SKILL.md"), "top\na\nb\nc\nd\nbottom-tgt\n").unwrap();

    // 1. Untouched Phase-2 failure control: deleting only `target_staged` causes
    //    `rename(target_staged, target_dest)` to fail, and BOTH sides roll back cleanly.
    {
        let _hook = safety::on_before_target_place(|target_staged, _target_dest, _target_backup| {
            fs::remove_dir_all(target_staged).unwrap();
        });
        let err = merge_with_target(&fx.store, &dep.id, None, None, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("library and target rolled back"),
            "untouched control should confirm both sides rolled back: {msg}"
        );
    }
    assert_eq!(
        fs::read_to_string(central_dir.join("SKILL.md")).unwrap(),
        "top-lib\na\nb\nc\nd\nbottom\n"
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("SKILL.md")).unwrap(),
        "top\na\nb\nc\nd\nbottom-tgt\n"
    );

    // 2. Simulated target-restore rename failure: remove `target_staged` AND
    //    place a non-empty blocking directory at `target_dest` so restoring
    //    `target_backup -> target_dest` ALSO fails!
    {
        let _hook = safety::on_before_target_place(|target_staged, target_dest, _target_backup| {
            fs::remove_dir_all(target_staged).unwrap();
            fs::create_dir_all(target_dest).unwrap();
            fs::write(target_dest.join("blocker.txt"), "blocking restore\n").unwrap();
        });
        let err = merge_with_target(&fx.store, &dep.id, None, None, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            !msg.contains("library and target rolled back"),
            "must NEVER claim both sides rolled back when target restore failed: {msg}"
        );
        assert!(
            msg.contains("target restore failed") && msg.contains("target backup preserved at"),
            "must report target restore failure and parked backup path: {msg}"
        );
    }
    // Library was cleanly restored; target backup was parked in `merge-recovery`!
    assert_eq!(
        fs::read_to_string(central_dir.join("SKILL.md")).unwrap(),
        "top-lib\na\nb\nc\nd\nbottom\n"
    );
    let recovery_dir = central_repo::cache_dir().join("merge-recovery");
    let parked: Vec<PathBuf> = fs::read_dir(&recovery_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(parked.len(), 1);
    assert_eq!(
        fs::read_to_string(parked[0].join("SKILL.md")).unwrap(),
        "top\na\nb\nc\nd\nbottom-tgt\n"
    );
}

// ── R2-03: Volume-aware case-insensitivity (APFS + mixed-volume) & per-stage verify ──

#[test]
fn review_r2_posix_path_policy_on_insensitive_staging_returns_resolvable_conflict() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-r203", "r203-skill", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-r203");
    let target = fx.create_target(
        "t-r203",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-r203", &skill, &target, "r203-skill");

    let central_dir = PathBuf::from(&skill.central_path);
    let target_dir = PathBuf::from(&dep.target_path);

    // Library adds `Notes.md`, target independently adds `notes.md`.
    fs::write(central_dir.join("Notes.md"), "library notes\n").unwrap();
    fs::write(target_dir.join("notes.md"), "target notes\n").unwrap();

    // 1. Simulate mixed-volume: case-sensitive central cache (`false`), case-insensitive target (`true`)!
    let target_prefix = target_dir.to_string_lossy().to_string();
    {
        let target_prefix_clone = target_prefix.clone();
        let _ci_guard = target_registry::set_test_case_insensitive_override(move |p| {
            if p == target_prefix_clone {
                Some(true)
            } else {
                Some(false)
            }
        });

        // Both preview and apply MUST surface a resolvable conflict (NEVER "expected 3 file(s), found 2")!
        let preview = merge_with_target(&fx.store, &dep.id, None, None, true).unwrap();
        match preview {
            TargetMergeOutcome::Conflicts { conflicts, .. } => {
                assert_eq!(conflicts.len(), 1);
                assert!(conflicts[0].path.eq_ignore_ascii_case("notes.md"));
            }
            other => panic!("expected resolvable conflict in mixed-volume preview, got {other:?}"),
        }

        let apply_unresolved = merge_with_target(&fx.store, &dep.id, None, None, false).unwrap();
        assert!(matches!(
            apply_unresolved,
            TargetMergeOutcome::Conflicts { .. }
        ));

        // Resolving with KeepTarget succeeds and verifies BOTH destination stages cleanly.
        let resolved = merge_with_target(
            &fx.store,
            &dep.id,
            Some(vec![TargetFileResolution {
                path: "notes.md".to_string(),
                choice: TargetResolutionChoice::KeepTarget,
            }]),
            None,
            false,
        )
        .unwrap();
        assert!(matches!(resolved, TargetMergeOutcome::Merged { .. }));
        assert_eq!(
            fs::read_to_string(central_dir.join("notes.md")).unwrap(),
            "target notes\n"
        );
        assert_eq!(
            fs::read_to_string(target_dir.join("notes.md")).unwrap(),
            "target notes\n"
        );
    }

    // 2. Unicode NFC vs NFD alias collision on APFS-like insensitive policy produces a conflict!
    let base_tree = baseline::read_verified_deployment_tree(
        &dep.id,
        fx.store
            .get_deployment(&dep.id)
            .unwrap()
            .unwrap()
            .deployed_tree_oid
            .as_deref()
            .unwrap(),
    )
    .unwrap()
    .unwrap();
    let base_manifest = safety::manifest_from_tree_data(&base_tree);
    let mut center_obs = ObservedSkillDir::capture(&central_dir, None).unwrap();
    let mut target_obs = ObservedSkillDir::capture(&target_dir, None).unwrap();

    let nfc_name = "caf\u{00e9}.md".to_string();
    let nfd_name = "cafe\u{0301}.md".to_string();
    center_obs.managed_manifest.content.push(baseline::BaselineFile {
        path: nfc_name.clone(),
        sha256: baseline::folded_sha256(b"nfc bytes"),
    });
    center_obs.raw_files.insert(nfc_name, b"nfc bytes".to_vec());
    target_obs.managed_manifest.content.push(baseline::BaselineFile {
        path: nfd_name.clone(),
        sha256: baseline::folded_sha256(b"nfd bytes"),
    });
    target_obs.raw_files.insert(nfd_name, b"nfd bytes".to_vec());

    let plan = merge_plan::plan_target_merge(
        &base_tree,
        &base_manifest,
        &center_obs,
        &target_obs,
        true,
        false,
    )
    .unwrap();
    assert_eq!(
        plan.conflicts.len(),
        1,
        "Unicode NFC/NFD alias collision must produce a resolvable conflict"
    );

    // 3. Volume-aware helper never treats WSL UNC as case-insensitive and respects override on POSIX paths.
    assert!(!target_registry::dir_uses_case_insensitive_fs(
        r"\\wsl.localhost\StoppedDistro\home\user\.hermes\skills"
    ));
    {
        let _apfs_guard = target_registry::set_test_case_insensitive_override(|p| {
            p.starts_with("/Users/").then_some(true)
        });
        assert!(target_registry::dir_uses_case_insensitive_fs(
            "/Users/alice/.hermes/skills"
        ));
    }
}

// ── R2-04: Lock-serialized sweep_deployment_refs & missing-pin recovery ──

#[test]
fn review_r2_sweep_during_pin_does_not_roll_back_successful_push() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-r204a", "r204a-skill", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-r204a");
    let target = fx.create_target(
        "t-r204a",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-r204a", &skill, &target, "r204a-skill");

    // Edit central so `push_to_target` advances the ref and commits a new OID.
    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# v2 pushed\n").unwrap();

    let db_path = central_repo::base_dir().join("skills-manager.db");
    let sweep_handle: Arc<Mutex<Option<std::thread::JoinHandle<baseline::DeploymentRefSweepReport>>>> =
        Arc::new(Mutex::new(None));
    let sweep_handle_hook = Arc::clone(&sweep_handle);

    // Right between `CommittedRefPin::pin` and SQLite commit, launch a second-store
    // `sweep_deployment_refs_detailed` on another thread. Because `push_to_target`
    // holds `RepoLock` inside `TargetMutationLock` and sweep acquires `RepoLock`,
    // the sweep MUST wait until push finishes and MUST NOT roll back the new pin!
    {
        let _hook = safety::on_before_db_commit(move || {
            let db_for_thread = db_path.clone();
            let handle = std::thread::spawn(move || {
                let second_store = SkillStore::new(&db_for_thread).unwrap();
                baseline::sweep_deployment_refs_detailed(&second_store).unwrap()
            });
            // Give the sweep thread a brief head-start to block on `RepoLock`.
            std::thread::sleep(std::time::Duration::from_millis(80));
            *sweep_handle_hook.lock().unwrap() = Some(handle);
            Ok(())
        });
        let outcome = push_to_target(&fx.store, &dep.id, false, false).unwrap();
        assert!(outcome.changed);
    }

    let report = sweep_handle
        .lock()
        .unwrap()
        .take()
        .expect("hook should have spawned sweep thread")
        .join()
        .unwrap();
    assert_eq!(report.pruned, 0);
    assert!(report.irrecoverable.is_empty());

    let committed_oid = fx
        .store
        .get_deployment(&dep.id)
        .unwrap()
        .unwrap()
        .deployed_tree_oid
        .unwrap();
    let pinned_oid = baseline::pinned_deployment_tree_oid(&dep.id)
        .unwrap()
        .expect("deployment ref must remain pinned after concurrent sweep");
    assert_eq!(
        pinned_oid, committed_oid,
        "interleaved sweep must never undo push's committed deployment ref"
    );
}

#[test]
fn review_r2_sweep_repairs_absent_pin_after_reopen() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-r204b", "r204b-skill", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-r204b");
    let target = fx.create_target(
        "t-r204b",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-r204b", &skill, &target, "r204b-skill");
    let orig_oid = dep.deployed_tree_oid.clone().unwrap();

    // Delete ONLY `refs/deployments/<dep.id>` while the valid tree object remains in `baselines.git`.
    baseline::forget_deployment_tree(&dep.id);
    assert!(baseline::pinned_deployment_tree_oid(&dep.id).unwrap().is_none());

    // Edit the target directory so central != target before reopening and sweeping.
    fs::write(PathBuf::from(&dep.target_path).join("SKILL.md"), "# target edit\n").unwrap();

    // Reopen a fresh SkillStore and run sweep -> missing pin MUST be recreated from `orig_oid`!
    let fresh_store = SkillStore::new(&central_repo::base_dir().join("skills-manager.db")).unwrap();
    let report = baseline::sweep_deployment_refs_detailed(&fresh_store).unwrap();
    assert_eq!(report.repaired, 1, "sweep must recreate missing pin from valid tree object");
    assert!(report.irrecoverable.is_empty());
    assert_eq!(
        baseline::pinned_deployment_tree_oid(&dep.id).unwrap().as_deref(),
        Some(orig_oid.as_str())
    );

    // Classification now recognizes `TargetEdited` instead of `DivergedNoBase`!
    let refreshed_dep = fresh_store.get_deployment(&dep.id).unwrap().unwrap();
    let status = classify_deployment_sync_records(&refreshed_dep, &target, &skill).unwrap();
    assert_eq!(
        status.state,
        TargetSyncState::TargetEdited,
        "repaired pin must restore TargetEdited classification"
    );

    // Also verify irrecoverable OID reporting when DB points at a nonexistent Git object.
    let mut broken = refreshed_dep.clone();
    broken.deployed_tree_oid = Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string());
    fresh_store.upsert_deployment(&broken).unwrap();
    let broken_report = baseline::sweep_deployment_refs_detailed(&fresh_store).unwrap();
    assert_eq!(broken_report.irrecoverable, vec![dep.id.clone()]);
    assert!(
        fresh_store
            .get_deployment(&dep.id)
            .unwrap()
            .unwrap()
            .deployed_tree_oid
            .is_none(),
        "irrecoverable OID must be cleared from SQLite"
    );
}

// ── R2-05: Contended ref restoration failure is explicitly reported ──

#[test]
fn review_boundary_failed_ref_restore_is_reported() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-r205", "r205-skill", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-r205");
    let target = fx.create_target(
        "t-r205",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-r205", &skill, &target, "r205-skill");
    let orig_oid = dep.deployed_tree_oid.clone().unwrap();

    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# v2 lib\n").unwrap();

    let lock_file = central_repo::cache_dir()
        .join("baselines.git")
        .join("refs")
        .join("deployments")
        .join(format!("{}.lock", dep.id));
    let lock_for_hook = lock_file.clone();

    // After push advances the ref, contend the Git ref with a `.lock` file right
    // before SQLite commit fails -> ref restoration fails AND MUST be reported!
    {
        let _hook = safety::on_before_db_commit(move || {
            if let Some(parent) = lock_for_hook.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&lock_for_hook, "contended ref lock").unwrap();
            anyhow::bail!("simulated sqlite commit failure under ref contention");
        });
        let err = push_to_target(&fx.store, &dep.id, false, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("simulated sqlite commit failure under ref contention"),
            "primary DB error must be preserved: {msg}"
        );
        assert!(
            msg.contains("deployment ref rollback failed"),
            "ref-restoration failure must be reported explicitly instead of discarded: {msg}"
        );
    }

    // Target disk and SQLite row stayed rolled back at v1.
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep.target_path).join("SKILL.md")).unwrap(),
        "# v1\n"
    );
    assert_eq!(
        fx.store
            .get_deployment(&dep.id)
            .unwrap()
            .unwrap()
            .deployed_tree_oid
            .as_deref(),
        Some(orig_oid.as_str())
    );

    // Clean up `.lock` file and verify sweep reconciles the contended ref cleanly.
    let _ = fs::remove_file(&lock_file);
    let sweep = baseline::sweep_deployment_refs_detailed(&fx.store).unwrap();
    assert_eq!(sweep.repaired, 1);
    assert_eq!(
        baseline::pinned_deployment_tree_oid(&dep.id).unwrap().as_deref(),
        Some(orig_oid.as_str())
    );
}

// ── R2-06: Global copy & refresh fail closed on unavailable baseline store ──

#[test]
fn review_r2_global_copy_reports_snapshot_failure() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-r206", "r206-skill", "local", &[("SKILL.md", "# v1\n")]);

    let hermes_dir = fx.scratch.path().join("global-hermes-r206");
    fs::create_dir_all(&hermes_dir).unwrap();
    fx.store.set_setting("sync_mode", "copy").unwrap();
    fx.store
        .set_setting(
            "custom_tool_paths",
            &serde_json::json!({ "hermes": hermes_dir.to_string_lossy() }).to_string(),
        )
        .unwrap();

    // Corrupt/block `cache_dir()/baselines.git` by placing a regular file there.
    let base_store_path = central_repo::cache_dir().join("baselines.git");
    if base_store_path.exists() {
        fs::remove_dir_all(&base_store_path).unwrap();
    }
    fs::create_dir_all(base_store_path.parent().unwrap()).unwrap();
    fs::write(&base_store_path, "not a git repo").unwrap();

    // 1. `add_skills_to_tools` MUST fail explicitly and leave NO base-less copy on disk or in DB!
    let add_err = scenario_service::add_skills_to_tools(
        &fx.store,
        &[skill.id.clone()],
        &["hermes".to_string()],
    )
    .expect_err("add_skills_to_tools must fail when baseline snapshot fails");
    assert!(
        add_err.message.contains("Failed to deploy")
            || add_err.message.contains("snapshot")
            || add_err.message.contains("base store"),
        "unexpected error: {}",
        add_err.message
    );
    assert!(
        !hermes_dir.join("r206-skill").exists(),
        "failed snapshot must abort BEFORE swapping copy onto target"
    );
    assert!(
        fx.store.list_deployments_for_skill(&skill.id).unwrap().is_empty(),
        "no base-less deployment row may be persisted"
    );

    // 2. Restore `baselines.git`, deploy v1 cleanly, then block `baselines.git` again on refresh.
    fs::remove_file(&base_store_path).unwrap();
    let written = scenario_service::add_skills_to_tools(
        &fx.store,
        &[skill.id.clone()],
        &["hermes".to_string()],
    )
    .unwrap();
    assert!(written.contains(&(skill.id.clone(), "hermes".to_string())));

    let dep_v1 = fx
        .store
        .list_deployments_for_skill(&skill.id)
        .unwrap()
        .pop()
        .unwrap();
    let oid_v1 = dep_v1.deployed_tree_oid.clone().expect("v1 OID must be pinned");

    // Edit central to v2, then make `baselines.git` unavailable again.
    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# v2\n").unwrap();
    let mut updated_skill = skill.clone();
    updated_skill.content_hash =
        Some(content_hash::hash_directory(Path::new(&skill.central_path)).unwrap());
    fx.store.upsert_skill(&updated_skill).unwrap();

    fs::remove_dir_all(&base_store_path).unwrap();
    fs::write(&base_store_path, "broken again").unwrap();

    let refresh_err = scenario_service::refresh_from_library(
        &fx.store,
        &updated_skill,
        "hermes",
        Path::new(&dep_v1.target_path),
        sync_engine::SyncMode::Copy,
    )
    .expect_err("refresh_from_library must fail when baseline snapshot fails");
    assert!(
        refresh_err.message.contains("snapshot") || refresh_err.message.contains("base store"),
        "unexpected refresh error: {}",
        refresh_err.message
    );

    // Original v1 target copy and v1 OID must remain untouched (no stale-OID mismatch!).
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep_v1.target_path).join("SKILL.md")).unwrap(),
        "# v1\n"
    );
    assert_eq!(
        fx.store
            .get_deployment(&dep_v1.id)
            .unwrap()
            .unwrap()
            .deployed_tree_oid
            .as_deref(),
        Some(oid_v1.as_str())
    );
}

// ── R2-07: Conversion revalidates library inventory, protection metadata & inbox ownership ──

#[test]
fn review_r2_conversion_requires_both_observations() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-r207", "r207-skill", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-r207");
    let target = fx.create_target(
        "t-r207",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        true,
    );
    let dep = fx.deploy_copy("dep-r207", &skill, &target, "r207-skill");

    // 1. Single `convert_copy_to_symlink`: edit LIBRARY after authorization while target stays unchanged.
    {
        let _hook = safety::on_after_authorization(|central_dir, _target_dir| {
            fs::write(central_dir.join("SKILL.md"), "# mutated library after auth\n").unwrap();
        });
        let err = convert_copy_to_symlink(&fx.store, &dep.id, false).unwrap_err();
        assert!(
            format!("{err:#}").contains("library directory")
                && format!("{err:#}").contains("changed externally"),
            "single conversion must abort on library drift: {err:#}"
        );
    }
    assert_eq!(
        sync_engine::entry_kind(Path::new(&dep.target_path)).unwrap(),
        sync_engine::EntryKind::Other,
        "original target copy must be restored as a real directory"
    );
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep.target_path).join("SKILL.md")).unwrap(),
        "# v1\n"
    );

    // Sync target back to library so bulk Pass 1 authorizes conversion, then edit library again!
    fs::write(PathBuf::from(&dep.target_path).join("SKILL.md"), "# mutated library after auth\n")
        .unwrap();
    {
        let _hook = safety::on_after_authorization(|central_dir, _target_dir| {
            fs::write(central_dir.join("SKILL.md"), "# mutated library pass 1\n").unwrap();
        });
        let report = link_identical_for_target(&fx.store, Some(&target.id), false).unwrap();
        assert!(report.linked.is_empty());
        assert_eq!(report.failed.len(), 1);
    }
    assert_eq!(
        sync_engine::entry_kind(Path::new(&dep.target_path)).unwrap(),
        sync_engine::EntryKind::Other
    );
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep.target_path).join("SKILL.md")).unwrap(),
        "# mutated library after auth\n"
    );
}

#[test]
fn review_binding_bulk_rechecks_changed_inbox_ownership() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-r207b", "vendor-skill", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-r207b");
    let target = fx.create_target(
        "t-r207b",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        true,
    );

    let entry_dir = target_root.join("vendor-skill");
    fs::create_dir_all(&entry_dir).unwrap();
    fs::write(entry_dir.join("SKILL.md"), "# v1\n").unwrap();

    let now = chrono::Utc::now().timestamp_millis();
    let entry = TargetEntryRecord {
        id: "entry-r207b".to_string(),
        target_id: target.id.clone(),
        relative_path: "vendor-skill".to_string(),
        found_path: entry_dir.to_string_lossy().to_string(),
        frontmatter_name: Some("vendor-skill".to_string()),
        fingerprint: skill.content_hash.clone(),
        ownership_class: OwnershipClass::LibraryMatch,
        matched_skill_id: Some(skill.id.clone()),
        user_disposition: UserDisposition::Inbox,
        owner_hint: None,
        link_target: None,
        first_seen_at: now,
        last_seen_at: now,
    };
    fx.store.upsert_target_entry(&entry).unwrap();

    let db_path = central_repo::base_dir().join("skills-manager.db");
    let reclassified = TargetEntryRecord {
        ownership_class: OwnershipClass::VendorBundled,
        matched_skill_id: None,
        ..entry.clone()
    };

    // Simulate a second-store scan reclassifying the entry as `VendorBundled`
    // right before bulk link commits its promotion transaction (`R2-07`)!
    {
        let _hook = safety::on_before_db_commit(move || {
            let second = SkillStore::new(&db_path)?;
            second.upsert_target_entry(&reclassified)?;
            Ok(())
        });
        let report = link_identical_for_target(&fx.store, Some(&target.id), false).unwrap();
        assert!(!report.ok, "reclassified inbox entry must fail bulk link");
        assert!(report.linked.is_empty());
        assert_eq!(report.failed.len(), 1);
        assert!(
            report.failed[0]
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("ownership changed concurrently"),
            "unexpected failure reason: {:?}",
            report.failed[0].reason
        );
    }

    // Real vendor directory MUST be restored untouched on disk and stay VendorBundled in DB!
    assert_eq!(
        sync_engine::entry_kind(&entry_dir).unwrap(),
        sync_engine::EntryKind::Other
    );
    assert_eq!(fs::read_to_string(entry_dir.join("SKILL.md")).unwrap(), "# v1\n");
    let entries_after = fx.store.list_target_entries(Some(&target.id)).unwrap();
    assert_eq!(entries_after.len(), 1);
    assert_eq!(entries_after[0].ownership_class, OwnershipClass::VendorBundled);
    assert!(fx.store.list_deployments_for_target(&target.id).unwrap().is_empty());
}

// ── R2-10: Merge keeps previously-shipped newly-gitignored file in shared tree & sibling ──

#[test]
fn review_r2_merge_keeps_shipped_file_in_shared_tree() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-r210",
        "r210-skill",
        "local",
        &[("SKILL.md", "# base\n"), ("shipped.txt", "shipped v1\n")],
    );
    let target_root = fx.scratch.path().join("hermes-r210-a");
    let target = fx.create_target(
        "t-r210-a",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-r210-a", &skill, &target, "r210-skill");

    // Eligible clean sibling copy on a second target.
    let sib_root = fx.scratch.path().join("hermes-r210-b");
    let sib_target = fx.create_target(
        "t-r210-b",
        TargetKind::AgentInstance,
        "hermes",
        &sib_root,
        Some("copy"),
        false,
    );
    let sib_dep = fx.deploy_copy("dep-r210-b", &skill, &sib_target, "r210-skill");

    let central_dir = PathBuf::from(&skill.central_path);
    let target_dir = PathBuf::from(&dep.target_path);

    // Library adds `.gitignore` matching previously-shipped `shipped.txt` AND `private.txt` (keeping `shipped.txt`).
    fs::write(central_dir.join(".gitignore"), "shipped.txt\nprivate.txt\n").unwrap();
    // Target adds `other.txt` AND keeps an unshipped gitignored `private.txt` (local-only!).
    fs::write(target_dir.join("other.txt"), "from target\n").unwrap();
    fs::write(target_dir.join(".gitignore"), "private.txt\n").unwrap();
    fs::write(target_dir.join("private.txt"), "SECRET LOCAL ONLY\n").unwrap();

    // Note: both sides added `.gitignore` with different contents -> resolve by keeping library `.gitignore`.
    let merged = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: ".gitignore".to_string(),
            choice: TargetResolutionChoice::KeepLibrary,
        }]),
        None,
        false,
    )
    .unwrap();

    let (merged_oid, refreshed_siblings) = match merged {
        TargetMergeOutcome::Merged {
            deployed_tree_oid,
            refreshed_siblings,
            ..
        } => (deployed_tree_oid.expect("merged OID must exist"), refreshed_siblings),
        other => panic!("expected clean resolved merge, got {other:?}"),
    };

    // Verified Git tree MUST contain exact keys: `.gitignore`, `SKILL.md`, `other.txt`, `shipped.txt`
    // and MUST NOT contain `private.txt`!
    let tree = baseline::read_verified_deployment_tree(&dep.id, &merged_oid)
        .unwrap()
        .expect("verified merged tree must exist");
    let keys: Vec<&str> = tree.blobs.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![".gitignore", "SKILL.md", "other.txt", "shipped.txt"],
        "shipped.txt must stay in deployed_tree_oid while private.txt is excluded"
    );
    assert_eq!(tree.blobs["shipped.txt"].bytes, b"shipped v1\n");
    assert_eq!(tree.blobs["other.txt"].bytes, b"from target\n");

    // Target retained `private.txt` on disk!
    assert_eq!(
        fs::read_to_string(target_dir.join("private.txt")).unwrap(),
        "SECRET LOCAL ONLY\n"
    );

    // Eligible sibling received BOTH `shipped.txt` and `other.txt`, and pins the same OID!
    assert_eq!(refreshed_siblings, vec![sib_dep.target_path.clone()]);
    let sib_dir = PathBuf::from(&sib_dep.target_path);
    assert_eq!(fs::read_to_string(sib_dir.join("shipped.txt")).unwrap(), "shipped v1\n");
    assert_eq!(fs::read_to_string(sib_dir.join("other.txt")).unwrap(), "from target\n");
    assert!(!sib_dir.join("private.txt").exists());
    assert_eq!(
        fx.store
            .get_deployment(&sib_dep.id)
            .unwrap()
            .unwrap()
            .deployed_tree_oid
            .as_deref(),
        Some(merged_oid.as_str())
    );
}

#[test]
fn signoff_sweep_preserves_valid_oid_on_transient_ref_lock_contention() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-r204c", "r204c-skill", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-r204c");
    let target = fx.create_target(
        "t-r204c",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-r204c", &skill, &target, "r204c-skill");
    let orig_oid = dep.deployed_tree_oid.clone().unwrap();

    // Remove the ref while keeping the valid tree object in `baselines.git`,
    // then hold a `.lock` file to simulate transient libgit2 ref contention (`R2-04`).
    baseline::forget_deployment_tree(&dep.id);
    assert!(baseline::pinned_deployment_tree_oid(&dep.id).unwrap().is_none());

    let lock_path = central_repo::cache_dir()
        .join("baselines.git")
        .join("refs")
        .join("deployments")
        .join(format!("{}.lock", dep.id));
    fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    fs::write(&lock_path, "locked").unwrap();

    let err = baseline::sweep_deployment_refs_detailed(&fx.store)
        .expect_err("transient ref lock contention during pin repair must return Err");
    assert!(
        err.to_string().contains(&dep.id),
        "sweep error should identify deployment {}: {err:#}",
        dep.id
    );
    assert_eq!(
        fx.store
            .get_deployment(&dep.id)
            .unwrap()
            .unwrap()
            .deployed_tree_oid
            .as_deref(),
        Some(orig_oid.as_str()),
        "valid recorded deployed_tree_oid must NOT be cleared on transient ref write failure"
    );

    // Once contention clears, a subsequent sweep repairs the missing pin cleanly.
    fs::remove_file(&lock_path).unwrap();
    let report = baseline::sweep_deployment_refs_detailed(&fx.store).unwrap();
    assert_eq!(report.repaired, 1);
    assert_eq!(report.pruned, 0);
    assert!(report.irrecoverable.is_empty());
    assert_eq!(
        baseline::pinned_deployment_tree_oid(&dep.id).unwrap().as_deref(),
        Some(orig_oid.as_str())
    );
    assert_eq!(
        fx.store
            .get_deployment(&dep.id)
            .unwrap()
            .unwrap()
            .deployed_tree_oid
            .as_deref(),
        Some(orig_oid.as_str())
    );
}

// ── R2-12: Unix permission mode computation (all OS) & physical publication (Unix) ──

#[test]
fn review_r2_unix_mode_computation_preserves_restrictive_permissions() {
    // Unchanged executable status: exact observed bits preserved verbatim (including asymmetric modes).
    assert_eq!(safety::compute_file_unix_mode(Some(0o600), false), 0o600);
    assert_eq!(safety::compute_file_unix_mode(Some(0o640), false), 0o640);
    assert_eq!(safety::compute_file_unix_mode(Some(0o700), true), 0o700);
    assert_eq!(safety::compute_file_unix_mode(Some(0o744), true), 0o744);
    assert_eq!(safety::compute_file_unix_mode(Some(0o750), true), 0o750);
    assert_eq!(safety::compute_file_unix_mode(Some(0o711), true), 0o711);

    // Executable status toggled: derive or strip execute bits without widening unread scopes.
    assert_eq!(safety::compute_file_unix_mode(Some(0o600), true), 0o700);
    assert_eq!(safety::compute_file_unix_mode(Some(0o640), true), 0o750);
    assert_eq!(safety::compute_file_unix_mode(Some(0o700), false), 0o600);
    assert_eq!(safety::compute_file_unix_mode(Some(0o744), false), 0o644);

    // No observed source mode: fall back to standard defaults.
    assert_eq!(safety::compute_file_unix_mode(None, false), 0o644);
    assert_eq!(safety::compute_file_unix_mode(None, true), 0o755);
}

#[cfg(unix)]
#[test]
fn review_r2_unix_publication_preserves_0600_and_0700_modes() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-r212",
        "r212-skill",
        "local",
        &[
            ("SKILL.md", "# v1\n"),
            ("secret.conf", "token=1\n"),
            ("run.sh", "#!/bin/sh\necho ok\n"),
            ("owner-exec.sh", "#!/bin/sh\necho owner\n"),
        ],
    );
    let central_dir = PathBuf::from(&skill.central_path);
    fs::set_permissions(central_dir.join("secret.conf"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(central_dir.join("run.sh"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        central_dir.join("owner-exec.sh"),
        fs::Permissions::from_mode(0o744),
    )
    .unwrap();

    let target_root = fx.scratch.path().join("hermes-r212");
    let target = fx.create_target(
        "t-r212",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-r212", &skill, &target, "r212-skill");
    let target_dir = PathBuf::from(&dep.target_path);

    // Push library update -> target MUST preserve 0600, 0700, and asymmetric 0744 verbatim!
    fs::write(central_dir.join("secret.conf"), "token=2\n").unwrap();
    fs::set_permissions(central_dir.join("secret.conf"), fs::Permissions::from_mode(0o600)).unwrap();
    push_to_target(&fx.store, &dep.id, false, false).unwrap();

    assert_eq!(
        fs::metadata(target_dir.join("secret.conf")).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(target_dir.join("run.sh")).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(target_dir.join("owner-exec.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o744
    );

    // Pull target update -> central MUST preserve 0600, 0700, and asymmetric 0744 verbatim!
    fs::write(target_dir.join("run.sh"), "#!/bin/sh\necho v2\n").unwrap();
    fs::set_permissions(target_dir.join("run.sh"), fs::Permissions::from_mode(0o700)).unwrap();
    pull_from_target(&fx.store, &dep.id, false, false).unwrap();

    assert_eq!(
        fs::metadata(central_dir.join("secret.conf")).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(central_dir.join("run.sh")).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(central_dir.join("owner-exec.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o744
    );
}

#[cfg(unix)]
#[test]
fn signoff_unix_preview_tempdirs_are_owner_only_0700() {
    use std::os::unix::fs::PermissionsExt;

    let staged = safety::StagedTargetSync::new_preview_temp().unwrap();
    assert_eq!(
        fs::metadata(&staged.root).unwrap().permissions().mode() & 0o777,
        0o700,
        "preview staging tempdir must have 0700 permissions on Unix"
    );

    let private_dir =
        crate::core::skill_store::create_private_tempdir("skills-manager-ro-test-").unwrap();
    assert_eq!(
        fs::metadata(private_dir.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "read-only snapshot tempdir helper must have 0700 permissions on Unix"
    );
}

#[test]
fn validated_target_path_accepts_canonical_root_alias_and_rejects_parent_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let real_parent = tmp.path().join("real-parent");
    let skills_dir = real_parent.join("profile-skills");
    let leaf = skills_dir.join("cat/alpha");
    fs::create_dir_all(&leaf).unwrap();

    let canon_skills_dir = dunce::canonicalize(&skills_dir).unwrap();
    let target = DeploymentTargetRecord {
        id: "instance:hermes:profile:alias-test".to_string(),
        kind: TargetKind::AgentInstance,
        agent_key: "hermes".to_string(),
        instance_key: Some("profile:alias-test".to_string()),
        project_id: None,
        display_name: "Hermes (Alias)".to_string(),
        skills_dir: canon_skills_dir.to_string_lossy().into_owned(),
        disabled_dir: None,
        recursive_scan: true,
        sync_mode_override: Some("copy".to_string()),
        auto_link_identical: false,
        discovery_source: "manual".to_string(),
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 1,
    };

    // Reject `..` parent traversal even when it resolves back inside skills_dir,
    // both on the lexical fast path and on the canonicalization fallback path.
    let parent_escape_inside = format!(
        "{}/cat/../cat/alpha",
        canon_skills_dir.to_string_lossy()
    );
    let err_inside = safety::validated_target_path(&target, "cat/alpha", &parent_escape_inside)
        .expect_err(".. segments inside skills_dir must never bypass target containment");
    assert!(
        err_inside.to_string().contains("does not match relative_path"),
        "unexpected error: {err_inside:#}"
    );

    let parent_escape_outside = format!(
        "{}/../profile-skills/cat/alpha",
        canon_skills_dir.to_string_lossy()
    );
    let err_outside = safety::validated_target_path(&target, "cat/alpha", &parent_escape_outside)
        .expect_err(".. segments in canonicalization fallback must never bypass target containment");
    assert!(
        err_outside.to_string().contains("does not match relative_path")
            || err_outside.to_string().contains("escapes target skills_dir"),
        "unexpected error: {err_outside:#}"
    );

    // Redirected symlink/junction ancestor above `skills_dir` MUST be rejected
    // top-down without probing any descendant path beneath it (`CODEX-W3-10`).
    let alias_parent = tmp.path().join("alias-parent");
    #[cfg(windows)]
    let alias_ok = junction::create(&real_parent, &alias_parent).is_ok();
    #[cfg(unix)]
    let alias_ok = std::os::unix::fs::symlink(&real_parent, &alias_parent).is_ok();

    if alias_ok {
        let _ = safety::take_fs_probes();
        let alias_existing = alias_parent.join("profile-skills/cat/alpha");
        let err_alias = safety::validated_target_path(
            &target,
            "cat/alpha",
            &alias_existing.to_string_lossy(),
        )
        .expect_err("redirected symlink/junction ancestor must be rejected");
        assert!(
            err_alias.to_string().contains("escapes target skills_dir"),
            "unexpected error: {err_alias:#}"
        );
        let probes = safety::take_fs_probes();
        assert!(
            !probes.iter().any(|p| {
                let s = p.to_string_lossy();
                s.contains("profile-skills") || s.contains("alpha")
            }),
            "top-down ancestor check must stop at the redirected link without probing descendants: {probes:?}"
        );
    }
}

#[cfg(windows)]
fn windows_short_path(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let needed = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u16; needed as usize];
    let written = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
            wide.as_ptr(),
            buf.as_mut_ptr(),
            needed,
        )
    };
    if written == 0 || written >= needed {
        return None;
    }
    buf.truncate(written as usize);
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buf)))
}

#[test]
fn validated_target_path_scoped_fallback_zero_probes_on_mismatched_roots_and_genuine_8_3() {
    let tmp = tempfile::tempdir().unwrap();
    let long_parent = tmp.path().join("very-long-directory-name-for-8-3-alias");
    let skills_dir = long_parent.join("profile-skills");
    let leaf = skills_dir.join("cat/alpha");
    fs::create_dir_all(&leaf).unwrap();

    let canon_skills_dir = dunce::canonicalize(&skills_dir).unwrap();
    let target = DeploymentTargetRecord {
        id: "instance:hermes:profile:scope-83".to_string(),
        kind: TargetKind::AgentInstance,
        agent_key: "hermes".to_string(),
        instance_key: Some("profile:scope-83".to_string()),
        project_id: None,
        display_name: "Hermes (Scope83)".to_string(),
        skills_dir: canon_skills_dir.to_string_lossy().into_owned(),
        disabled_dir: None,
        recursive_scan: true,
        sync_mode_override: Some("copy".to_string()),
        auto_link_identical: false,
        discovery_source: "manual".to_string(),
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 1,
    };

    // 1. Mismatched drive letter, disconnected network UNC share (standard & verbatim),
    //    and stopped WSL UNC MUST fail purely lexically with ZERO filesystem probes (`CODEX-W3-10`).
    let other_drive = if target.skills_dir.to_ascii_uppercase().starts_with("D:") {
        r"C:\other-root\profile-skills\cat\alpha"
    } else {
        r"D:\other-root\profile-skills\cat\alpha"
    };
    for rejected in [
        other_drive,
        r"\\disconnected-server\share\profile-skills\cat\alpha",
        r"\\?\UNC\disconnected-server\share\profile-skills\cat\alpha",
        r"//disconnected-server/share/profile-skills/cat/alpha",
        r"\\wsl.localhost\stopped\home\user\.hermes\skills\cat\alpha",
    ] {
        let _ = safety::take_fs_probes();
        let err = safety::validated_target_path(&target, "cat/alpha", rejected)
            .expect_err("incompatible root must be refused");
        assert!(
            err.to_string().contains("escapes target skills_dir"),
            "unexpected error for {rejected}: {err:#}"
        );
        let probes = safety::take_fs_probes();
        assert!(
            probes.is_empty(),
            "zero FS probes allowed for mismatched root {rejected}, saw: {probes:?}"
        );
    }

    // 2. Genuine Windows 8.3 short-path alias (when supported by the test volume)
    //    must pass for both existing and missing leaves.
    #[cfg(windows)]
    if let Some(short_root) = windows_short_path(&canon_skills_dir) {
        let short_root_str = short_root.to_string_lossy().into_owned();
        if !short_root_str.eq_ignore_ascii_case(&target.skills_dir) {
            let existing = format!(r"{short_root_str}\cat\alpha");
            let resolved = safety::validated_target_path(&target, "cat/alpha", &existing)
                .expect("genuine 8.3 short-path alias of existing leaf must pass");
            assert_eq!(resolved, canon_skills_dir.join("cat").join("alpha"));

            let missing = format!(r"{short_root_str}\cat\future-skill");
            let resolved_missing =
                safety::validated_target_path(&target, "cat/future-skill", &missing)
                    .expect("genuine 8.3 short-path alias of missing leaf must pass");
            assert_eq!(
                resolved_missing,
                canon_skills_dir.join("cat").join("future-skill")
            );
        }
    }
}

#[test]
fn merge_with_target_witness_detects_drift_without_writes_and_keeps_full_conflicts() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-witness",
        "witness-skill",
        "local",
        &[
            ("SKILL.md", "top\nbase-line\nbottom\n"),
            ("extra.txt", "extra-base\n"),
            ("asset.bin", "plain-base\n"),
        ],
    );
    let target_root = fx.scratch.path().join("hermes-witness");
    let target = fx.create_target(
        "t-witness",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-witness", &skill, &target, "witness-skill");

    let central_dir = PathBuf::from(&skill.central_path);
    let target_dir = PathBuf::from(&dep.target_path);

    // Create a conflict on `SKILL.md`.
    fs::write(central_dir.join("SKILL.md"), "top\nlib-v1\nbottom\n").unwrap();
    fs::write(target_dir.join("SKILL.md"), "top\ntgt-v1\nbottom\n").unwrap();

    let preview = merge_with_target(&fx.store, &dep.id, None, None, true).unwrap();
    let witness_v1 = match preview {
        TargetMergeOutcome::Conflicts {
            merge_witness,
            witness_stale,
            conflicts,
            ..
        } => {
            assert!(!merge_witness.is_empty());
            assert!(!witness_stale);
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0].path, "SKILL.md");
            merge_witness
        }
        other => panic!("expected Conflicts preview, got {other:?}"),
    };

    // Case 1: Same-path edit on target between preview and Apply -> zero disk writes, witness_stale == true.
    fs::write(target_dir.join("SKILL.md"), "top\ntgt-v2-unseen\nbottom\n").unwrap();
    let stale_edit = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "SKILL.md".to_string(),
            choice: TargetResolutionChoice::KeepLibrary,
        }]),
        Some(&witness_v1),
        false,
    )
    .unwrap();
    let witness_v2 = match stale_edit {
        TargetMergeOutcome::Conflicts {
            merge_witness,
            witness_stale,
            conflicts,
            ..
        } => {
            assert!(witness_stale, "same-path edit must trip witness_stale");
            assert_ne!(merge_witness, witness_v1);
            assert_eq!(conflicts.len(), 1);
            assert_eq!(
                conflicts[0].target_content.as_deref(),
                Some("top\ntgt-v2-unseen\nbottom\n")
            );
            merge_witness
        }
        other => panic!("expected stale Conflicts, got {other:?}"),
    };
    assert_eq!(
        fs::read_to_string(target_dir.join("SKILL.md")).unwrap(),
        "top\ntgt-v2-unseen\nbottom\n",
        "stale witness must perform ZERO disk writes"
    );

    // Case 2: Deletion on target between preview and Apply -> zero disk writes, witness_stale == true.
    fs::remove_file(target_dir.join("SKILL.md")).unwrap();
    let stale_delete = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "SKILL.md".to_string(),
            choice: TargetResolutionChoice::KeepLibrary,
        }]),
        Some(&witness_v2),
        false,
    )
    .unwrap();
    let witness_v3 = match stale_delete {
        TargetMergeOutcome::Conflicts {
            merge_witness,
            witness_stale,
            conflicts,
            ..
        } => {
            assert!(witness_stale, "deletion must trip witness_stale");
            assert_eq!(conflicts.len(), 1);
            assert!(conflicts[0].library_present);
            assert!(!conflicts[0].target_present);
            merge_witness
        }
        other => panic!("expected stale Conflicts on deletion, got {other:?}"),
    };
    assert!(
        !target_dir.join("SKILL.md").exists(),
        "stale witness on deletion must perform ZERO disk writes"
    );

    // Case 3: Binary replacement between preview and Apply -> zero disk writes, witness_stale == true.
    fs::write(target_dir.join("SKILL.md"), b"\x00\x01\x02BIN").unwrap();
    let stale_bin = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "SKILL.md".to_string(),
            choice: TargetResolutionChoice::KeepLibrary,
        }]),
        Some(&witness_v3),
        false,
    )
    .unwrap();
    let witness_v4 = match stale_bin {
        TargetMergeOutcome::Conflicts {
            merge_witness,
            witness_stale,
            conflicts,
            ..
        } => {
            assert!(witness_stale, "binary replacement must trip witness_stale");
            assert!(conflicts[0].is_binary);
            merge_witness
        }
        other => panic!("expected stale Conflicts on binary replacement, got {other:?}"),
    };
    assert_eq!(
        fs::read(target_dir.join("SKILL.md")).unwrap(),
        b"\x00\x01\x02BIN"
    );

    // Case 4: Newly conflicted second path (`extra.txt`) appears -> zero disk writes, FULL conflict list returned.
    fs::write(central_dir.join("extra.txt"), "extra-lib\n").unwrap();
    fs::write(target_dir.join("extra.txt"), "extra-tgt\n").unwrap();
    let stale_second = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "SKILL.md".to_string(),
            choice: TargetResolutionChoice::KeepLibrary,
        }]),
        Some(&witness_v4),
        false,
    )
    .unwrap();
    let witness_v5 = match stale_second {
        TargetMergeOutcome::Conflicts {
            merge_witness,
            witness_stale,
            conflicts,
            ..
        } => {
            assert!(witness_stale, "new second conflict must trip witness_stale");
            let paths: Vec<&str> = conflicts.iter().map(|c| c.path.as_str()).collect();
            assert!(paths.contains(&"SKILL.md") && paths.contains(&"extra.txt"), "{paths:?}");
            merge_witness
        }
        other => panic!("expected stale Conflicts with both paths, got {other:?}"),
    };

    // Partial resolution with matching witness returns FULL conflict list (not just unresolved) and witness_stale == false.
    let partial = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "SKILL.md".to_string(),
            choice: TargetResolutionChoice::KeepLibrary,
        }]),
        Some(&witness_v5),
        false,
    )
    .unwrap();
    match partial {
        TargetMergeOutcome::Conflicts {
            merge_witness,
            witness_stale,
            conflicts,
            ..
        } => {
            assert!(!witness_stale);
            assert_eq!(merge_witness, witness_v5);
            assert_eq!(
                conflicts.len(),
                2,
                "partial resolution must return the complete conflict list"
            );
        }
        other => panic!("expected Conflicts for partial resolution, got {other:?}"),
    }

    // Applying full resolutions with fresh witness succeeds cleanly!
    let applied = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![
            TargetFileResolution {
                path: "SKILL.md".to_string(),
                choice: TargetResolutionChoice::KeepLibrary,
            },
            TargetFileResolution {
                path: "extra.txt".to_string(),
                choice: TargetResolutionChoice::KeepTarget,
            },
        ]),
        Some(&witness_v5),
        false,
    )
    .unwrap();
    assert!(matches!(applied, TargetMergeOutcome::Merged { .. }));
    assert_eq!(
        fs::read_to_string(target_dir.join("SKILL.md")).unwrap(),
        "top\nlib-v1\nbottom\n"
    );
    assert_eq!(
        fs::read_to_string(central_dir.join("extra.txt")).unwrap(),
        "extra-tgt\n"
    );
}

#[test]
fn merge_with_target_binary_modify_vs_delete_both_directions_presence_and_wording() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-bindel",
        "bindel-skill",
        "local",
        &[("SKILL.md", "# bindel\n")],
    );
    let central_dir = PathBuf::from(&skill.central_path);
    fs::write(central_dir.join("icon.bin"), b"\x89PNG\x00base").unwrap();

    let target_root = fx.scratch.path().join("hermes-bindel");
    let target = fx.create_target(
        "t-bindel",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-bindel", &skill, &target, "bindel-skill");
    let target_dir = PathBuf::from(&dep.target_path);

    // Direction 1: Modified binary in library, deleted in target.
    fs::write(central_dir.join("icon.bin"), b"\x89PNG\x00lib-new").unwrap();
    fs::remove_file(target_dir.join("icon.bin")).unwrap();

    let preview1 = merge_with_target(&fx.store, &dep.id, None, None, true).unwrap();
    let witness1 = match preview1 {
        TargetMergeOutcome::Conflicts {
            merge_witness,
            conflicts,
            ..
        } => {
            assert_eq!(conflicts.len(), 1);
            let c = &conflicts[0];
            assert!(c.is_binary);
            assert!(c.base_present);
            assert!(c.library_present);
            assert!(!c.target_present);
            assert!(c.library_content.is_none() && c.target_content.is_none());
            assert!(
                c.description.contains("library") && c.description.contains("target"),
                "description must use library/target wording: {}",
                c.description
            );
            assert!(
                !c.description.contains("upstream") && !c.description.contains("locally"),
                "description must never leak upstream/locally wording: {}",
                c.description
            );
            merge_witness
        }
        other => panic!("expected Conflicts for dir 1, got {other:?}"),
    };

    // Choosing KeepTarget accepts the deletion on both sides.
    let resolved1 = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "icon.bin".to_string(),
            choice: TargetResolutionChoice::KeepTarget,
        }]),
        Some(&witness1),
        false,
    )
    .unwrap();
    assert!(matches!(resolved1, TargetMergeOutcome::Merged { .. }));
    assert!(!central_dir.join("icon.bin").exists());
    assert!(!target_dir.join("icon.bin").exists());

    // Re-seed binary base and push so both sides have `icon.bin` again.
    fs::write(central_dir.join("icon.bin"), b"\x89PNG\x00base2").unwrap();
    push_to_target(&fx.store, &dep.id, false, false).unwrap();

    // Direction 2: Deleted in library, modified binary in target.
    fs::remove_file(central_dir.join("icon.bin")).unwrap();
    fs::write(target_dir.join("icon.bin"), b"\x89PNG\x00tgt-new").unwrap();

    let preview2 = merge_with_target(&fx.store, &dep.id, None, None, true).unwrap();
    let witness2 = match preview2 {
        TargetMergeOutcome::Conflicts {
            merge_witness,
            conflicts,
            ..
        } => {
            assert_eq!(conflicts.len(), 1);
            let c = &conflicts[0];
            assert!(c.is_binary);
            assert!(c.base_present);
            assert!(!c.library_present);
            assert!(c.target_present);
            assert!(
                c.description.contains("library") && c.description.contains("target"),
                "description must use library/target wording: {}",
                c.description
            );
            assert!(
                !c.description.contains("upstream") && !c.description.contains("locally"),
                "description must never leak upstream/locally wording: {}",
                c.description
            );
            merge_witness
        }
        other => panic!("expected Conflicts for dir 2, got {other:?}"),
    };

    // Choosing KeepTarget preserves the binary on both sides.
    let resolved2 = merge_with_target(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "icon.bin".to_string(),
            choice: TargetResolutionChoice::KeepTarget,
        }]),
        Some(&witness2),
        false,
    )
    .unwrap();
    assert!(matches!(resolved2, TargetMergeOutcome::Merged { .. }));
    assert_eq!(fs::read(central_dir.join("icon.bin")).unwrap(), b"\x89PNG\x00tgt-new");
    assert_eq!(fs::read(target_dir.join("icon.bin")).unwrap(), b"\x89PNG\x00tgt-new");
}

#[test]
fn target_entry_or_deployment_diff_covers_deployment_inbox_binary_and_stopped_wsl() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-diff",
        "diff-skill",
        "local",
        &[
            ("SKILL.md", "line1\nline2\n"),
            ("only-lib.txt", "from lib\n"),
            (".gitignore", "local.secret\n"),
        ],
    );
    let target_root = fx.scratch.path().join("hermes-diff");
    let target = fx.create_target(
        "t-diff",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-diff", &skill, &target, "diff-skill");
    let target_dir = PathBuf::from(&dep.target_path);

    fs::write(target_dir.join("SKILL.md"), "line1\nline2-edited\n").unwrap();
    fs::remove_file(target_dir.join("only-lib.txt")).unwrap();
    fs::write(target_dir.join("added.bin"), b"\x00\x01\x02").unwrap();
    fs::write(target_dir.join("local.secret"), "must stay excluded\n").unwrap();

    let dep_diff =
        get_target_entry_or_deployment_diff(&fx.store, Some(&dep.id), None).unwrap();
    assert_eq!(dep_diff.deployment_id.as_deref(), Some(dep.id.as_str()));
    assert_eq!(dep_diff.state, Some(TargetSyncState::TargetEdited));
    assert!(
        !dep_diff.files.iter().any(|f| f.path == "local.secret"),
        "gitignored local-only files must stay excluded from managed diff"
    );
    let md = dep_diff.files.iter().find(|f| f.path == "SKILL.md").unwrap();
    assert_eq!(md.status, "modified");
    assert_eq!(md.content_kind, "text");
    assert!(md.unified_diff.as_deref().unwrap_or("").contains("+line2-edited"));
    let removed = dep_diff
        .files
        .iter()
        .find(|f| f.path == "only-lib.txt")
        .unwrap();
    assert_eq!(removed.status, "removed");
    assert!(removed.library_present && !removed.target_present);
    let bin = dep_diff.files.iter().find(|f| f.path == "added.bin").unwrap();
    assert_eq!(bin.status, "added");
    assert_eq!(bin.content_kind, "binary");
    assert!(bin.unified_diff.is_none());

    // Unmanaged `library_diverged` inbox entry diff.
    let unmanaged_dir = target_root.join("unmanaged-diff-copy");
    fs::create_dir_all(&unmanaged_dir).unwrap();
    fs::write(unmanaged_dir.join("SKILL.md"), "line1\nunmanaged-edit\n").unwrap();
    let entry = crate::core::target_registry::TargetEntryRecord {
        id: "entry-diff-1".to_string(),
        target_id: target.id.clone(),
        relative_path: "unmanaged-diff-copy".to_string(),
        found_path: unmanaged_dir.to_string_lossy().to_string(),
        frontmatter_name: Some("diff-skill".to_string()),
        fingerprint: None,
        ownership_class: OwnershipClass::LibraryDiverged,
        matched_skill_id: Some(skill.id.clone()),
        user_disposition: UserDisposition::Inbox,
        owner_hint: None,
        link_target: None,
        first_seen_at: 1,
        last_seen_at: 1,
    };
    fx.store.upsert_target_entry(&entry).unwrap();

    let inbox_diff =
        get_target_entry_or_deployment_diff(&fx.store, None, Some(&entry.id)).unwrap();
    assert_eq!(inbox_diff.inbox_entry_id.as_deref(), Some("entry-diff-1"));
    assert!(inbox_diff
        .files
        .iter()
        .any(|f| f.path == "SKILL.md" && f.unified_diff.as_deref().unwrap_or("").contains("+unmanaged-edit")));

    // Stopped WSL distro MUST refuse lexically without touching disk!
    struct ResetWsl;
    impl Drop for ResetWsl {
        fn drop(&mut self) {
            hermes_profiles::set_test_running_wsl_distros(None);
        }
    }
    hermes_profiles::set_test_running_wsl_distros(Some(vec![]));
    let _wsl_guard = ResetWsl;
    let wsl_target = DeploymentTargetRecord {
        id: "instance:hermes:wsl:stopped:diff".to_string(),
        kind: TargetKind::AgentInstance,
        agent_key: "hermes".to_string(),
        instance_key: Some("wsl:stopped".to_string()),
        project_id: None,
        display_name: "Hermes (WSL stopped)".to_string(),
        skills_dir: r"\\wsl.localhost\stopped\home\u\.hermes\skills".to_string(),
        disabled_dir: None,
        recursive_scan: true,
        sync_mode_override: Some("copy".to_string()),
        auto_link_identical: false,
        discovery_source: "manual".to_string(),
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 1,
    };
    fx.store.upsert_deployment_target(&wsl_target).unwrap();
    let wsl_entry = crate::core::target_registry::TargetEntryRecord {
        id: "entry-wsl-stopped".to_string(),
        target_id: wsl_target.id.clone(),
        relative_path: "diff-skill".to_string(),
        found_path: r"\\wsl.localhost\stopped\home\u\.hermes\skills\diff-skill".to_string(),
        frontmatter_name: Some("diff-skill".to_string()),
        fingerprint: None,
        ownership_class: OwnershipClass::LibraryDiverged,
        matched_skill_id: Some(skill.id.clone()),
        user_disposition: UserDisposition::Inbox,
        owner_hint: None,
        link_target: None,
        first_seen_at: 1,
        last_seen_at: 1,
    };
    fx.store.upsert_target_entry(&wsl_entry).unwrap();

    let _ = safety::take_fs_probes();
    let wsl_err = get_target_entry_or_deployment_diff(&fx.store, None, Some(&wsl_entry.id))
        .expect_err("stopped WSL diff must be refused without waking distro");
    assert!(format!("{wsl_err:#}").contains("stopped"), "{wsl_err:#}");
    assert!(safety::take_fs_probes().is_empty());
}

#[test]
fn deployment_sync_status_reports_authoritative_convert_to_symlink_eligibility() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-elig", "elig-skill", "local", &[("SKILL.md", "# elig\n")]);

    // 1. Ordinary local Windows Hermes copy-default profile -> eligible when in_sync.
    let hermes_root = fx.scratch.path().join("hermes-elig");
    let hermes_target = fx.create_target(
        "t-hermes-elig",
        TargetKind::AgentInstance,
        "hermes",
        &hermes_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-elig", &skill, &hermes_target, "elig-skill");
    let status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert!(status.can_convert_to_symlink, "{status:?}");
    assert!(status.cannot_convert_reason.is_none());

    // 2. Adding `.hub/lock.json` blocks conversion immediately.
    fs::create_dir_all(hermes_root.join(".hub")).unwrap();
    fs::write(
        hermes_root.join(".hub/lock.json"),
        r#"{"skills":{"elig-skill":{"name":"elig-skill"}}}"#,
    )
    .unwrap();
    let hub_status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert!(!hub_status.can_convert_to_symlink);
    assert!(hub_status.cannot_convert_reason.is_some());
    fs::remove_dir_all(hermes_root.join(".hub")).unwrap();

    // 3. Adding `.bundled_manifest` blocks conversion immediately.
    fs::write(hermes_root.join(".bundled_manifest"), "elig-skill:deadbeef\n").unwrap();
    let bundled_status = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert!(!bundled_status.can_convert_to_symlink);
    assert!(bundled_status.cannot_convert_reason.is_some());
    fs::remove_file(hermes_root.join(".bundled_manifest")).unwrap();

    // 4. Shared `.agents/skills` project dir grouped under `cline` when Antigravity is installed & enabled -> blocked!
    let agy_detect = fx.scratch.path().join("home").join(".gemini").join("antigravity");
    fs::create_dir_all(&agy_detect).unwrap();
    let proj_skills = fx.scratch.path().join("proj-shared/.agents/skills");
    let shared_target = DeploymentTargetRecord {
        id: "project:p-shared:.agents/skills".to_string(),
        kind: TargetKind::ProjectDir,
        agent_key: "cline".to_string(),
        instance_key: Some(".agents/skills".to_string()),
        project_id: None,
        display_name: "proj (.agents/skills)".to_string(),
        skills_dir: proj_skills.to_string_lossy().to_string(),
        disabled_dir: None,
        recursive_scan: true,
        sync_mode_override: Some("copy".to_string()),
        auto_link_identical: false,
        discovery_source: "project".to_string(),
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 1,
    };
    fx.store.upsert_deployment_target(&shared_target).unwrap();
    let shared_dep = fx.deploy_copy("dep-shared", &skill, &shared_target, "elig-skill");
    let shared_status = classify_deployment_sync(&fx.store, &shared_dep.id).unwrap();
    assert!(!shared_status.can_convert_to_symlink);
    assert!(shared_status
        .cannot_convert_reason
        .as_deref()
        .unwrap_or("")
        .contains("Antigravity"));
}

#[test]
fn m3_explicit_status_keeps_paused_target_inventory() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-m3-paused", "paused-skill", "local", &[("SKILL.md", "# v1\n")]);

    let profile_root = fx.scratch.path().join("hermes-paused").join("skills");
    let profile_target = fx.create_target(
        "instance:hermes:profile:paused-m3",
        TargetKind::AgentInstance,
        "hermes",
        &profile_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-m3-paused", &skill, &profile_target, "paused-skill");

    // Pause the target (`target.enabled = false`) while keeping the retained enabled copy.
    crate::commands::inbox::set_deployment_target_enabled_internal(
        &fx.store,
        &profile_target.id,
        false,
    )
    .unwrap();
    assert!(
        !fx.store
            .get_deployment_target(&profile_target.id)
            .unwrap()
            .unwrap()
            .enabled
    );

    // Explicit target status through the command boundary MUST still classify retained copies.
    let in_sync_statuses = crate::commands::target_sync::classify_target_deployments_internal(
        &fx.store,
        &profile_target.id,
    )
    .unwrap();
    assert_eq!(in_sync_statuses.len(), 1);
    assert_eq!(in_sync_statuses[0].deployment_id, dep.id);
    assert_eq!(in_sync_statuses[0].state, TargetSyncState::InSync);

    fs::write(PathBuf::from(&dep.target_path).join("SKILL.md"), "# v2 target edit\n").unwrap();
    let edited_statuses = crate::commands::target_sync::classify_target_deployments_internal(
        &fx.store,
        &profile_target.id,
    )
    .unwrap();
    assert_eq!(edited_statuses.len(), 1);
    assert_eq!(edited_statuses[0].deployment_id, dep.id);
    assert_eq!(edited_statuses[0].state, TargetSyncState::TargetEdited);

    // Stopped-WSL targets (even when paused) MUST still fail lexically before touching disk.
    struct ResetWsl;
    impl Drop for ResetWsl {
        fn drop(&mut self) {
            hermes_profiles::set_test_running_wsl_distros(None);
        }
    }
    hermes_profiles::set_test_running_wsl_distros(Some(vec!["openclaw".to_string()]));
    let _wsl_guard = ResetWsl;

    let now = chrono::Utc::now().timestamp_millis();
    let stopped_root = r"\\wsl.localhost\paused-stopped-distro\home\alice\.hermes\skills";
    let stopped_path = r"\\wsl.localhost\paused-stopped-distro\home\alice\.hermes\skills\paused-skill";
    let paused_wsl_target = DeploymentTargetRecord {
        id: "instance:hermes:wsl:paused-stopped-m3".to_string(),
        kind: TargetKind::AgentInstance,
        agent_key: "hermes".to_string(),
        instance_key: Some("wsl:paused-stopped-distro".to_string()),
        project_id: None,
        display_name: "Hermes (WSL paused stopped)".to_string(),
        skills_dir: stopped_root.to_string(),
        disabled_dir: None,
        recursive_scan: true,
        sync_mode_override: Some("copy".to_string()),
        auto_link_identical: false,
        discovery_source: "wsl_manual".to_string(),
        enabled: false,
        hidden: false,
        created_at: now,
        updated_at: now,
    };
    fx.store.upsert_deployment_target(&paused_wsl_target).unwrap();
    fx.store
        .upsert_deployment(&DeploymentRecord {
            id: "dep-m3-paused-wsl".to_string(),
            skill_id: skill.id.clone(),
            target_id: paused_wsl_target.id.clone(),
            relative_path: "paused-skill".to_string(),
            target_path: stopped_path.to_string(),
            mode: "copy".to_string(),
            enabled: true,
            status: "ok".to_string(),
            synced_at: Some(now),
            last_error: None,
            source_hash: skill.content_hash.clone(),
            deployed_tree_oid: dep.deployed_tree_oid.clone(),
        })
        .unwrap();

    let _ = safety::take_fs_probes();
    let wsl_err = crate::commands::target_sync::classify_target_deployments_internal(
        &fx.store,
        &paused_wsl_target.id,
    )
    .expect_err("paused stopped-WSL target with retained deployment must fail lexically");
    assert!(
        wsl_err.message.to_lowercase().contains("stopped"),
        "expected stopped-WSL error, got: {}",
        wsl_err.message
    );
    let probes = safety::take_fs_probes();
    assert!(
        !probes
            .iter()
            .any(|p| p.to_string_lossy().to_lowercase().contains("paused-stopped-distro")),
        "zero filesystem probes may touch a stopped WSL UNC root; saw: {probes:?}"
    );
}

#[test]
fn forget_deployment_locked_checked_refuses_wsl_deployment_when_probe_times_out() {
    use crate::core::target_registry::hermes_profiles::{
        self, WslRunningProbeResult, WSL_RUNNING_PROBE_TIMEOUT,
    };

    struct ResetProbe;
    impl Drop for ResetProbe {
        fn drop(&mut self) {
            hermes_profiles::set_test_running_wsl_probe_result(None);
        }
    }
    hermes_profiles::set_test_running_wsl_probe_result(Some(WslRunningProbeResult::TimedOut(
        WSL_RUNNING_PROBE_TIMEOUT,
    )));
    let _guard = ResetProbe;

    let fx = Fixture::new();
    let skill = fx.create_skill(
        "skill-wsl-forget",
        "wsl-forget-skill",
        "local",
        &[("SKILL.md", "---\nname: wsl-forget-skill\n---\nv1\n")],
    );
    let now = chrono::Utc::now().timestamp_millis();
    let wsl_root = r"\\wsl.localhost\timeout-forget-sm-a9x\home\u\.freehand\skills";
    let wsl_slot = r"\\wsl.localhost\timeout-forget-sm-a9x\home\u\.freehand\skills\wsl-forget-skill";

    fx.store
        .upsert_deployment_target(&DeploymentTargetRecord {
            id: "global:freehand".to_string(),
            kind: TargetKind::GlobalAgent,
            agent_key: "freehand".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "Freehand".to_string(),
            skills_dir: wsl_root.to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "custom_tool".to_string(),
            enabled: true,
            hidden: false,
            created_at: now,
            updated_at: now,
        })
        .unwrap();
    fx.store
        .upsert_deployment(&DeploymentRecord {
            id: "dep-wsl-forget-timeout".to_string(),
            skill_id: skill.id.clone(),
            target_id: "global:freehand".to_string(),
            relative_path: "wsl-forget-skill".to_string(),
            target_path: wsl_slot.to_string(),
            mode: "copy".to_string(),
            enabled: true,
            status: "ok".to_string(),
            synced_at: Some(now),
            last_error: None,
            source_hash: skill.content_hash.clone(),
            deployed_tree_oid: None,
        })
        .unwrap();

    let _ = safety::take_fs_probes();
    let err = forget_deployment_locked_checked(&fx.store, "dep-wsl-forget-timeout", true, true)
        .expect_err("checked forget must fail closed when WSL probe times out");
    assert!(
        err.message.contains("timed out"),
        "expected timeout conflict message, got: {}",
        err.message
    );
    assert!(
        fx.store
            .get_deployment("dep-wsl-forget-timeout")
            .unwrap()
            .is_some(),
        "deployment row must be preserved when WSL probe times out"
    );
    let probes = safety::take_fs_probes();
    assert!(
        !probes
            .iter()
            .any(|p| p.to_string_lossy().to_lowercase().contains("timeout-forget-sm-a9x")),
        "zero filesystem probes may touch a WSL UNC path on timeout; saw: {probes:?}"
    );
}
