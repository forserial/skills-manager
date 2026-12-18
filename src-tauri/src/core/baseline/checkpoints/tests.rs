//! Universal checkpoint baselines, seeding, accept, and revert tests (sm-w5y.2).

use super::*;
use crate::commands::skills as cmd;
use crate::core::baseline::{
    base_store_path, load, load_checkpoint, load_checkpoint_record, local_changes, local_diff,
    record, summary_for_skill, BaseSource, FileChangeState, LocalFileChange, LocalState, Origin,
};
use crate::core::installer;
use std::fs;
use std::sync::MutexGuard;
use tempfile::{tempdir, TempDir};

struct TestEnv {
    _lock: MutexGuard<'static, ()>,
    tmp: TempDir,
    store: SkillStore,
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        central_repo::set_test_config_path_override(None);
        central_repo::set_test_home_dir_override(None);
        central_repo::set_test_base_dir_override(None);
    }
}

fn test_env() -> TestEnv {
    let lock = central_repo::test_base_dir_lock();
    let tmp = tempdir().unwrap();
    central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
    central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
    central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
    fs::create_dir_all(central_repo::skills_dir()).unwrap();
    let store = SkillStore::new(&central_repo::db_path()).unwrap();
    TestEnv {
        _lock: lock,
        tmp,
        store,
    }
}

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
}

fn insert_skill(
    store: &SkillStore,
    id: &str,
    source_type: &str,
    files: &[(&str, &str)],
) -> (SkillRecord, PathBuf) {
    let dir = central_repo::skills_dir().join(id);
    write_files(&dir, files);
    let is_git = matches!(source_type, "git" | "skillssh");
    let rev = "1".repeat(40);
    let record = SkillRecord {
        id: id.to_string(),
        name: id.to_string(),
        description: None,
        source_type: source_type.to_string(),
        source_ref: is_git.then(|| "https://example.invalid/repo.git".to_string()),
        source_ref_resolved: is_git.then(|| "https://example.invalid/repo.git".to_string()),
        source_subpath: None,
        source_branch: None,
        source_revision: is_git.then(|| rev.clone()),
        remote_revision: is_git.then_some(rev),
        central_path: dir.to_string_lossy().to_string(),
        content_hash: Some(content_hash::hash_directory(&dir).unwrap()),
        enabled: true,
        created_at: 1,
        updated_at: 1,
        status: "ok".to_string(),
        update_status: if is_git { "up_to_date" } else { "local_only" }.to_string(),
        last_checked_at: None,
        last_check_error: None,
    };
    store.insert_skill(&record).unwrap();
    (record, dir)
}

