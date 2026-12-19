use super::*;
use crate::core::scenario_service;
use crate::core::target_registry::hermes_profiles;
use crate::core::target_registry::{TargetEntryRecord, TargetKind};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

// ── 1. Non-waking lexical WSL pre-check (AGY-W2-2, CODEX-W2-8) ──

#[test]
fn r1_non_waking_wsl_guard_makes_zero_fs_syscalls() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-wsl", "wsl-skill", "local", &[("SKILL.md", "# v1\n")]);

    let local_root = fx.scratch.path().join("hermes-local").join("skills");
    let local_target = fx.create_target(
        "hermes:profile:local",
        TargetKind::AgentInstance,
        "hermes",
        &local_root,
        Some("copy"),
        false,
    );
    let local_dep = fx.deploy_copy("dep-local", &skill, &local_target, "wsl-skill");

    // Register a stopped WSL target and a tracked copy deployment under it.
    let now = chrono::Utc::now().timestamp_millis();
    let stopped_root = r"\\wsl.localhost\stopped-distro\home\alice\.hermes\skills";
    let stopped_path = r"\\wsl.localhost\stopped-distro\home\alice\.hermes\skills\wsl-skill";
    let wsl_target = DeploymentTargetRecord {
        id: "instance:hermes:wsl:stopped-distro".to_string(),
        kind: TargetKind::AgentInstance,
        agent_key: "hermes".to_string(),
        instance_key: Some("wsl:stopped-distro".to_string()),
        project_id: None,
        display_name: "Hermes (WSL stopped)".to_string(),
        skills_dir: stopped_root.to_string(),
        disabled_dir: None,
        recursive_scan: true,
        sync_mode_override: Some("copy".to_string()),
        auto_link_identical: true,
        discovery_source: "wsl_manual".to_string(),
        enabled: true,
        hidden: false,
        created_at: now,
        updated_at: now,
    };
    fx.store.upsert_deployment_target(&wsl_target).unwrap();
    let wsl_dep = fx
        .store
        .upsert_deployment(&DeploymentRecord {
            id: "dep-stopped-wsl".to_string(),
            skill_id: skill.id.clone(),
            target_id: wsl_target.id.clone(),
            relative_path: "wsl-skill".to_string(),
            target_path: stopped_path.to_string(),
            mode: "copy".to_string(),
            enabled: true,
            status: "ok".to_string(),
            synced_at: Some(now),
            last_error: None,
            source_hash: skill.content_hash.clone(),
            deployed_tree_oid: local_dep.deployed_tree_oid.clone(),
        })
        .unwrap();

    // Mark only `openclaw` as running; `stopped-distro` is stopped.
    hermes_profiles::set_test_running_wsl_distros(Some(vec!["openclaw".to_string()]));
    let _ = safety::take_fs_probes();

    // 1. Direct classify, target classify, Tauri command wrapper, pull, push, merge, convert.
    let err = classify_deployment_sync(&fx.store, &wsl_dep.id).unwrap_err();
    assert!(format!("{err:#}").contains("stopped"), "{err:#}");

    let err = classify_target_deployments(&fx.store, &wsl_target.id).unwrap_err();
    assert!(format!("{err:#}").contains("stopped"), "{err:#}");

    let cmd_err =
        crate::commands::target_sync::classify_deployment_sync_internal(&fx.store, &wsl_dep.id)
            .unwrap_err();
    assert!(cmd_err.message.contains("stopped"), "{}", cmd_err.message);

    let err = pull_from_target(&fx.store, &wsl_dep.id, true, false).unwrap_err();
    assert!(format!("{err:#}").contains("stopped"), "{err:#}");

    let err = push_to_target(&fx.store, &wsl_dep.id, true, false).unwrap_err();
    assert!(format!("{err:#}").contains("stopped"), "{err:#}");

    let err = merge_with_target(&fx.store, &wsl_dep.id, None, None, false).unwrap_err();
    assert!(format!("{err:#}").contains("stopped"), "{err:#}");

    // convert_copy_to_symlink must refuse lexically before touching disk.
    let err = convert_copy_to_symlink(&fx.store, &wsl_dep.id, false).unwrap_err();
    assert!(format!("{err:#}").contains("WSL UNC"), "{err:#}");

    // 2. Pulling on the UNRELATED local Windows profile must skip the stopped WSL
    // sibling copy without issuing a single filesystem syscall against `stopped-distro`.
    fs::write(PathBuf::from(&local_dep.target_path).join("SKILL.md"), "# v2 local\n").unwrap();
    let preview = pull_from_target(&fx.store, &local_dep.id, false, true).unwrap();
    assert!(preview.skipped_siblings.contains(&stopped_path.to_string()));
    let pulled = pull_from_target(&fx.store, &local_dep.id, false, false).unwrap();
    assert!(pulled.skipped_siblings.contains(&stopped_path.to_string()));

    // 3. Bulk link_identical skips WSL UNC unsupported without probing it.
    let report = link_identical_for_target(&fx.store, Some(&wsl_target.id), false).unwrap();
    assert_eq!(report.skipped_unsupported_target.len(), 1);

    let probes = safety::take_fs_probes();
    hermes_profiles::set_test_running_wsl_distros(None);

    assert!(
        !probes
            .iter()
            .any(|p| p.to_string_lossy().to_lowercase().contains("stopped-distro")),
        "zero filesystem probes may touch a stopped WSL UNC root; saw: {probes:?}"
    );
}

// ── 2. Managed base trees & two-push local-only preservation (CODEX-W2-2) ──

