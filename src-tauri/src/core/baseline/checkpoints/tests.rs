//! Universal checkpoint baselines, seeding, accept, and revert tests (sm-w5y.2).

use super::*;
use crate::commands::skills as cmd;
use crate::core::baseline::{
    base_store_path, load, local_changes, local_diff, record, summary_for_skill, BaseSource,
    FileChangeState, LocalFileChange, LocalState, Origin,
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
        let baseline = load(&id).unwrap().expect("checkpoint baseline recorded");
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
    assert_eq!(load(&legacy_local.id).unwrap(), None, "dry-run writes nothing");
    assert_eq!(load(&legacy_import.id).unwrap(), None, "dry-run writes nothing");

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
        load_record(&already_cp.id)
            .unwrap()
            .unwrap()
            .checkpoint_note
            .as_deref(),
        Some("keep me")
    );
    assert_eq!(load(&git_skill.id).unwrap(), None);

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
        load_record(&local_skill.id)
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