#[test]
fn fresh_local_and_import_installs_record_checkpoint_and_detect_edits_with_diff() {
    let env = test_env();
    for (name, source_type) in [("local-skill", "local"), ("import-skill", "import")] {
        let src = env.tmp.path().join(format!("src-{name}"));
        write_files(
            &src,
            &[
                ("SKILL.md", &format!("---\nname: {name}\n---\nv1\n")),
                ("refs/guide.md", "initial guide\n"),
            ],
        );
        let dest = central_repo::skills_dir().join(name);
        let result = installer::install_skill_dir_to_destination(&src, name, &dest).unwrap();
        let meta = cmd::InstallSourceMetadata {
            source_type: source_type.to_string(),
            source_ref: Some(src.to_string_lossy().to_string()),
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            update_status: "local_only".to_string(),
        };
        let id = {
            let _lock = RepoLock::acquire_foreground("test").unwrap();
            cmd::store_installed_skill_unlocked(&env.store, &result, &meta, None).unwrap()
        };

        let skill = env.store.get_skill_by_id(&id).unwrap().unwrap();
        let baseline = load_checkpoint(&id)
            .unwrap()
            .expect("checkpoint baseline recorded in fork-checkpoint");
        assert_eq!(load(&id).unwrap(), None, "checkpoints must not write fork-baseline");
        assert_eq!(baseline.origin, Origin::Checkpoint);
        assert!(baseline.revision.starts_with("checkpoint:"));
        assert_eq!(summary_for_skill(&skill).unwrap().origin, Origin::Checkpoint);
        assert_eq!(
            local_changes(&env.store, &skill).unwrap().state,
            LocalState::Clean
        );

        // Simulate an in-place Hermes edit through a symlink to central_path.
        fs::write(
            dest.join("SKILL.md"),
            format!("---\nname: {name}\n---\nedited by hermes\n"),
        )
        .unwrap();

        let changes = local_changes(&env.store, &skill).unwrap();
        assert_eq!(changes.state, LocalState::Changed);
        assert_eq!(
            changes.files,
            vec![LocalFileChange {
                path: "SKILL.md".to_string(),
                state: FileChangeState::Modified,
            }]
        );

        let diff = local_diff(&env.store, &skill, None).unwrap();
        assert_eq!(diff.base_source, Some(BaseSource::BaseStore));
        let entries = diff.entries.expect("diff entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, "SKILL.md");
        assert_eq!(
            entries[0].original_text.as_deref(),
            Some(format!("---\nname: {name}\n---\nv1\n").as_str())
        );
        assert_eq!(
            entries[0].updated_text.as_deref(),
            Some(format!("---\nname: {name}\n---\nedited by hermes\n").as_str())
        );
    }
}

#[test]
fn convert_to_checkpoint_preserves_existing_base_tree_and_visible_local_edits() {
    let env = test_env();
    let (git_skill, dir) = insert_skill(
        &env.store,
        "converted",
        "git",
        &[("SKILL.md", "---\nname: converted\n---\nupstream\n")],
    );
    let upstream = record(&git_skill.id, &"1".repeat(40), Origin::Install, &dir).unwrap();

    // User edited SKILL.md locally before converting via keep-local.
    fs::write(dir.join("SKILL.md"), "---\nname: converted\n---\nmy edit\n").unwrap();

    let converted = {
        let _lock = RepoLock::acquire_foreground("test").unwrap();
        convert_to_checkpoint_unlocked(&git_skill.id, &dir).unwrap()
    };
    assert_eq!(converted.origin, Origin::Checkpoint);
    assert!(converted.revision.starts_with("checkpoint:"));
    assert_eq!(converted.tree_id, upstream.tree_id);
    assert_eq!(converted.files, upstream.files);

    // Transition DB row to local and verify the pre-existing local edit is still visible.
    env.store
        .update_skill_after_reinstall(
            &git_skill.id,
            &git_skill.name,
            None,
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            git_skill.content_hash.as_deref(),
            "local_only",
        )
        .unwrap();
    let local_skill = env.store.get_skill_by_id(&git_skill.id).unwrap().unwrap();
    let changes = local_changes(&env.store, &local_skill).unwrap();
    assert_eq!(changes.state, LocalState::Changed);
    assert_eq!(changes.files[0].path, "SKILL.md");
}

#[test]
fn seed_missing_local_checkpoints_is_idempotent_and_dry_run_matches_real_run() {
    let env = test_env();
    let (legacy_local, _) = insert_skill(
        &env.store,
        "legacy-local",
        "local",
        &[("SKILL.md", "---\nname: legacy-local\n---\nv1\n")],
    );
    let (legacy_import, _) = insert_skill(
        &env.store,
        "legacy-import",
        "import",
        &[("SKILL.md", "---\nname: legacy-import\n---\nv1\n")],
    );
    let (already_cp, _) = insert_skill(
        &env.store,
        "already-cp",
        "local",
        &[("SKILL.md", "---\nname: already-cp\n---\nv1\n")],
    );
    accept_checkpoint(&env.store, &already_cp.id, Some("keep me"), false).unwrap();
    let (git_skill, _) = insert_skill(
        &env.store,
        "upstream-git",
        "git",
        &[("SKILL.md", "---\nname: upstream-git\n---\nv1\n")],
    );

    // Before seeding, legacy local/import skills remain honestly Untracked.
    assert_eq!(
        local_changes(&env.store, &legacy_local).unwrap().state,
        LocalState::Untracked
    );
    assert_eq!(
        local_changes(&env.store, &legacy_import).unwrap().state,
        LocalState::Untracked
    );

    let dry = seed_missing_local_checkpoints(&env.store, true).unwrap();
    assert!(dry.ok && dry.dry_run);
    assert_eq!((dry.seeded, dry.skipped, dry.failed), (2, 1, 0));
    assert_eq!(load_checkpoint(&legacy_local.id).unwrap(), None, "dry-run writes nothing");
    assert_eq!(load_checkpoint(&legacy_import.id).unwrap(), None, "dry-run writes nothing");

    let real = seed_missing_local_checkpoints(&env.store, false).unwrap();
    assert!(real.ok && !real.dry_run);
    assert_eq!((real.seeded, real.skipped, real.failed), (2, 1, 0));
    assert_eq!(
        dry.skills.iter().map(|s| (&s.skill_id, s.status, &s.revision, s.file_count)).collect::<Vec<_>>(),
        real.skills.iter().map(|s| (&s.skill_id, s.status, &s.revision, s.file_count)).collect::<Vec<_>>()
    );

    // Legacy skills are now tracked & clean; already-checkpointed note untouched; git untouched.
    assert_eq!(
        local_changes(&env.store, &legacy_local).unwrap().state,
        LocalState::Clean
    );
    assert_eq!(
        local_changes(&env.store, &legacy_import).unwrap().state,
        LocalState::Clean
    );
    assert_eq!(
        load_checkpoint_record(&already_cp.id)
            .unwrap()
            .unwrap()
            .checkpoint_note
            .as_deref(),
        Some("keep me")
    );
    assert_eq!(load(&git_skill.id).unwrap(), None);
    assert_eq!(load_checkpoint(&git_skill.id).unwrap(), None);

    // Second run is a clean no-op.
    let second = seed_missing_local_checkpoints(&env.store, false).unwrap();
    assert_eq!((second.seeded, second.skipped, second.failed), (0, 3, 0));
}

#[test]
fn accept_checkpoint_advances_baseline_updates_hash_and_refuses_git_skills() {
    let env = test_env();
    let (local_skill, dir) = insert_skill(
        &env.store,
        "hermes-skill",
        "local",
        &[("SKILL.md", "---\nname: hermes-skill\n---\nv1\n")],
    );
    let initial_hash = local_skill.content_hash.clone().unwrap();
    accept_checkpoint(&env.store, &local_skill.id, None, false).unwrap();

    // Out-of-band edit (simulating Hermes editing through a symlink).
    fs::write(dir.join("SKILL.md"), "---\nname: hermes-skill\n---\nv2 from hermes\n").unwrap();
    assert_eq!(
        local_changes(&env.store, &local_skill).unwrap().state,
        LocalState::Changed
    );

    // Dry-run reports the change without modifying baseline or DB content_hash.
    let dry = accept_checkpoint(&env.store, &local_skill.id, Some("reviewed v2"), true).unwrap();
    assert!(dry.dry_run && dry.content_hash_updated);
    assert_eq!(dry.accepted_files.len(), 1);
    assert_eq!(
        env.store.get_skill_by_id(&local_skill.id).unwrap().unwrap().content_hash.as_deref(),
        Some(initial_hash.as_str())
    );
    assert_eq!(
        local_changes(&env.store, &local_skill).unwrap().state,
        LocalState::Changed
    );

    // Real accept advances baseline to Clean, persists note, and updates SQLite content_hash.
    let accepted =
        accept_checkpoint(&env.store, &local_skill.id, Some("reviewed v2"), false).unwrap();
    assert!(!accepted.dry_run && accepted.content_hash_updated);
    assert_eq!(accepted.revision, dry.revision);
    assert_eq!(accepted.checkpoint_note.as_deref(), Some("reviewed v2"));

    let updated = env.store.get_skill_by_id(&local_skill.id).unwrap().unwrap();
    let live_hash = content_hash::hash_directory(&dir).unwrap();
    assert_ne!(initial_hash, live_hash);
    assert_eq!(updated.content_hash.as_deref(), Some(live_hash.as_str()));
    assert_eq!(
        local_changes(&env.store, &updated).unwrap().state,
        LocalState::Clean
    );
    assert_eq!(
        load_checkpoint_record(&local_skill.id)
            .unwrap()
            .unwrap()
            .checkpoint_note
            .as_deref(),
        Some("reviewed v2")
    );

    // Upstream git and skillssh skills must be refused to protect 3-way merge baselines.
    for (id, source_type) in [("git-one", "git"), ("ssh-one", "skillssh")] {
        let (skill, sdir) = insert_skill(
            &env.store,
            id,
            source_type,
            &[("SKILL.md", &format!("---\nname: {id}\n---\nv1\n"))],
        );
        record(&skill.id, &"1".repeat(40), Origin::Install, &sdir).unwrap();
        let err = accept_checkpoint(&env.store, &skill.id, Some("nope"), false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("upstream") && err.contains("skills changes note"),
            "unexpected error: {err}"
        );
        assert_eq!(load(&skill.id).unwrap().unwrap().origin, Origin::Install);
    }
}

#[test]
fn revert_to_baseline_full_and_single_file_restores_and_preserves_local_only_files() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "revertable",
        "local",
        &[
            ("SKILL.md", "---\nname: revertable\n---\nv1\n"),
            ("refs/a.md", "a-v1\n"),
            ("refs/b.md", "b-v1\n"),
            (".gitignore", ".env\n"),
        ],
    );
    accept_checkpoint(&env.store, &skill.id, Some("base"), false).unwrap();

    // Edit SKILL.md & refs/a.md, delete refs/b.md, add stray.md, and add ignored .env.
    fs::write(dir.join("SKILL.md"), "---\nname: revertable\n---\nv2-edited\n").unwrap();
    fs::write(dir.join("refs/a.md"), "a-v2\n").unwrap();
    fs::remove_file(dir.join("refs/b.md")).unwrap();
    fs::write(dir.join("stray.md"), "unwanted\n").unwrap();
    fs::write(dir.join(".env"), "API_KEY=keep-me\n").unwrap();

    // Single-file dry-run + real revert restores ONLY refs/a.md and leaves everything else intact.
    let single_dry =
        revert_to_baseline(&env.store, &skill.id, Some(&["refs/a.md".to_string()]), true).unwrap();
    assert!(single_dry.dry_run);
    assert_eq!(single_dry.restored_files, vec!["refs/a.md"]);
    assert_eq!(fs::read_to_string(dir.join("refs/a.md")).unwrap(), "a-v2\n");

    let single_real =
        revert_to_baseline(&env.store, &skill.id, Some(&["refs/a.md".to_string()]), false).unwrap();
    assert_eq!(single_real.restored_files, vec!["refs/a.md"]);
    assert_eq!(fs::read_to_string(dir.join("refs/a.md")).unwrap(), "a-v1\n");
    assert_eq!(
        fs::read_to_string(dir.join("SKILL.md")).unwrap(),
        "---\nname: revertable\n---\nv2-edited\n"
    );
    assert_eq!(fs::read_to_string(dir.join(".env")).unwrap(), "API_KEY=keep-me\n");

    // Full revert dry-run matches real run, restores SKILL.md, re-adds refs/b.md,
    // deletes stray.md, and preserves ignored .env!
    let full_dry = revert_to_baseline(&env.store, &skill.id, None, true).unwrap();
    assert!(full_dry.dry_run);
    assert_eq!(full_dry.restored_files, vec!["SKILL.md"]);
    assert_eq!(full_dry.added_files, vec!["refs/b.md"]);
    assert_eq!(full_dry.deleted_files, vec!["stray.md"]);
    assert_eq!(full_dry.preserved_local_only, vec![".env"]);
    assert!(dir.join("stray.md").exists(), "dry-run must not delete files");

    let full_real = revert_to_baseline(&env.store, &skill.id, None, false).unwrap();
    assert_eq!(full_real.restored_files, full_dry.restored_files);
    assert_eq!(full_real.added_files, full_dry.added_files);
    assert_eq!(full_real.deleted_files, full_dry.deleted_files);
    assert_eq!(full_real.preserved_local_only, full_dry.preserved_local_only);

    assert_eq!(
        fs::read_to_string(dir.join("SKILL.md")).unwrap(),
        "---\nname: revertable\n---\nv1\n"
    );
    assert_eq!(fs::read_to_string(dir.join("refs/b.md")).unwrap(), "b-v1\n");
    assert!(!dir.join("stray.md").exists());
    assert_eq!(
        fs::read_to_string(dir.join(".env")).unwrap(),
        "API_KEY=keep-me\n",
        "ignored local-only file must survive full revert"
    );
    let updated_row = env.store.get_skill_by_id(&skill.id).unwrap().unwrap();
    assert_eq!(
        updated_row.content_hash.as_deref(),
        Some(content_hash::hash_directory(&dir).unwrap().as_str())
    );
}