#[test]
fn r1_two_push_preserves_target_local_only_and_keeps_baselines_clean() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-priv",
        "priv-skill",
        "local",
        &[("SKILL.md", "# v1\n"), (".gitignore", "private.txt\n")],
    );
    let target_root = fx.scratch.path().join("hermes-priv").join("skills");
    let target = fx.create_target(
        "hermes:profile:priv",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        true,
    );
    let dep = fx.deploy_copy("dep-priv", &skill, &target, "priv-skill");

    // Target gains a gitignored local-only secret file.
    let private_path = PathBuf::from(&dep.target_path).join("private.txt");
    fs::write(&private_path, "TOP_SECRET_NOTE\n").unwrap();

    // Immediate classification compares managed trees -> InSync (not TargetEdited!).
    let st = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(st.state, TargetSyncState::InSync);

    // Symlink conversion MUST STILL refuse when target holds local-only ignored files!
    let conv_err = convert_copy_to_symlink(&fx.store, &dep.id, true).unwrap_err();
    assert!(
        format!("{conv_err:#}").contains("private.txt"),
        "dry-run convert must refuse local-only files: {conv_err:#}"
    );
    let conv_err = convert_copy_to_symlink(&fx.store, &dep.id, false).unwrap_err();
    assert!(format!("{conv_err:#}").contains("private.txt"), "{conv_err:#}");
    let bulk = link_identical_for_target(&fx.store, Some(&target.id), false).unwrap();
    assert!(bulk.linked.is_empty());
    assert_eq!(bulk.skipped_diverged.len(), 1);
    assert!(private_path.is_file());

    // Push #1 after library edit #1 (both forced and unforced must keep baselines clean!).
    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# v2\n").unwrap();
    assert_eq!(
        classify_deployment_sync(&fx.store, &dep.id).unwrap().state,
        TargetSyncState::LibraryAhead
    );
    let push1 = push_to_target(&fx.store, &dep.id, true, false).unwrap();
    assert_eq!(push1.preserved_local_only, vec!["private.txt"]);
    assert_eq!(fs::read_to_string(&private_path).unwrap(), "TOP_SECRET_NOTE\n");

    // Verify `private.txt` was NEVER written into `baselines.git`!
    let oid1 = push1.deployed_tree_oid.clone().unwrap();
    let tree1 = baseline::read_verified_deployment_tree(&dep.id, &oid1)
        .unwrap()
        .expect("verified base tree must exist");
    assert!(
        !tree1.blobs.contains_key("private.txt"),
        "local-only private.txt must NEVER leak into baselines.git"
    );
    assert!(tree1.blobs.contains_key(".gitignore"));
    assert_eq!(
        classify_deployment_sync(&fx.store, &dep.id).unwrap().state,
        TargetSyncState::InSync
    );

    // Library edit #2 -> LibraryAhead -> Push #2 (UNFORCED!) succeeds AND keeps private.txt!
    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# v3\n").unwrap();
    assert_eq!(
        classify_deployment_sync(&fx.store, &dep.id).unwrap().state,
        TargetSyncState::LibraryAhead
    );
    let push2 = push_to_target(&fx.store, &dep.id, false, false).unwrap();
    assert!(push2.changed);
    assert_eq!(push2.preserved_local_only, vec!["private.txt"]);
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep.target_path).join("SKILL.md")).unwrap(),
        "# v3\n"
    );
    assert_eq!(
        fs::read_to_string(&private_path).unwrap(),
        "TOP_SECRET_NOTE\n",
        "second unforced push must preserve target-only private.txt"
    );

    // If library removes `private.txt` from `.gitignore`, unforced push MUST be refused!
    fs::write(PathBuf::from(&skill.central_path).join(".gitignore"), "# empty\n").unwrap();
    let expose_err = push_to_target(&fx.store, &dep.id, false, false).unwrap_err();
    assert!(
        format!("{expose_err:#}").contains("no backup holds")
            || format!("{expose_err:#}").contains("ignore rules"),
        "{expose_err:#}"
    );
    assert_eq!(fs::read_to_string(&private_path).unwrap(), "TOP_SECRET_NOTE\n");
}

// ── 3. Concurrent target edit during pull (CODEX-W2-4, AGY-W2-4) ──

#[test]
fn r1_concurrent_target_edit_during_pull_never_reverses_ownership() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-pull-race", "pull-race", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-pull-race");
    let target = fx.create_target(
        "t-pull-race",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-pull-race", &skill, &target, "pull-race");

    let target_md = PathBuf::from(&dep.target_path).join("SKILL.md");
    fs::write(&target_md, "# v2 edit A\n").unwrap();

    // Inject a second concurrent target edit B right before central swap!
    let target_md_hook = target_md.clone();
    let _hook = safety::on_before_publish(move |_| {
        fs::write(&target_md_hook, "# v3 edit B concurrent\n").unwrap();
    });

    let err = pull_from_target(&fx.store, &dep.id, false, false).unwrap_err();
    assert!(
        format!("{err:#}").contains("changed externally"),
        "concurrent edit on source target during pull must abort cleanly: {err:#}"
    );

    // Library stayed at v1, target kept edit B, and immediate status is TargetEdited (NEVER LibraryAhead!).
    assert_eq!(
        fs::read_to_string(PathBuf::from(&skill.central_path).join("SKILL.md")).unwrap(),
        "# v1\n"
    );
    assert_eq!(fs::read_to_string(&target_md).unwrap(), "# v3 edit B concurrent\n");
    let st = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(
        st.state,
        TargetSyncState::TargetEdited,
        "concurrent edit must remain TargetEdited and NEVER flip to LibraryAhead"
    );
}

// ── 4. Single immutable observation: edit between auth & staging caught (CODEX-W2-6) ──