#[test]
fn revert_refuses_to_expose_or_delete_local_only_files_and_validates_paths() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "guarded",
        "git",
        &[
            ("SKILL.md", "---\nname: guarded\n---\nupstream\n"),
            (".gitignore", "dist/\n"),
        ],
    );
    record(&skill.id, &"1".repeat(40), Origin::Install, &dir).unwrap();

    // Owner added `secret.md` to `.gitignore` and wrote `secret.md`.
    fs::write(dir.join(".gitignore"), "dist/\nsecret.md\n").unwrap();
    fs::write(dir.join("secret.md"), "TOP SECRET\n").unwrap();
    fs::write(dir.join("SKILL.md"), "---\nname: guarded\n---\nmodified\n").unwrap();

    // Reverting `.gitignore` alone (or full revert) would drop `secret.md` rule and expose it!
    for (label, paths, dry_run) in [
        ("full-dry", None, true),
        ("full-real", None, false),
        ("gitignore-dry", Some(vec![".gitignore".to_string()]), true),
        ("gitignore-real", Some(vec![".gitignore".to_string()]), false),
        ("delete-local-only", Some(vec!["secret.md".to_string()]), false),
    ] {
        let err = revert_to_baseline(&env.store, &skill.id, paths.as_deref(), dry_run)
            .expect_err(label)
            .to_string();
        assert!(
            err.contains("Revert stopped"),
            "{label}: expected safety refusal, got: {err}"
        );
    }
    assert_eq!(
        fs::read_to_string(dir.join("secret.md")).unwrap(),
        "TOP SECRET\n"
    );

    // Reverting ONLY `SKILL.md` on the upstream git skill succeeds while keeping `.gitignore` + `secret.md`!
    let reverted =
        revert_to_baseline(&env.store, &skill.id, Some(&["SKILL.md".to_string()]), false).unwrap();
    assert_eq!(reverted.baseline_origin, Origin::Install);
    assert_eq!(reverted.restored_files, vec!["SKILL.md"]);
    assert_eq!(
        fs::read_to_string(dir.join("SKILL.md")).unwrap(),
        "---\nname: guarded\n---\nupstream\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("secret.md")).unwrap(),
        "TOP SECRET\n"
    );

    // Path validation rejects traversal, absolute, empty, `.git`, and unknown paths.
    for bad in [
        vec![],
        vec!["".to_string()],
        vec!["../outside.md".to_string()],
        vec!["refs/../SKILL.md".to_string()],
        vec!["/etc/passwd".to_string()],
        vec!["C:\\Windows\\win.ini".to_string()],
        vec![".git/config".to_string()],
        vec!["does-not-exist.md".to_string()],
    ] {
        assert!(
            revert_to_baseline(&env.store, &skill.id, Some(&bad), true).is_err(),
            "expected invalid path rejection for {bad:?}"
        );
    }

    // Also ensure missing base tree in local base store fails cleanly.
    fs::remove_dir_all(base_store_path()).unwrap();
    let err = revert_to_baseline(&env.store, &skill.id, None, true)
        .unwrap_err()
        .to_string();
    assert!(err.contains("local base store"), "{err}");
}