#[test]
fn r1_edit_between_authorization_and_staging_is_caught_and_refused() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-auth-race", "auth-race", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-auth-race");
    let target = fx.create_target(
        "t-auth-race",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-auth-race", &skill, &target, "auth-race");

    // 1. Push: library is ahead, but target is edited right after authorization -> MUST refuse!
    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# v2 lib\n").unwrap();
    let target_md = PathBuf::from(&dep.target_path).join("SKILL.md");
    {
        let target_md_hook = target_md.clone();
        let _hook = safety::on_after_authorization(move |_, _| {
            fs::write(&target_md_hook, "# v2 concurrent target edit\n").unwrap();
        });
        let err = push_to_target(&fx.store, &dep.id, false, false).unwrap_err();
        assert!(format!("{err:#}").contains("changed externally"), "{err:#}");
    }
    assert_eq!(
        fs::read_to_string(&target_md).unwrap(),
        "# v2 concurrent target edit\n"
    );

    // 2. Convert to symlink: target is InSync at auth, then edited right after auth -> MUST refuse!
    fs::write(&target_md, "# v2 lib\n").unwrap();
    {
        let target_md_hook = target_md.clone();
        let _hook = safety::on_after_authorization(move |_, _| {
            fs::write(&target_md_hook, "# edited before symlink swap\n").unwrap();
        });
        let err = convert_copy_to_symlink(&fx.store, &dep.id, false).unwrap_err();
        assert!(format!("{err:#}").contains("changed externally"), "{err:#}");
    }
    assert_eq!(
        sync_engine::entry_kind(Path::new(&dep.target_path)).unwrap(),
        sync_engine::EntryKind::Other
    );
    assert_eq!(
        fs::read_to_string(&target_md).unwrap(),
        "# edited before symlink swap\n"
    );
}

// ── 5. Case-insensitive add/add collision & case-only rename (CODEX-W2-3) ──

#[test]
fn r1_case_insensitive_add_add_collision_and_case_only_rename() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-ci",
        "ci-skill",
        "local",
        &[("SKILL.md", "# ci\n"), ("foo.md", "original foo\n")],
    );
    let target_root = fx.scratch.path().join("hermes-ci");
    let target = fx.create_target(
        "t-ci",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-ci", &skill, &target, "ci-skill");

    // 1. Codex's exact Windows probe: library adds `Notes.md`, target adds `notes.md`.
    let central_dir = PathBuf::from(&skill.central_path);
    let target_dir = PathBuf::from(&dep.target_path);
    fs::write(central_dir.join("Notes.md"), "library notes\n").unwrap();
    fs::write(target_dir.join("notes.md"), "target notes\n").unwrap();

    // Preview (`dry_run = true`) and apply (`dry_run = false`) MUST both return Conflicts!
    let dry_res =
        merge_with_target_for_test(&fx.store, &dep.id, None, true, Some(true), false).unwrap();
    match dry_res {
        TargetMergeOutcome::Conflicts { conflicts, .. } => {
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0].kind, ConflictKind::AddedBoth);
            assert_eq!(conflicts[0].library_content.as_deref(), Some("library notes\n"));
            assert_eq!(conflicts[0].target_content.as_deref(), Some("target notes\n"));
        }
        other => panic!("expected Conflicts in dry-run for Notes.md vs notes.md, got {other:?}"),
    }

    let apply_res =
        merge_with_target_for_test(&fx.store, &dep.id, None, false, Some(true), false).unwrap();
    assert!(
        matches!(apply_res, TargetMergeOutcome::Conflicts { .. }),
        "apply must return Conflicts rather than silently clobbering: {apply_res:?}"
    );
    // Zero disk mutation on unresolved conflict.
    assert_eq!(fs::read_to_string(central_dir.join("Notes.md")).unwrap(), "library notes\n");
    assert_eq!(fs::read_to_string(target_dir.join("notes.md")).unwrap(), "target notes\n");

    // Resolving with KeepTarget publishes `notes.md` ("target notes\n") cleanly to both sides!
    let resolved_tgt = merge_with_target_for_test(
        &fx.store,
        &dep.id,
        Some(vec![TargetFileResolution {
            path: "notes.md".to_string(),
            choice: TargetResolutionChoice::KeepTarget,
        }]),
        false,
        Some(true),
        false,
    )
    .unwrap();
    assert!(matches!(resolved_tgt, TargetMergeOutcome::Merged { .. }));
    assert!(Fixture::dir_entries(&central_dir).contains(&"notes.md".to_string()));
    assert!(!Fixture::dir_entries(&central_dir).contains(&"Notes.md".to_string()));
    assert_eq!(fs::read_to_string(central_dir.join("notes.md")).unwrap(), "target notes\n");
    assert_eq!(fs::read_to_string(target_dir.join("notes.md")).unwrap(), "target notes\n");

    // 2. Unambiguous one-sided case-only rename (`foo.md` -> `Foo.md` in library while
    // target left `foo.md` untouched) MUST succeed without deleting the renamed file!
    // Use two-step rename so Windows updates the directory entry case cleanly.
    fs::rename(central_dir.join("foo.md"), central_dir.join("foo.md.tmp")).unwrap();
    fs::rename(central_dir.join("foo.md.tmp"), central_dir.join("Foo.md")).unwrap();

    let renamed =
        merge_with_target_for_test(&fx.store, &dep.id, None, false, Some(true), false).unwrap();
    assert!(
        matches!(renamed, TargetMergeOutcome::Merged { .. }),
        "one-sided case-only rename must merge cleanly: {renamed:?}"
    );
    assert!(
        Fixture::dir_entries(&central_dir).contains(&"Foo.md".to_string()),
        "Foo.md must survive in central: {:?}",
        Fixture::dir_entries(&central_dir)
    );
    assert!(
        Fixture::dir_entries(&target_dir).contains(&"Foo.md".to_string()),
        "Foo.md must be published with exact spelling to target: {:?}",
        Fixture::dir_entries(&target_dir)
    );
    assert_eq!(fs::read_to_string(target_dir.join("Foo.md")).unwrap(), "original foo\n");
}

// ── 6. Disabled sibling guard (CODEX-W2-7) ──

#[test]
fn r1_disabled_sibling_target_is_never_refreshed() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-sib", "sib-skill", "local", &[("SKILL.md", "# foo\n")]);

    let root_a = fx.scratch.path().join("prof-a");
    let root_b = fx.scratch.path().join("prof-b");
    let target_a = fx.create_target("prof-a", TargetKind::AgentInstance, "hermes", &root_a, Some("copy"), false);
    let target_b = fx.create_target("prof-b", TargetKind::AgentInstance, "hermes", &root_b, Some("copy"), false);

    let dep_a = fx.deploy_copy("dep-a", &skill, &target_a, "sib-skill");
    let dep_b = fx.deploy_copy("dep-b", &skill, &target_b, "sib-skill");
    let dep_b_oid_before = dep_b.deployed_tree_oid.clone();
    let dep_b_ref_before = baseline::pinned_deployment_tree_oid(&dep_b.id).unwrap();

    // Disable parent target B.
    assert!(fx.store.set_deployment_target_enabled(&target_b.id, false).unwrap());

    // Edit profile A and pull -> preview & apply MUST skip profile B!
    fs::write(PathBuf::from(&dep_a.target_path).join("SKILL.md"), "# new content\n").unwrap();
    let preview = pull_from_target(&fx.store, &dep_a.id, false, true).unwrap();
    assert!(preview.refreshed_siblings.is_empty());
    assert_eq!(preview.skipped_siblings, vec![dep_b.target_path.clone()]);

    let pulled = pull_from_target(&fx.store, &dep_a.id, false, false).unwrap();
    assert!(pulled.refreshed_siblings.is_empty());
    assert_eq!(pulled.skipped_siblings, vec![dep_b.target_path.clone()]);

    // Profile B's disk copy AND its deployment ref MUST be untouched!
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep_b.target_path).join("SKILL.md")).unwrap(),
        "# foo\n"
    );
    assert_eq!(
        fx.store.get_deployment(&dep_b.id).unwrap().unwrap().deployed_tree_oid,
        dep_b_oid_before
    );
    assert_eq!(
        baseline::pinned_deployment_tree_oid(&dep_b.id).unwrap(),
        dep_b_ref_before
    );
}

// ── 7. BOM-prefixed .bundled_manifest & .hub/lock.json refusal (AGY-W2-3, CODEX-W2-9) ──

#[test]
fn r1_bom_prefixed_bundled_manifest_and_hub_lock_refuse_conversion() {
    let fx = Fixture::new();
    let s_foo = fx.create_skill("s-foo", "foo", "local", &[("SKILL.md", "---\nname: foo\n---\n# foo\n")]);
    let s_hub = fx.create_skill("s-hub-bom", "hub-bom", "local", &[("SKILL.md", "---\nname: hub-bom\n---\n# hub\n")]);

    let profile_skills = fx.scratch.path().join("hermes-bom").join("skills");
    let target = fx.create_target(
        "hermes:profile:bom",
        TargetKind::AgentInstance,
        "hermes",
        &profile_skills,
        Some("copy"),
        true,
    );

    // UTF-8 BOM immediately before the FIRST key `foo` in `.bundled_manifest`!
    fs::write(
        profile_skills.join(".bundled_manifest"),
        "\u{feff}foo:d41d8cd98f00b204e9800998ecf8427e\nother:11111111111111111111111111111111\n",
    )
    .unwrap();
    // UTF-8 BOM immediately before `{` in `.hub/lock.json`!
    fs::create_dir_all(profile_skills.join(".hub")).unwrap();
    fs::write(
        profile_skills.join(".hub").join("lock.json"),
        "\u{feff}{\"installed\":{\"owner/repo/hub-bom\":{\"install_path\":\"community/hub-bom\"}}}",
    )
    .unwrap();

    // Nested deployment `mlops/evaluation/foo` matching first key `foo`.
    let dep_foo = fx.deploy_copy("dep-bom-foo", &s_foo, &target, "mlops/evaluation/foo");
    let dep_hub = fx.deploy_copy("dep-bom-hub", &s_hub, &target, "community/hub-bom");

    // Both single dry-run and apply MUST refuse!
    assert!(convert_copy_to_symlink(&fx.store, &dep_foo.id, true).is_err());
    assert!(convert_copy_to_symlink(&fx.store, &dep_foo.id, false).is_err());
    assert!(convert_copy_to_symlink(&fx.store, &dep_hub.id, true).is_err());
    assert!(convert_copy_to_symlink(&fx.store, &dep_hub.id, false).is_err());

    // Bulk link_identical (dry-run & apply) MUST skip both into `skipped_bundled_or_hub`!
    let dry = link_identical_for_target(&fx.store, Some(&target.id), true).unwrap();
    assert!(dry.linked.is_empty(), "expected 0 linked, got: {dry:?}");
    assert_eq!(dry.skipped_bundled_or_hub.len(), 2);

    let real = link_identical_for_target(&fx.store, Some(&target.id), false).unwrap();
    assert!(real.linked.is_empty());
    assert_eq!(real.skipped_bundled_or_hub.len(), 2);
    assert_eq!(
        sync_engine::entry_kind(Path::new(&dep_foo.target_path)).unwrap(),
        sync_engine::EntryKind::Other
    );
    assert_eq!(
        sync_engine::entry_kind(Path::new(&dep_hub.target_path)).unwrap(),
        sync_engine::EntryKind::Other
    );
}

// ── 8. Two-phase merge rollback preserves post-phase-1 central edits (CODEX-W2-14) ──