// ── Wave 7 Round 1 regression tests (AGY-1, AGY-8.2, AGY-9, CODEX-1..6, CODEX-9, CODEX-21) ──

#[cfg(windows)]
fn create_test_dir_link(link: &Path, target: &Path) -> bool {
    if std::os::windows::fs::symlink_dir(target, link).is_ok() {
        return true;
    }
    // Fall back to an NTFS junction when developer-mode symlinks are unavailable.
    std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(unix)]
fn create_test_dir_link(link: &Path, target: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[test]
fn codex1_outside_library_central_path_refused_in_preview_and_apply() {
    let env = test_env();
    let outside = env.tmp.path().join("outside-folder");
    write_files(
        &outside,
        &[("SKILL.md", "---\nname: outside\n---\noutside-bytes\n")],
    );

    let outside_skill = SkillRecord {
        id: "outside-skill".to_string(),
        name: "outside-skill".to_string(),
        description: None,
        source_type: "local".to_string(),
        source_ref: None,
        source_ref_resolved: None,
        source_subpath: None,
        source_branch: None,
        source_revision: None,
        remote_revision: None,
        central_path: outside.to_string_lossy().to_string(),
        content_hash: Some(content_hash::hash_directory(&outside).unwrap()),
        enabled: true,
        created_at: 1,
        updated_at: 1,
        status: "ok".to_string(),
        update_status: "local_only".to_string(),
        last_checked_at: None,
        last_check_error: None,
    };
    env.store.insert_skill(&outside_skill).unwrap();

    // Seed refuses outside record in both dry-run and apply.
    for dry_run in [true, false] {
        let report = seed_missing_local_checkpoints(&env.store, dry_run).unwrap();
        assert!(!report.ok && report.failed == 1 && report.seeded == 0);
        assert!(
            report.skills[0]
                .message
                .as_deref()
                .unwrap_or("")
                .contains("outside the library"),
            "{:?}",
            report.skills[0]
        );
    }
    assert_eq!(load_checkpoint(&outside_skill.id).unwrap(), None);

    // Accept refuses outside record in both dry-run and apply.
    for dry_run in [true, false] {
        let err = accept_checkpoint(&env.store, &outside_skill.id, None, dry_run)
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the library"), "{err}");
    }

    // Revert refuses outside record identically in dry-run and apply without touching disk.
    for dry_run in [true, false] {
        let err = revert_to_baseline(&env.store, &outside_skill.id, None, dry_run)
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the library"), "{err}");
    }
    assert_eq!(
        fs::read_to_string(outside.join("SKILL.md")).unwrap(),
        "---\nname: outside\n---\noutside-bytes\n"
    );

    // A symlink inside skills_dir() pointing outside is also refused.
    let aliased_link = central_repo::skills_dir().join("aliased-skill");
    if create_test_dir_link(&aliased_link, &outside) {
        let aliased = SkillRecord {
            id: "aliased-skill".to_string(),
            name: "aliased-skill".to_string(),
            central_path: aliased_link.to_string_lossy().to_string(),
            ..outside_skill
        };
        env.store.insert_skill(&aliased).unwrap();
        for dry_run in [true, false] {
            assert!(accept_checkpoint(&env.store, &aliased.id, None, dry_run).is_err());
            assert!(revert_to_baseline(&env.store, &aliased.id, None, dry_run).is_err());
        }
    }
}

#[test]
fn agy1_dry_run_revert_writes_zero_entries_inside_skills_dir() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "dry-clean",
        "local",
        &[
            ("SKILL.md", "---\nname: dry-clean\n---\nv1\n"),
            ("refs/a.md", "a1\n"),
        ],
    );
    accept_checkpoint(&env.store, &skill.id, None, false).unwrap();
    fs::write(dir.join("SKILL.md"), "---\nname: dry-clean\n---\nv2\n").unwrap();

    // Verify `StagedRevert::new_private_outside_library` is strictly outside skills_dir().
    let stage = StagedRevert::new_private_outside_library().unwrap();
    assert!(
        !stage.root.starts_with(central_repo::skills_dir()),
        "dry-run stage must live outside skills_dir: {}",
        stage.root.display()
    );
    assert!(stage.root.starts_with(central_repo::cache_dir()));
    drop(stage);

    let list_skills_dir = || -> BTreeSet<String> {
        fs::read_dir(central_repo::skills_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    };
    let before = list_skills_dir();

    // Both full and partial dry-run revert must leave skills_dir() completely untouched.
    let full_dry = revert_to_baseline(&env.store, &skill.id, None, true).unwrap();
    assert_eq!(full_dry.restored_files, vec!["SKILL.md"]);
    assert_eq!(list_skills_dir(), before);

    let partial_dry =
        revert_to_baseline(&env.store, &skill.id, Some(&["SKILL.md".to_string()]), true).unwrap();
    assert_eq!(partial_dry.restored_files, vec!["SKILL.md"]);
    assert_eq!(list_skills_dir(), before);
    assert!(
        !before.iter().any(|name| name.contains(".staged-")),
        "no staged sibling may exist in skills_dir: {before:?}"
    );
}