#[test]
fn r1_two_phase_merge_rollback_preserves_post_phase1_central_edits() {
    let fx = Fixture::new();
    let base_text = "top\na\nb\nc\nd\nbottom\n";
    let skill = fx.create_skill("s-p2", "p2-skill", "local", &[("SKILL.md", base_text)]);
    let target_root = fx.scratch.path().join("hermes-p2");
    let target = fx.create_target("t-p2", TargetKind::AgentInstance, "hermes", &target_root, Some("copy"), false);
    let dep = fx.deploy_copy("dep-p2", &skill, &target, "p2-skill");

    let central_dir = PathBuf::from(&skill.central_path);
    let target_dir = PathBuf::from(&dep.target_path);
    fs::write(central_dir.join("SKILL.md"), "top-lib\na\nb\nc\nd\nbottom\n").unwrap();
    fs::write(target_dir.join("SKILL.md"), "top\na\nb\nc\nd\nbottom-tgt\n").unwrap();

    // After Phase 1 publishes merged central:
    // 1. An independent editor writes `editor-note.txt` into visible `central_dir`!
    // 2. Simultaneously, `target_dir` changes so Phase 2 aborts and triggers rollback!
    let _hook = safety::on_after_central_publish(move |c_dest, t_dest| {
        fs::write(c_dest.join("editor-note.txt"), "VALUABLE USER NOTE\n").unwrap();
        fs::write(t_dest.join("SKILL.md"), "CONCURRENT TARGET WRITE\n").unwrap();
    });

    let err = merge_with_target(&fx.store, &dep.id, None, None, false).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("partial rollback") && msg.contains("preserved at"),
        "must return distinct actionable partial-rollback error naming recovery path: {msg}"
    );

    // Editor's note in central MUST survive intact (NEVER deleted by rollback!).
    assert_eq!(
        fs::read_to_string(central_dir.join("editor-note.txt")).unwrap(),
        "VALUABLE USER NOTE\n"
    );
    // Target's concurrent edit MUST survive intact!
    assert_eq!(
        fs::read_to_string(target_dir.join("SKILL.md")).unwrap(),
        "CONCURRENT TARGET WRITE\n"
    );
    // Pre-merge library backup MUST exist under `cache_dir()/merge-recovery/`!
    let recovery_dir = central_repo::cache_dir().join("merge-recovery");
    let backups: Vec<_> = fs::read_dir(&recovery_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(backups.len(), 1, "expected preserved pre-merge backup in {recovery_dir:?}");
    assert_eq!(
        fs::read_to_string(backups[0].join("SKILL.md")).unwrap(),
        "top-lib\na\nb\nc\nd\nbottom\n"
    );
}

// ── 9. Source protected entries & junction ancestor refusal (CODEX-W2-18) ──

#[test]
fn r1_source_protected_entries_and_junction_ancestors_refused() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-prot",
        "prot-skill",
        "local",
        &[("SKILL.md", "# v1\n"), ("helper.txt", "helper\n")],
    );
    let target_root = fx.scratch.path().join("hermes-prot");
    let target = fx.create_target("t-prot", TargetKind::AgentInstance, "hermes", &target_root, Some("copy"), false);
    let dep = fx.deploy_copy("dep-prot", &skill, &target, "prot-skill");

    // 1. Source `.GIT` on target side MUST refuse `pull_from_target` (not silently ignore!).
    let target_git = PathBuf::from(&dep.target_path).join(".GIT");
    fs::create_dir_all(&target_git).unwrap();
    fs::write(target_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(PathBuf::from(&dep.target_path).join("SKILL.md"), "# v2\n").unwrap();
    let err = pull_from_target(&fx.store, &dep.id, true, false).unwrap_err();
    assert!(format!("{err:#}").to_lowercase().contains(".git"), "{err:#}");
    fs::remove_dir_all(&target_git).unwrap();

    // 2. Replacing a regular source file in library with a link/junction MUST refuse `push_to_target`
    // rather than treating it as a deleted file!
    let central_dir = PathBuf::from(&skill.central_path);
    let outside_dir = fx.scratch.path().join("outside-link-target");
    fs::create_dir_all(&outside_dir).unwrap();
    let link_in_central = central_dir.join("aliased-dir");
    let link_ok = sync_engine::create_dir_link_only(
        &outside_dir,
        &link_in_central,
        sync_engine::LinkFallback::JunctionThenCopy,
    )
    .is_ok();
    if link_ok {
        fs::write(central_dir.join("SKILL.md"), "# v3\n").unwrap();
        let err = push_to_target(&fx.store, &dep.id, true, false).unwrap_err();
        assert!(
            format!("{err:#}").contains("protected or unrepresented"),
            "source link/junction in library must refuse push: {err:#}"
        );
        sync_engine::remove_target(&link_in_central).unwrap();
    }

    // 3. Aliased parent directory (Windows junction / Unix symlink) beneath `target.skills_dir`
    // MUST be refused by `validated_target_path` EVEN WHEN the target leaf does NOT exist (`Missing`)!
    let aliased_cat = target_root.join("aliased-cat");
    #[cfg(windows)]
    let anc_ok = junction::create(&outside_dir, &aliased_cat).is_ok();
    #[cfg(unix)]
    let anc_ok = std::os::unix::fs::symlink(&outside_dir, &aliased_cat).is_ok();
    if anc_ok {
        let missing_leaf = aliased_cat.join("nonexistent-skill");
        assert!(!missing_leaf.exists());
        let err = safety::validated_target_path(
            &target,
            "aliased-cat/nonexistent-skill",
            &missing_leaf.to_string_lossy(),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("symlink or junction"),
            "aliased ancestor with missing leaf must be refused: {err:#}"
        );
        sync_engine::remove_target(&aliased_cat).unwrap();
    }
}

// ── 10. Unix mode-vs-delete conflict & resolution (CODEX-W2-19) ──

#[test]
fn r1_unix_mode_vs_delete_conflict_and_resolution() {
    let fx = Fixture::new();
    let skill = fx.create_skill(
        "s-mode",
        "mode-skill",
        "local",
        &[("SKILL.md", "# mode\n"), ("run.sh", "#!/bin/sh\necho hi\n")],
    );
    let target_root = fx.scratch.path().join("hermes-mode");
    let target = fx.create_target("t-mode", TargetKind::AgentInstance, "hermes", &target_root, Some("copy"), false);
    let dep = fx.deploy_copy("dep-mode", &skill, &target, "mode-skill");

    // Build explicit observations with base exec=false, library exec=true, target deleted `run.sh`.
    let base_tree = baseline::read_verified_deployment_tree(
        &dep.id,
        dep.deployed_tree_oid.as_deref().unwrap(),
    )
    .unwrap()
    .unwrap();
    let base_manifest = safety::manifest_from_tree_data(&base_tree);

    let mut center_obs =
        ObservedSkillDir::capture(Path::new(&skill.central_path), None).unwrap();
    center_obs
        .managed_manifest
        .executables
        .insert("run.sh".to_string(), true);

    fs::remove_file(PathBuf::from(&dep.target_path).join("run.sh")).unwrap();
    let target_obs = ObservedSkillDir::capture(Path::new(&dep.target_path), None).unwrap();

    // Planner with `compare_exec = true` MUST report `DeletedUpstream` conflict (NOT silent delete!).
    let mut plan = merge_plan::plan_target_merge(
        &base_tree,
        &base_manifest,
        &center_obs,
        &target_obs,
        false,
        true,
    )
    .unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.conflicts[0].path, "run.sh");
    assert_eq!(plan.conflicts[0].kind, ConflictKind::DeletedUpstream);

    // Resolving with KeepLibrary preserves `run.sh` WITH `executable == true`!
    merge_plan::apply_resolution_to_writes(
        &plan.conflicts[0],
        &TargetResolutionChoice::KeepLibrary,
        &center_obs,
        &target_obs,
        &mut plan.writes,
    )
    .unwrap();
    let kept = plan.writes.get("run.sh").expect("run.sh must be kept");
    assert!(kept.executable, "KeepLibrary must preserve executable=true");

    // Resolving with KeepTarget removes `run.sh`.
    merge_plan::apply_resolution_to_writes(
        &plan.conflicts[0],
        &TargetResolutionChoice::KeepTarget,
        &center_obs,
        &target_obs,
        &mut plan.writes,
    )
    .unwrap();
    assert!(!plan.writes.contains_key("run.sh"));
}

// ── 11. Durable ref/DB/disk rollback, forget-vs-convert CAS, and verified base (CODEX-W2-17, CODEX-W2-20) ──

#[test]
fn r1_sqlite_commit_failure_rolls_back_disk_and_git_ref_and_verified_base() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-atom", "atom-skill", "local", &[("SKILL.md", "# v1\n")]);
    let target_root = fx.scratch.path().join("hermes-atom");
    let target = fx.create_target("t-atom", TargetKind::AgentInstance, "hermes", &target_root, Some("copy"), false);
    let dep = fx.deploy_copy("dep-atom", &skill, &target, "atom-skill");
    let orig_oid = dep.deployed_tree_oid.clone().unwrap();
    let orig_ref_commit = baseline::read_deployment_ref_commit(&dep.id)
        .unwrap()
        .unwrap();

    // 1. Push with injected SQLite failure -> disk & Git ref MUST roll back cleanly!
    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# v2 lib\n").unwrap();
    {
        let _hook = safety::on_before_db_commit(|| anyhow::bail!("simulated sqlite commit failure"));
        let err = push_to_target(&fx.store, &dep.id, false, false).unwrap_err();
        assert!(format!("{err:#}").contains("simulated sqlite commit failure"));
    }
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep.target_path).join("SKILL.md")).unwrap(),
        "# v1\n",
        "target disk copy must be rolled back on SQLite commit failure"
    );
    assert_eq!(
        baseline::read_deployment_ref_commit(&dep.id)
            .unwrap()
            .as_deref(),
        Some(orig_ref_commit.as_str()),
        "Git deployment ref must be restored on SQLite commit failure"
    );
    assert_eq!(
        fx.store.get_deployment(&dep.id).unwrap().unwrap().deployed_tree_oid.as_deref(),
        Some(orig_oid.as_str())
    );

    // Retry push without injected failure succeeds cleanly!
    let ok_push = push_to_target(&fx.store, &dep.id, false, false).unwrap();
    assert!(ok_push.changed);

    // 2. Missing/mismatched `refs/deployments/<id>` is NOT trusted by `read_verified_deployment_tree`,
    // and `push_to_target` on `InSync` repairs the missing pin!
    baseline::forget_deployment_tree(&dep.id);
    assert!(
        baseline::read_verified_deployment_tree(&dep.id, ok_push.deployed_tree_oid.as_deref().unwrap())
            .unwrap()
            .is_none(),
        "unpinned tree OID must NOT be treated as a verified deployment base"
    );
    let st_unpinned = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(st_unpinned.state, TargetSyncState::InSync);
    assert!(!st_unpinned.has_base_tree);

    let healed = push_to_target(&fx.store, &dep.id, false, false).unwrap();
    assert!(!healed.changed);
    assert!(baseline::pinned_deployment_tree_oid(&dep.id).unwrap().is_some());
    assert!(classify_deployment_sync(&fx.store, &dep.id).unwrap().has_base_tree);

    // 3. Forget-vs-convert race (`CODEX-W2-17`): a second client forgets the
    // deployment before SQLite commit during `convert_copy_to_symlink`; CAS
    // rejects the update and rolls the symlink back to the original real
    // directory without re-inserting!
    let db_path = central_repo::base_dir().join("skills-manager.db");
    let dep_id_for_hook = dep.id.clone();
    let called = Arc::new(Mutex::new(false));
    let called_clone = called.clone();
    {
        let _hook = safety::on_before_db_commit(move || {
            let mut flag = called_clone.lock().unwrap();
            if !*flag {
                *flag = true;
                let second_client = SkillStore::new(&db_path)?;
                second_client.forget_deployment_db_only(&dep_id_for_hook, true)?;
            }
            Ok(())
        });
        let err = convert_copy_to_symlink(&fx.store, &dep.id, false).unwrap_err();
        assert!(
            format!("{err:#}").contains("no longer exists"),
            "concurrent forget must abort convert CAS: {err:#}"
        );
    }
    // Original real directory MUST be restored, and deployment MUST NOT be resurrected!
    assert!(fs::symlink_metadata(&dep.target_path).unwrap().file_type().is_dir());
    assert_eq!(
        sync_engine::entry_kind(Path::new(&dep.target_path)).unwrap(),
        sync_engine::EntryKind::Other
    );
    assert_eq!(
        fs::read_to_string(PathBuf::from(&dep.target_path).join("SKILL.md")).unwrap(),
        "# v2 lib\n"
    );
    assert!(fx.store.get_deployment(&dep.id).unwrap().is_none());

    // 4. `forget_deployment_locked` removes both DB row and Git deployment ref.
    let dep2 = fx.deploy_copy("dep-forget-locked", &skill, &target, "forget-me");
    assert!(baseline::pinned_deployment_tree_oid(&dep2.id).unwrap().is_some());
    let removed = forget_deployment_locked(&fx.store, &dep2.id, true).unwrap();
    assert!(removed.is_some());
    assert!(fx.store.get_deployment(&dep2.id).unwrap().is_none());
    assert!(baseline::pinned_deployment_tree_oid(&dep2.id).unwrap().is_none());
}