#[test]
fn codex2_untrusted_synced_manifest_and_gitignore_paths_rejected_in_preview_and_apply() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "untrusted-meta",
        "local",
        &[
            ("SKILL.md", "---\nname: untrusted-meta\n---\nv1\n"),
            (".gitignore", "dist/\n"),
        ],
    );
    accept_checkpoint(&env.store, &skill.id, None, false).unwrap();
    let valid_record = load_checkpoint_record(&skill.id).unwrap().unwrap();
    let cp_path = fork_files::path_for(ForkConcern::Checkpoint, &skill.id).unwrap();

    let escape_target = central_repo::skills_dir().join("escape").join(".gitignore");
    let bad_records: Vec<(&str, BaselineRecord)> = vec![
        ("gitignore-traversal", {
            let mut r = valid_record.clone();
            r.gitignores = Some(vec![super::super::IgnoreFile {
                path: "../escape/.gitignore".to_string(),
                sha256: folded_sha256(b"pwned\n"),
                text: Some("pwned\n".to_string()),
            }]);
            r
        }),
        ("gitignore-non-leaf", {
            let mut r = valid_record.clone();
            r.gitignores = Some(vec![super::super::IgnoreFile {
                path: "SKILL.md".to_string(),
                sha256: folded_sha256(b"pwned\n"),
                text: Some("pwned\n".to_string()),
            }]);
            r
        }),
        ("manifest-traversal", {
            let mut r = valid_record.clone();
            r.baseline.files.push(BaselineFile {
                path: "../outside.md".to_string(),
                sha256: folded_sha256(b"x"),
            });
            r
        }),
        ("manifest-backslash", {
            let mut r = valid_record.clone();
            r.baseline.files.push(BaselineFile {
                path: "refs\\a.md".to_string(),
                sha256: folded_sha256(b"x"),
            });
            r
        }),
        ("manifest-drive-prefix", {
            let mut r = valid_record.clone();
            r.baseline.files.push(BaselineFile {
                path: "C:/evil.md".to_string(),
                sha256: folded_sha256(b"x"),
            });
            r
        }),
        ("manifest-git-segment", {
            let mut r = valid_record.clone();
            r.baseline.files.push(BaselineFile {
                path: ".git/config".to_string(),
                sha256: folded_sha256(b"x"),
            });
            r
        }),
        ("mismatched-skill-id", {
            let mut r = valid_record.clone();
            r.baseline.skill_id = "other-skill".to_string();
            r
        }),
    ];

    fs::write(dir.join("SKILL.md"), "---\nname: untrusted-meta\n---\nv2\n").unwrap();
    for (label, bad) in bad_records {
        fs::write(&cp_path, serde_json::to_vec(&bad).unwrap()).unwrap();
        for dry_run in [true, false] {
            assert!(
                revert_to_baseline(&env.store, &skill.id, None, dry_run).is_err(),
                "{label} (dry_run={dry_run}) must fail closed"
            );
            assert!(
                !escape_target.exists(),
                "{label} wrote outside staging on dry_run={dry_run}"
            );
        }
    }
}

#[test]
fn codex3_agy9_partial_revert_preserves_unselected_symlink_and_nested_git() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "linked-skill",
        "local",
        &[
            ("SKILL.md", "---\nname: linked-skill\n---\nv1\n"),
            ("refs/keep.md", "keep-v1\n"),
        ],
    );
    accept_checkpoint(&env.store, &skill.id, None, false).unwrap();

    // Add unselected intra-skill symlink `assets` and nested `sample/.git/HEAD`,
    // plus edit both SKILL.md and refs/keep.md.
    let shared_assets = env.tmp.path().join("shared-assets");
    write_files(&shared_assets, &[("logo.txt", "brand\n")]);
    let assets_link = dir.join("assets");
    let link_created = create_test_dir_link(&assets_link, &shared_assets);
    assert!(link_created, "test requires creating a dir symlink or junction");

    write_files(&dir, &[("sample/.git/HEAD", "ref: refs/heads/main\n")]);
    fs::write(dir.join("SKILL.md"), "---\nname: linked-skill\n---\nv2-edited\n").unwrap();
    fs::write(dir.join("refs/keep.md"), "keep-v2-edited\n").unwrap();

    // Partial revert of ONLY SKILL.md must restore SKILL.md while preserving
    // `refs/keep.md`, the `assets` symlink, and `sample/.git/HEAD`.
    let partial =
        revert_to_baseline(&env.store, &skill.id, Some(&["SKILL.md".to_string()]), false).unwrap();
    assert_eq!(partial.restored_files, vec!["SKILL.md"]);
    assert_eq!(
        fs::read_to_string(dir.join("SKILL.md")).unwrap(),
        "---\nname: linked-skill\n---\nv1\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("refs/keep.md")).unwrap(),
        "keep-v2-edited\n"
    );
    assert!(
        fs::symlink_metadata(&assets_link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "unselected intra-skill symlink must remain a symlink"
    );
    assert_eq!(
        fs::read_to_string(assets_link.join("logo.txt")).unwrap(),
        "brand\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("sample/.git/HEAD")).unwrap(),
        "ref: refs/heads/main\n",
        "nested .git metadata must survive partial revert"
    );

    // Full revert must preflight and refuse (both dry-run and apply) while
    // unrepresented symlink / nested .git entries are present.
    for dry_run in [true, false] {
        let err = revert_to_baseline(&env.store, &skill.id, None, dry_run)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unrepresented entries")
                && (err.contains("assets") || err.contains("sample/.git")),
            "dry_run={dry_run}: {err}"
        );
    }
    assert!(fs::symlink_metadata(&assets_link).is_ok());
    assert!(dir.join("sample/.git/HEAD").is_file());
}

#[test]
fn codex4_case_insensitive_operand_restores_and_case_only_rename_restores_exact_spelling() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "case-skill",
        "local",
        &[
            ("SKILL.md", "---\nname: case-skill\n---\nv1\n"),
            ("Guide.md", "baseline guide\n"),
        ],
    );
    if !dir_is_case_insensitive(&dir) {
        return;
    }
    accept_checkpoint(&env.store, &skill.id, None, false).unwrap();

    // Part A: edit Guide.md and request lowercase `guide.md` -> must RESTORE
    // `Guide.md`, NEVER enter the deletion branch and delete it!
    fs::write(dir.join("Guide.md"), "edited guide\n").unwrap();
    let dry =
        revert_to_baseline(&env.store, &skill.id, Some(&["guide.md".to_string()]), true).unwrap();
    assert_eq!(dry.restored_files, vec!["Guide.md"]);
    assert!(dry.deleted_files.is_empty(), "must never delete Guide.md: {dry:?}");

    let applied =
        revert_to_baseline(&env.store, &skill.id, Some(&["guide.md".to_string()]), false).unwrap();
    assert_eq!(applied.restored_files, vec!["Guide.md"]);
    assert!(applied.deleted_files.is_empty());
    assert_eq!(fs::read_to_string(dir.join("Guide.md")).unwrap(), "baseline guide\n");

    // Part B: case-only rename `Guide.md` -> `guide.md` (same bytes) and revert
    // via `--file Guide.md` -> directory enumeration must report `Guide.md`!
    let tmp_name = dir.join("guide-tmp.md");
    fs::rename(dir.join("Guide.md"), &tmp_name).unwrap();
    fs::rename(&tmp_name, dir.join("guide.md")).unwrap();

    let names_of = |d: &Path| -> BTreeSet<String> {
        fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    };
    assert!(names_of(&dir).contains("guide.md"));
    assert!(!names_of(&dir).contains("Guide.md"));

    let renamed =
        revert_to_baseline(&env.store, &skill.id, Some(&["Guide.md".to_string()]), false).unwrap();
    assert_eq!(renamed.restored_files, vec!["Guide.md"]);
    assert!(renamed.deleted_files.is_empty());
    let final_names = names_of(&dir);
    assert!(
        final_names.contains("Guide.md"),
        "expected exact baseline spelling Guide.md, got {final_names:?}"
    );
    assert_eq!(fs::read_to_string(dir.join("Guide.md")).unwrap(), "baseline guide\n");

    // Part C: synthetic case collision in baseline is rejected on case-insensitive volumes.
    let mut colliding_blobs = BTreeMap::new();
    colliding_blobs.insert("Guide.md".to_string(), (b"a".to_vec(), false));
    colliding_blobs.insert("guide.md".to_string(), (b"b".to_vec(), false));
    assert!(ensure_no_baseline_case_collisions(&colliding_blobs, &BTreeMap::new()).is_err());
}

#[test]
fn codex5_agy9_revert_protects_diverged_copy_target_and_refreshes_clean_and_gitignore_only() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "copy-guarded",
        "local",
        &[
            ("SKILL.md", "---\nname: copy-guarded\n---\nA\n"),
            (".gitignore", "dist/\nbuild/\n"),
        ],
    );
    accept_checkpoint(&env.store, &skill.id, None, false).unwrap();

    // Edit library to B, deploy to two global copy targets, then edit one target independently.
    fs::write(dir.join("SKILL.md"), "---\nname: copy-guarded\n---\nB\n").unwrap();
    let pre_hash = content_hash::hash_directory(&dir).unwrap();
    refresh_skill_content_hash(&env.store, &skill, &pre_hash).unwrap();

    let clean_copy = env.tmp.path().join("agent-clean/copy-guarded");
    let diverged_copy = env.tmp.path().join("agent-diverged/copy-guarded");
    for (tid, tool, target_dir) in [
        ("t-clean", "claude_code", &clean_copy),
        ("t-diverged", "cursor", &diverged_copy),
    ] {
        sync_engine::sync_skill(
            &dir,
            target_dir,
            sync_engine::SyncMode::Copy,
            sync_engine::ReplacePolicy::NoClobber,
        )
        .unwrap();
        env.store
            .insert_target(&SkillTargetRecord {
                id: tid.to_string(),
                skill_id: skill.id.clone(),
                tool: tool.to_string(),
                target_path: target_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: Some(pre_hash.clone()),
            })
            .unwrap();
    }
    fs::write(
        diverged_copy.join("SKILL.md"),
        "---\nname: copy-guarded\n---\nindependent agent edit\n",
    )
    .unwrap();

    // Dry-run reports the diverged copy target and leaves both copies untouched.
    let dry = revert_to_baseline(&env.store, &skill.id, None, true).unwrap();
    assert_eq!(
        dry.skipped_diverged_targets,
        vec![diverged_copy.to_string_lossy().to_string()]
    );
    assert!(fs::read_to_string(clean_copy.join("SKILL.md")).unwrap().contains("\nB\n"));

    // Real revert restores library, refreshes clean_copy, and preserves diverged_copy!
    let applied = revert_to_baseline(&env.store, &skill.id, None, false).unwrap();
    assert_eq!(
        applied.skipped_diverged_targets,
        vec![diverged_copy.to_string_lossy().to_string()]
    );
    assert!(fs::read_to_string(dir.join("SKILL.md")).unwrap().contains("\nA\n"));
    assert!(
        fs::read_to_string(clean_copy.join("SKILL.md"))
            .unwrap()
            .contains("\nA\n"),
        "clean copy target must be refreshed"
    );
    assert!(
        fs::read_to_string(diverged_copy.join("SKILL.md"))
            .unwrap()
            .contains("independent agent edit"),
        "diverged copy target must never be overwritten"
    );

    // CODEX-5 retry case: simulate a stale clean copy left behind after library already matches baseline.
    fs::write(clean_copy.join("SKILL.md"), "---\nname: copy-guarded\n---\nB\n").unwrap();
    env.store
        .insert_target(&SkillTargetRecord {
            id: "t-clean".to_string(),
            skill_id: skill.id.clone(),
            tool: "claude_code".to_string(),
            target_path: clean_copy.to_string_lossy().to_string(),
            mode: "copy".to_string(),
            status: "ok".to_string(),
            synced_at: Some(1),
            last_error: None,
            source_hash: Some(pre_hash.clone()),
        })
        .unwrap();
    let retried = revert_to_baseline(&env.store, &skill.id, None, false).unwrap();
    assert!(retried.restored_files.is_empty());
    assert!(
        fs::read_to_string(clean_copy.join("SKILL.md"))
            .unwrap()
            .contains("\nA\n"),
        "retry must refresh clean stale copy even when library already matches baseline"
    );

    // AGY-9 part 1: `.gitignore`-only revert (restoring a removed baseline rule so
    // exposure guard allows it) refreshes clean copy targets even though content_hash is unchanged.
    fs::write(dir.join(".gitignore"), "dist/\n").unwrap();
    fs::write(clean_copy.join(".gitignore"), "dist/\n").unwrap();
    let ig_revert =
        revert_to_baseline(&env.store, &skill.id, Some(&[".gitignore".to_string()]), false)
            .unwrap();
    assert_eq!(ig_revert.restored_files, vec![".gitignore"]);
    assert_eq!(fs::read_to_string(dir.join(".gitignore")).unwrap(), "dist/\nbuild/\n");
    assert_eq!(
        fs::read_to_string(clean_copy.join(".gitignore")).unwrap(),
        "dist/\nbuild/\n",
        "clean copy target must receive reverted .gitignore"
    );
}