// ── 12. Tracked-pass bulk link_identical respects ExternalOwned & Ignored shadow entries (CODEX-W2-23) ──

#[test]
fn r1_bulk_link_identical_respects_external_owned_and_ignored_shadow_dispositions() {
    let fx = Fixture::new();
    let s_ext = fx.create_skill("s-ext", "ext-skill", "local", &[("SKILL.md", "# ext\n")]);
    let s_ign = fx.create_skill("s-ign", "ign-skill", "local", &[("SKILL.md", "# ign\n")]);
    let s_ok = fx.create_skill("s-ok", "ok-skill", "local", &[("SKILL.md", "# ok\n")]);

    let target_root = fx.scratch.path().join("hermes-disp").join("skills");
    let target = fx.create_target(
        "hermes:profile:disp",
        TargetKind::AgentInstance,
        "hermes",
        &target_root,
        Some("copy"),
        true,
    );

    let dep_ext = fx.deploy_copy("dep-ext", &s_ext, &target, "ext-skill");
    let dep_ign = fx.deploy_copy("dep-ign", &s_ign, &target, "ign-skill");
    let dep_ok = fx.deploy_copy("dep-ok", &s_ok, &target, "ok-skill");

    // Seed shadow `target_entries` rows with ExternalOwned and Ignored dispositions.
    let now = chrono::Utc::now().timestamp_millis();
    fx.store
        .upsert_target_entry(&TargetEntryRecord {
            id: "entry-ext".to_string(),
            target_id: target.id.clone(),
            relative_path: "ext-skill".to_string(),
            found_path: dep_ext.target_path.clone(),
            frontmatter_name: Some("ext-skill".to_string()),
            fingerprint: s_ext.content_hash.clone(),
            ownership_class: OwnershipClass::ThirdParty,
            matched_skill_id: Some(s_ext.id.clone()),
            user_disposition: UserDisposition::ExternalOwned,
            owner_hint: None,
            link_target: None,
            first_seen_at: now,
            last_seen_at: now,
        })
        .unwrap();
    fx.store
        .upsert_target_entry(&TargetEntryRecord {
            id: "entry-ign".to_string(),
            target_id: target.id.clone(),
            relative_path: "ign-skill".to_string(),
            found_path: dep_ign.target_path.clone(),
            frontmatter_name: Some("ign-skill".to_string()),
            fingerprint: s_ign.content_hash.clone(),
            ownership_class: OwnershipClass::LibraryMatch,
            matched_skill_id: Some(s_ign.id.clone()),
            user_disposition: UserDisposition::Ignored,
            owner_hint: None,
            link_target: None,
            first_seen_at: now,
            last_seen_at: now,
        })
        .unwrap();

    // Both dry-run and apply MUST convert ONLY `ok-skill` and skip both shadow dispositions!
    let dry = link_identical_for_target(&fx.store, Some(&target.id), true).unwrap();
    assert_eq!(dry.linked.len(), 1);
    assert_eq!(dry.linked[0].relative_path, "ok-skill");
    assert_eq!(dry.skipped_diverged.len(), 2);

    let real = link_identical_for_target(&fx.store, Some(&target.id), false).unwrap();
    assert_eq!(real.linked.len(), 1);
    assert_eq!(real.linked[0].relative_path, "ok-skill");
    assert_eq!(real.skipped_diverged.len(), 2);

    assert_eq!(
        sync_engine::entry_kind(Path::new(&dep_ext.target_path)).unwrap(),
        sync_engine::EntryKind::Other
    );
    assert_eq!(
        sync_engine::entry_kind(Path::new(&dep_ign.target_path)).unwrap(),
        sync_engine::EntryKind::Other
    );
    assert!(matches!(
        sync_engine::entry_kind(Path::new(&dep_ok.target_path)).unwrap(),
        sync_engine::EntryKind::Symlink | sync_engine::EntryKind::Junction
    ));
}

// ── 13. Global copy OID pinning, refresh & legacy junction projection (AGY-W2-7, AGY-W2-8, CODEX-W2-5) ──