#[test]
fn codex6_agy8_unavailable_base_store_fails_closed_preserving_prior_checkpoint_and_notes() {
    let env = test_env();

    // AGY-8.2: non-ASCII revision truncation must never panic.
    let non_ascii = "é".repeat(20);
    assert_eq!(checkpoint_revision(&non_ascii), format!("checkpoint:{}", "é".repeat(12)));

    let (skill, dir) = insert_skill(
        &env.store,
        "atomic-cp",
        "local",
        &[("SKILL.md", "---\nname: atomic-cp\n---\nv1\n")],
    );
    let initial = accept_checkpoint(&env.store, &skill.id, Some("good base"), false).unwrap();
    let before_record = load_checkpoint_record(&skill.id).unwrap().unwrap();
    assert!(before_record.baseline.tree_id.is_some());
    assert_eq!(
        before_record.baseline.content_hash.as_deref(),
        Some(content_hash::hash_directory(&dir).unwrap().as_str()),
        "single-pass snapshot hash must match content_hash::hash_directory"
    );

    // Edit skill and attach a change note.
    fs::write(dir.join("SKILL.md"), "---\nname: atomic-cp\n---\nv2\n").unwrap();
    fork_files::write(
        ForkConcern::Notes,
        &skill.id,
        &serde_json::json!({
            "skill_id": skill.id,
            "notes": [{ "path": "SKILL.md", "note": "keep this note on error", "updated_at": 1 }]
        }),
    )
    .unwrap();

    // Make `baselines.git` unavailable by replacing it with a plain file.
    let store_path = base_store_path();
    fs::remove_dir_all(&store_path).unwrap();
    fs::write(&store_path, "blocked").unwrap();

    let err = accept_checkpoint(&env.store, &skill.id, Some("should fail"), false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("baseline object store"), "{err}");

    // Prior valid checkpoint and change notes must remain untouched.
    let after_record = load_checkpoint_record(&skill.id).unwrap().unwrap();
    assert_eq!(after_record, before_record);
    assert_eq!(after_record.baseline.revision, initial.revision);
    assert!(
        fork_files::read::<serde_json::Value>(ForkConcern::Notes, &skill.id)
            .unwrap()
            .is_some(),
        "stale notes must not be cleared when checkpoint creation fails"
    );

    // Corrupt checkpoint manifest must be reported as Failed during seed and never overwritten.
    fs::remove_file(&store_path).unwrap();
    let cp_path = fork_files::path_for(ForkConcern::Checkpoint, &skill.id).unwrap();
    fs::write(&cp_path, "{corrupt json").unwrap();
    let seed = seed_missing_local_checkpoints(&env.store, false).unwrap();
    assert!(!seed.ok && seed.failed == 1 && seed.seeded == 0);
    assert_eq!(fs::read_to_string(&cp_path).unwrap(), "{corrupt json");
}

#[test]
fn codex9_concurrent_edit_during_staging_preserved_or_refused() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "concurrent-skill",
        "local",
        &[
            ("SKILL.md", "---\nname: concurrent-skill\n---\nv1\n"),
            ("refs/other.md", "other-v1\n"),
        ],
    );
    accept_checkpoint(&env.store, &skill.id, None, false).unwrap();
    fs::write(dir.join("SKILL.md"), "---\nname: concurrent-skill\n---\nv2\n").unwrap();

    // Partial revert + concurrent edit to an UNSELECTED file -> revert succeeds
    // AND the unselected edit is preserved intact!
    set_before_publish_hook(Some(Box::new(|lib: &Path| {
        fs::write(lib.join("refs/other.md"), "live hermes edit\n").unwrap();
    })));
    let partial_ok =
        revert_to_baseline(&env.store, &skill.id, Some(&["SKILL.md".to_string()]), false).unwrap();
    assert_eq!(partial_ok.restored_files, vec!["SKILL.md"]);
    assert_eq!(
        fs::read_to_string(dir.join("SKILL.md")).unwrap(),
        "---\nname: concurrent-skill\n---\nv1\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("refs/other.md")).unwrap(),
        "live hermes edit\n",
        "concurrent edit to unselected file must survive partial revert"
    );

    // Partial revert + concurrent edit to the SELECTED file -> refused & live edit preserved!
    fs::write(dir.join("SKILL.md"), "---\nname: concurrent-skill\n---\nv2\n").unwrap();
    set_before_publish_hook(Some(Box::new(|lib: &Path| {
        fs::write(lib.join("SKILL.md"), "---\nname: concurrent-skill\n---\nlate-write\n").unwrap();
    })));
    let partial_err =
        revert_to_baseline(&env.store, &skill.id, Some(&["SKILL.md".to_string()]), false)
            .unwrap_err()
            .to_string();
    assert!(partial_err.contains("changed externally"), "{partial_err}");
    assert_eq!(
        fs::read_to_string(dir.join("SKILL.md")).unwrap(),
        "---\nname: concurrent-skill\n---\nlate-write\n"
    );

    // Full revert + concurrent external edit between stage and swap -> rolled back & preserved!
    set_before_publish_hook(Some(Box::new(|lib: &Path| {
        fs::write(lib.join("late-new.md"), "brand new file\n").unwrap();
    })));
    let full_err = revert_to_baseline(&env.store, &skill.id, None, false)
        .unwrap_err()
        .to_string();
    assert!(full_err.contains("changed externally"), "{full_err}");
    assert_eq!(
        fs::read_to_string(dir.join("late-new.md")).unwrap(),
        "brand new file\n",
        "concurrent new file must survive rolled-back full revert"
    );
}

#[test]
fn codex21_mode_only_change_detected_by_restore_planner() {
    // Shared planner test runs on every platform (including Windows).
    assert_eq!(
        classify_restore_action("run.sh", b"#!/bin/sh\n", true, Some(("run.sh", b"#!/bin/sh\n", false)), true),
        RestoreKind::Restore,
        "chmod -x drift must be planned as Restore"
    );
    assert_eq!(
        classify_restore_action("run.sh", b"#!/bin/sh\n", false, Some(("run.sh", b"#!/bin/sh\n", true)), true),
        RestoreKind::Restore,
        "chmod +x drift must be planned as Restore"
    );
    assert_eq!(
        classify_restore_action("run.sh", b"#!/bin/sh\n", true, Some(("run.sh", b"#!/bin/sh\n", true)), true),
        RestoreKind::Unchanged
    );
}

#[cfg(unix)]
#[test]
fn codex21_unix_chmod_only_reverts_in_both_directions_and_preserves_dir_modes() {
    use std::os::unix::fs::PermissionsExt;

    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "mode-skill",
        "local",
        &[
            ("SKILL.md", "---\nname: mode-skill\n---\nv1\n"),
            ("bin/tool.sh", "#!/bin/sh\necho hi\n"),
            ("docs/note.md", "plain\n"),
        ],
    );
    fs::set_permissions(dir.join("bin/tool.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(dir.join("docs/note.md"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(dir.join("docs"), fs::Permissions::from_mode(0o700)).unwrap();
    accept_checkpoint(&env.store, &skill.id, None, false).unwrap();

    // Flip both directions (mode-only, zero byte edits).
    fs::set_permissions(dir.join("bin/tool.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(dir.join("docs/note.md"), fs::Permissions::from_mode(0o755)).unwrap();

    // Partial revert restores bin/tool.sh (+x) while preserving docs/ 0o700 mode.
    let p1 = revert_to_baseline(&env.store, &skill.id, Some(&["bin/tool.sh".to_string()]), false)
        .unwrap();
    assert_eq!(p1.restored_files, vec!["bin/tool.sh"]);
    assert_ne!(fs::metadata(dir.join("bin/tool.sh")).unwrap().permissions().mode() & 0o111, 0);
    assert_eq!(fs::metadata(dir.join("docs")).unwrap().permissions().mode() & 0o777, 0o700);

    // Partial revert clears exec bit on docs/note.md (-x).
    let p2 = revert_to_baseline(&env.store, &skill.id, Some(&["docs/note.md".to_string()]), false)
        .unwrap();
    assert_eq!(p2.restored_files, vec!["docs/note.md"]);
    assert_eq!(fs::metadata(dir.join("docs/note.md")).unwrap().permissions().mode() & 0o111, 0);

    // Full revert restores both directions and preserves docs/ 0o700 mode.
    fs::set_permissions(dir.join("bin/tool.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(dir.join("docs/note.md"), fs::Permissions::from_mode(0o755)).unwrap();
    let full = revert_to_baseline(&env.store, &skill.id, None, false).unwrap();
    assert_eq!(full.restored_files, vec!["bin/tool.sh", "docs/note.md"]);
    assert_ne!(fs::metadata(dir.join("bin/tool.sh")).unwrap().permissions().mode() & 0o111, 0);
    assert_eq!(fs::metadata(dir.join("docs/note.md")).unwrap().permissions().mode() & 0o111, 0);
    assert_eq!(fs::metadata(dir.join("docs")).unwrap().permissions().mode() & 0o777, 0o700);
}

#[test]
fn r2_b1_copy_refresh_preserves_copy_only_git_repository_metadata() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "git-copy-skill",
        "local",
        &[("SKILL.md", "---\nname: git-copy-skill\n---\nv1\n")],
    );
    accept_checkpoint(&env.store, &skill.id, None, false).unwrap();

    // Edit library and sync a copy target to the edited state.
    fs::write(dir.join("SKILL.md"), "---\nname: git-copy-skill\n---\nv2\n").unwrap();
    let pre_hash = content_hash::hash_directory(&dir).unwrap();
    let copy_dir = env.tmp.path().join("agent-copy-with-git");
    sync_engine::sync_skill(
        &dir,
        &copy_dir,
        sync_engine::SyncMode::Copy,
        sync_engine::ReplacePolicy::Recorded { mode: "copy" },
    )
    .unwrap();

    // Initialize an independent Git repository inside the copy target.
    git2::Repository::init(&copy_dir).unwrap();
    let head_path = copy_dir.join(".git").join("HEAD");
    assert!(head_path.is_file(), "scratch copy repo must have .git/HEAD");
    let head_before = fs::read_to_string(&head_path).unwrap();

    env.store
        .insert_target(&SkillTargetRecord {
            id: "t-git-copy".to_string(),
            skill_id: skill.id.clone(),
            tool: "claude_code".to_string(),
            target_path: copy_dir.to_string_lossy().to_string(),
            mode: "copy".to_string(),
            status: "ok".to_string(),
            synced_at: Some(1),
            last_error: None,
            source_hash: Some(pre_hash),
        })
        .unwrap();

    // Dry-run preview must report the copy target as skipped/protected.
    let preview = revert_to_baseline(&env.store, &skill.id, None, true).unwrap();
    assert_eq!(
        preview.skipped_diverged_targets,
        vec![copy_dir.to_string_lossy().to_string()],
        "dry-run must classify copy target with .git metadata as skipped"
    );

    // Apply must also skip replacing the copy target and preserve its .git/HEAD.
    let applied = revert_to_baseline(&env.store, &skill.id, None, false).unwrap();
    assert_eq!(
        applied.skipped_diverged_targets,
        vec![copy_dir.to_string_lossy().to_string()],
        "apply must classify copy target with .git metadata as skipped"
    );
    assert!(head_path.is_file(), "copy target .git/HEAD must survive revert");
    assert_eq!(fs::read_to_string(&head_path).unwrap(), head_before);
    assert!(
        fs::read_to_string(copy_dir.join("SKILL.md"))
            .unwrap()
            .contains("\nv2\n"),
        "skipped copy target must remain untouched"
    );
    assert!(
        fs::read_to_string(dir.join("SKILL.md"))
            .unwrap()
            .contains("\nv1\n"),
        "library copy itself must still revert to baseline"
    );
}

#[test]
fn r2_m1_revert_preview_and_apply_refuse_manifest_inconsistent_with_base_tree() {
    let env = test_env();
    let (skill, dir) = insert_skill(
        &env.store,
        "manifest-mismatch",
        "local",
        &[("SKILL.md", "---\nname: manifest-mismatch\n---\nv1\n")],
    );
    accept_checkpoint(&env.store, &skill.id, None, false).unwrap();
    fs::write(dir.join("SKILL.md"), "---\nname: manifest-mismatch\n---\nv2\n").unwrap();

    // Tamper with ONLY the recorded SHA-256 digest in the synced checkpoint manifest
    // while keeping a valid-length hex digest and valid tree_id.
    let mut tampered = load_checkpoint_record(&skill.id).unwrap().unwrap();
    tampered.baseline.files[0].sha256 = "0".repeat(64);
    fork_files::write(ForkConcern::Checkpoint, &skill.id, &tampered).unwrap();

    // Full preview and apply must both refuse.
    let full_preview_err = revert_to_baseline(&env.store, &skill.id, None, true)
        .unwrap_err()
        .to_string();
    assert!(
        full_preview_err.contains("contradicts local base tree"),
        "unexpected full preview error: {full_preview_err}"
    );
    let full_apply_err = revert_to_baseline(&env.store, &skill.id, None, false)
        .unwrap_err()
        .to_string();
    assert!(
        full_apply_err.contains("contradicts local base tree"),
        "unexpected full apply error: {full_apply_err}"
    );

    // Partial preview and apply must also refuse, leaving live bytes untouched.
    let partial_preview_err =
        revert_to_baseline(&env.store, &skill.id, Some(&["SKILL.md".to_string()]), true)
            .unwrap_err()
            .to_string();
    assert!(
        partial_preview_err.contains("contradicts local base tree"),
        "unexpected partial preview error: {partial_preview_err}"
    );
    let partial_apply_err =
        revert_to_baseline(&env.store, &skill.id, Some(&["SKILL.md".to_string()]), false)
            .unwrap_err()
            .to_string();
    assert!(
        partial_apply_err.contains("contradicts local base tree"),
        "unexpected partial apply error: {partial_apply_err}"
    );
    assert!(
        fs::read_to_string(dir.join("SKILL.md"))
            .unwrap()
            .contains("\nv2\n"),
        "live skill must remain untouched when manifest contradicts base tree"
    );
}