#[test]
fn r1_global_copy_deploy_refresh_and_legacy_junction_projection() {
    let fx = Fixture::new();
    let skill = fx.create_skill("s-glob", "glob-skill", "local", &[("SKILL.md", "# global v1\n")]);

    // Configure global `hermes` tool to copy mode inside our scratch dir.
    let hermes_dir = fx.scratch.path().join("global-hermes-skills");
    fs::create_dir_all(&hermes_dir).unwrap();
    fx.store.set_setting("sync_mode", "copy").unwrap();
    fx.store
        .set_setting(
            "custom_tool_paths",
            &serde_json::json!({ "hermes": hermes_dir.to_string_lossy() }).to_string(),
        )
        .unwrap();

    // 1. Deploy through real `scenario_service::add_skills_to_tools` -> MUST pin deployed_tree_oid!
    scenario_service::add_skills_to_tools(&fx.store, &[skill.id.clone()], &["hermes".to_string()])
        .unwrap();
    let deps = fx.store.list_deployments_for_skill(&skill.id).unwrap();
    assert_eq!(deps.len(), 1);
    let dep = &deps[0];
    assert_eq!(dep.mode, "copy");
    assert!(
        dep.deployed_tree_oid.is_some(),
        "global copy deploy must persist deployed_tree_oid"
    );
    assert_eq!(
        baseline::pinned_deployment_tree_oid(&dep.id).unwrap(),
        dep.deployed_tree_oid,
        "global copy deploy must pin refs/deployments/<id>"
    );

    let st1 = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(st1.state, TargetSyncState::InSync);
    assert!(st1.has_base_tree);

    // Edit target -> MUST classify as TargetEdited (NEVER DivergedNoBase!).
    let target_md = PathBuf::from(&dep.target_path).join("SKILL.md");
    fs::write(&target_md, "# global target tweak\n").unwrap();
    let st2 = classify_deployment_sync(&fx.store, &dep.id).unwrap();
    assert_eq!(st2.state, TargetSyncState::TargetEdited);

    // 2. Refresh through `scenario_service::refresh_from_library` -> MUST advance deployed_tree_oid!
    fs::write(PathBuf::from(&skill.central_path).join("SKILL.md"), "# global v2\n").unwrap();
    let mut refreshed_skill = skill.clone();
    refreshed_skill.content_hash =
        Some(content_hash::hash_directory(Path::new(&skill.central_path)).unwrap());
    fx.store.upsert_skill(&refreshed_skill).unwrap();

    let oid_before = dep.deployed_tree_oid.clone();
    scenario_service::refresh_from_library(
        &fx.store,
        &refreshed_skill,
        "hermes",
        Path::new(&dep.target_path),
        sync_engine::SyncMode::Copy,
    )
    .unwrap();

    let dep_after = fx.store.get_deployment(&dep.id).unwrap().unwrap();
    assert!(dep_after.deployed_tree_oid.is_some());
    assert_ne!(
        dep_after.deployed_tree_oid, oid_before,
        "refresh_from_library must update deployed_tree_oid to the new copy base"
    );
    assert_eq!(
        baseline::pinned_deployment_tree_oid(&dep.id).unwrap(),
        dep_after.deployed_tree_oid
    );
    assert_eq!(
        classify_deployment_sync(&fx.store, &dep.id).unwrap().state,
        TargetSyncState::InSync
    );

    // 3. Legacy `"junction" => "symlink"` projection (`AGY-W2-7`).
    let mut junc_dep = dep_after.clone();
    junc_dep.mode = "junction".to_string();
    junc_dep.deployed_tree_oid = None;
    fx.store.upsert_deployment(&junc_dep).unwrap();

    let stored_dep = fx.store.get_deployment(&dep.id).unwrap().unwrap();
    assert_eq!(stored_dep.mode, "junction");
    let legacy_rows = fx.store.get_targets_for_skill(&skill.id).unwrap();
    assert_eq!(legacy_rows.len(), 1);
    assert_eq!(
        legacy_rows[0].mode, "symlink",
        "legacy skill_targets.mode must project junction -> symlink"
    );
    assert!(
        scenario_service::recorded_mode_satisfies("junction", sync_engine::SyncMode::Symlink),
        "skip_check_mode must accept junction as satisfying Symlink"
    );
}

#[test]
fn r1b_forget_deployment_locked_vs_convert_interleaved_leaves_clean_state() {
    let fx = Fixture::new();
    let store_b = SkillStore::new(&central_repo::base_dir().join("skills-manager.db")).unwrap();
    let skill = fx.create_skill(
        "skill-forget-race",
        "forget-race",
        "local",
        &[("SKILL.md", "---\nname: forget-race\n---\n# shared content\n")],
    );
    let profile_root = fx.scratch.path().join("profile-root");
    let target = fx.create_target(
        "instance:hermes:profile:forgetrace",
        TargetKind::AgentInstance,
        "hermes",
        &profile_root,
        Some("copy"),
        false,
    );
    let dep = fx.deploy_copy("dep-forget-race", &skill, &target, "ops/forget-race");
    let target_dir = PathBuf::from(&dep.target_path);

    // Interleave a concurrent forget (on a second store handle simulating CLI)
    // right before `convert_copy_to_symlink` commits its SQLite update (`CODEX-W2-17`).
    let dep_id_for_hook = dep.id.clone();
    let convert_err = {
        let _hook = safety::on_before_db_commit(move || {
            // Simulate concurrent DB-level forget while convert is mid-flight.
            let removed = store_b.forget_deployment_db_only(&dep_id_for_hook, true)?;
            assert!(removed.is_some());
            baseline::forget_deployment_tree(&dep_id_for_hook);
            Ok(())
        });
        convert_copy_to_symlink(&fx.store, &dep.id, false)
            .expect_err("convert must fail cleanly when deployment was forgotten concurrently")
    };
    assert!(
        format!("{convert_err:#}").contains("no longer exists"),
        "unexpected error: {convert_err:#}"
    );

    // Deployment must NOT be resurrected, git ref must be gone, target_entries must hold
    // ExternalOwned, and disk must be rolled back to a real directory (not a dangling symlink)!
    assert!(fx.store.get_deployment(&dep.id).unwrap().is_none());
    assert!(baseline::pinned_deployment_tree_oid(&dep.id).unwrap().is_none());
    assert_eq!(
        sync_engine::entry_kind(&target_dir).unwrap(),
        sync_engine::EntryKind::Other,
        "failed convert after forget must restore the real copy directory"
    );
    let entries = fx.store.list_target_entries(Some(&target.id)).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].user_disposition, UserDisposition::ExternalOwned);

    // Also verify direct `forget_deployment_locked` cleans DB + ref + leaves disk untouched
    // and serializes cleanly under `TargetMutationLock` against a subsequent convert.
    let dep2 = fx.deploy_copy("dep-forget-locked", &skill, &target, "ops/forget-locked");
    assert!(baseline::pinned_deployment_tree_oid(&dep2.id).unwrap().is_some());

    let forgotten = forget_deployment_locked(&fx.store, &dep2.id, true)
        .unwrap()
        .expect("forget_deployment_locked should remove existing deployment");
    assert_eq!(forgotten.id, dep2.id);
    assert!(fx.store.get_deployment(&dep2.id).unwrap().is_none());
    assert!(baseline::pinned_deployment_tree_oid(&dep2.id).unwrap().is_none());
    assert!(Path::new(&dep2.target_path).is_dir());
    assert!(convert_copy_to_symlink(&fx.store, &dep2.id, false).is_err());
}
