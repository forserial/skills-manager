//! sm-69q.18: the CLI's `git restore`, `git clone` and `git pull` change the
//! library on disk, and the app (another process, the same database) rewrites
//! the metadata from that database on its next write. Unless the CLI reindexed
//! inside the lock that changed the disk, the app's rewrite runs on a database
//! that does not know the skills the operation brought in, and
//! `remove_stale_metadata_files` deletes their records.
//!
//! Each case runs as a probe in a child test process (the library root is
//! process-wide state). The app is stood in for by a second `SkillStore` on the
//! same database file doing what its auto-backup does first:
//! `write_all_from_db`.

use super::*;
use std::fs;
use std::process::Command;
use tempfile::tempdir;

const PROBE_ENV: &str = "SKILLS_MANAGER_CLI_STALE_DB_PROBE";

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=t@t", "-c", "user.name=t", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn run_probe(probe: &str) {
    let root = tempdir().unwrap();
    let name = format!("{}::{probe}", module_path!().split_once("::").unwrap().1);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--ignored", "--nocapture", "--test-threads=1"])
        .env(PROBE_ENV, root.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn probe_root() -> Option<PathBuf> {
    std::env::var_os(PROBE_ENV).map(PathBuf::from)
}

/// A scratch library at `root/<name>`, opened the way the CLI opens one.
fn open_library(root: &Path, name: &str) -> Arc<SkillStore> {
    let lib = root.join(name);
    central_repo::set_runtime_base_dir_override(Some(lib.join("base")));
    central_repo::set_runtime_skills_dir_override(Some(lib.join("skills")));
    app_state::initialize_cli_store().unwrap()
}

/// The running app: its own connection to the library's database.
fn app_store() -> SkillStore {
    SkillStore::new(&central_repo::db_path()).unwrap()
}

/// A skill added the app's way: folder, record, metadata.
fn add_skill(store: &SkillStore, id: &str) {
    let dir = central_repo::skills_dir().join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), format!("---\nname: {id}\n---\nbody\n")).unwrap();
    let now = 1;
    store
        .insert_skill(&app_lib::core::skill_store::SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: "local".to_string(),
            source_ref: None,
            source_ref_resolved: None,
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
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        })
        .unwrap();
    sync_metadata::write_all_from_db(store).unwrap();
}

fn record_file(id: &str) -> PathBuf {
    central_repo::skills_dir()
        .join(".skills-manager")
        .join("skills")
        .join(format!("{id}.json"))
}

fn git(command: GitCommand, store: &SkillStore) {
    run_git(GitArgs { command }, store, false, true).unwrap();
}

/// A library that backs up to a bare remote, with `ids` installed and pushed.
fn library_with_remote(root: &Path, name: &str, ids: &[&str]) -> (Arc<SkillStore>, PathBuf) {
    let remote = root.join("remote.git");
    if !remote.exists() {
        git_in(root, &["init", "-q", "--bare", "-b", "main", remote.to_str().unwrap()]);
    }
    let store = open_library(root, name);
    // Both devices must use the same fixture bytes regardless of Git defaults.
    fs::write(central_repo::skills_dir().join(".gitattributes"), "* -text\n").unwrap();
    git(GitCommand::Init, &store);
    for id in ids {
        add_skill(&store, id);
    }
    let skills = central_repo::skills_dir();
    git_backup::commit_all(&skills, "skills").unwrap();
    git_in(&skills, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git_in(&skills, &["push", "-q", "-u", "origin", "HEAD:main"]);
    (store, remote)
}

// ── git restore ──

#[test]
fn git_restore_leaves_the_restored_skills_with_their_records() {
    run_probe("git_restore_probe");
}

#[test]
#[ignore = "run by git_restore_leaves_the_restored_skills_with_their_records in a child process"]
fn git_restore_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root, "lib");
    git(GitCommand::Init, &store);
    add_skill(&store, "kept");
    add_skill(&store, "returning");
    let skills = central_repo::skills_dir();
    git_backup::commit_all(&skills, "two skills").unwrap();
    let tag = git_backup::create_snapshot_tag(&skills).unwrap();

    // The skill is removed (folder, record, metadata) and that is backed up.
    fs::remove_dir_all(skills.join("returning")).unwrap();
    store.delete_skill("returning").unwrap();
    sync_metadata::write_all_from_db(&store).unwrap();
    git_backup::commit_all(&skills, "removed").unwrap();
    assert!(!record_file("returning").exists());

    // `skills-manager-cli git restore <tag>` brings it back on disk...
    git(GitCommand::Restore { tag }, &store);
    assert!(skills.join("returning").join("SKILL.md").is_file());
    assert!(record_file("returning").is_file());

    // ...and the app's next metadata write must not take its record away.
    sync_metadata::write_all_from_db(&app_store()).unwrap();
    assert!(
        record_file("returning").is_file(),
        "the restored skill's record was deleted by the app's next write"
    );
    assert!(app_store().get_skill_by_id("returning").unwrap().is_some());
    assert!(record_file("kept").is_file());
}

// ── git clone ──

#[test]
fn git_clone_leaves_the_cloned_skills_with_their_records() {
    run_probe("git_clone_probe");
}

#[test]
#[ignore = "run by git_clone_leaves_the_cloned_skills_with_their_records in a child process"]
fn git_clone_probe() {
    let Some(root) = probe_root() else { return };
    let (_a, remote) = library_with_remote(&root, "a", &["from-a"]);

    // Device B: a fresh library, connected by `skills-manager-cli git clone`.
    let b = open_library(&root, "b");
    git(GitCommand::Clone { url: remote.to_string_lossy().to_string() }, &b);
    assert!(record_file("from-a").is_file());

    sync_metadata::write_all_from_db(&app_store()).unwrap();
    assert!(
        record_file("from-a").is_file(),
        "the cloned skill's record was deleted by the app's next write"
    );
    assert!(app_store().get_skill_by_id("from-a").unwrap().is_some());
}

// ── a failed reindex after git restore or git clone (sm-1pg.3) ──
//
// The CLI's clone and restore take the app's steps (24f74cd) but stay inside
// the reindex guard: a reindex that fails leaves its marker beside the
// database, and while it is there a metadata write deletes no record.

/// The marker `reindex_guard` leaves beside the database.
fn reindex_failed_marker() -> PathBuf {
    central_repo::base_dir().join(".skills-manager.reindex-failed")
}

fn scenario_file(id: &str) -> PathBuf {
    central_repo::skills_dir()
        .join(".skills-manager")
        .join("scenarios")
        .join(format!("{id}.json"))
}

/// Two presets named "Review" in the metadata, as two devices that each made
/// one leave them. `scenarios.name` is UNIQUE, so a reindex fails on them.
fn write_clashing_presets(store: &SkillStore) {
    store
        .insert_scenario(&app_lib::core::skill_store::ScenarioRecord {
            id: "review-a".to_string(),
            name: "Review".to_string(),
            description: None,
            icon: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        })
        .unwrap();
    sync_metadata::write_all_from_db(store).unwrap();
    let first = fs::read_to_string(scenario_file("review-a")).unwrap();
    fs::write(scenario_file("review-b"), first.replace("review-a", "review-b")).unwrap();
}

fn run_git_command(command: GitCommand, store: &SkillStore) -> anyhow::Result<()> {
    run_git(GitArgs { command }, store, false, true)
}

#[test]
fn a_failed_reindex_after_git_restore_keeps_the_records() {
    run_probe("failed_restore_reindex_probe");
}

#[test]
#[ignore = "run by a_failed_reindex_after_git_restore_keeps_the_records in a child process"]
fn failed_restore_reindex_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root, "lib");
    git(GitCommand::Init, &store);
    add_skill(&store, "kept");
    add_skill(&store, "returning");
    write_clashing_presets(&store);
    let skills = central_repo::skills_dir();
    // Committed as is: `git commit` would write the metadata from the
    // database first and drop the second preset.
    git_backup::commit_all(&skills, "a snapshot the reindex cannot take in").unwrap();
    let tag = git_backup::create_snapshot_tag(&skills).unwrap();

    fs::remove_dir_all(skills.join("returning")).unwrap();
    store.delete_skill("returning").unwrap();
    store.delete_scenario("review-a").unwrap();
    sync_metadata::write_all_from_db(&store).unwrap();
    git_backup::commit_all(&skills, "removed").unwrap();
    assert!(!record_file("returning").exists());

    let err = run_git_command(GitCommand::Restore { tag }, &store).unwrap_err();
    assert!(format!("{err:#}").contains("UNIQUE"), "{err:#}");
    assert!(reindex_failed_marker().is_file(), "the failed reindex left no marker");
    assert!(skills.join("returning").join("SKILL.md").is_file());

    sync_metadata::write_all_from_db(&app_store()).unwrap();
    assert!(
        record_file("returning").is_file(),
        "a metadata write deleted a restored record while the reindex had failed"
    );
    assert!(scenario_file("review-b").is_file());
}

#[test]
fn a_failed_reindex_after_git_clone_keeps_the_records() {
    run_probe("failed_clone_reindex_probe");
}

#[test]
#[ignore = "run by a_failed_reindex_after_git_clone_keeps_the_records in a child process"]
fn failed_clone_reindex_probe() {
    let Some(root) = probe_root() else { return };
    let (a, remote) = library_with_remote(&root, "a", &["from-a"]);
    write_clashing_presets(&a);
    let a_skills = central_repo::skills_dir();
    git_backup::commit_all(&a_skills, "clashing presets").unwrap();
    git_in(&a_skills, &["push", "-q", "origin", "HEAD:main"]);

    let b = open_library(&root, "b");
    let url = remote.to_string_lossy().to_string();
    let err = run_git_command(GitCommand::Clone { url }, &b).unwrap_err();
    assert!(format!("{err:#}").contains("UNIQUE"), "{err:#}");
    assert!(reindex_failed_marker().is_file(), "the failed reindex left no marker");
    assert!(record_file("from-a").is_file());

    sync_metadata::write_all_from_db(&app_store()).unwrap();
    assert!(
        record_file("from-a").is_file(),
        "a metadata write deleted a cloned record while the reindex had failed"
    );
    assert!(scenario_file("review-a").is_file() && scenario_file("review-b").is_file());
}

// ── git pull ──

#[test]
fn git_pull_reindexes_inside_the_lock_that_pulled() {
    run_probe("git_pull_probe");
}

/// The repo lock stamps the operation that holds it into the lock file, and
/// the file keeps the last stamp. A pull that reindexes under a lock of its
/// own leaves "reindex sync metadata" there; between the two locks the app
/// can take the lock and write the metadata from the pre-pull database,
/// deleting the records of the skills the pull brought in.
#[test]
#[ignore = "run by git_pull_reindexes_inside_the_lock_that_pulled in a child process"]
fn git_pull_probe() {
    let Some(root) = probe_root() else { return };
    let (a, remote) = library_with_remote(&root, "a", &["first"]);

    let b = open_library(&root, "b");
    git(GitCommand::Clone { url: remote.to_string_lossy().to_string() }, &b);
    sync_metadata::reindex_from_metadata(&b).unwrap();

    // Device A adds a skill and backs it up.
    let _ = open_library(&root, "a");
    add_skill(&a, "second");
    let a_skills = central_repo::skills_dir();
    git_backup::commit_all(&a_skills, "second").unwrap();
    git_in(&a_skills, &["push", "-q", "origin", "HEAD:main"]);

    // Device B pulls through the CLI.
    let _ = open_library(&root, "b");
    git(GitCommand::Pull, &b);
    assert!(record_file("second").is_file());
    assert!(b.get_skill_by_id("second").unwrap().is_some());

    let stamp = fs::read_to_string(central_repo::base_dir().join(".skills-manager.lock")).unwrap();
    assert!(
        stamp.contains("operation=git pull"),
        "the pull released its lock before the reindex: {stamp}"
    );

    sync_metadata::write_all_from_db(&app_store()).unwrap();
    assert!(record_file("second").is_file());
}

// ── the name a skill was installed under (9d54a1c) ──

/// `skills install --name` keeps its name through the CLI's backup: `git
/// commit` records it, and `git clone` on another device and `git restore`
/// of a deleted skill, where no row of it remains to ask, give it back, as
/// does the app's next write.
#[test]
fn an_installed_name_survives_git_clone_and_restore() {
    run_probe("installed_name_probe");
}

#[test]
#[ignore = "run by an_installed_name_survives_git_clone_and_restore in a child process"]
fn installed_name_probe() {
    let Some(root) = probe_root() else { return };
    let source = root.join("source");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("SKILL.md"), "---\nname: upstream-name\n---\nbody\n").unwrap();
    let (a, remote) = library_with_remote(&root, "a", &["plain"]);
    run_install(
        &a,
        &source.to_string_lossy(),
        Some("my-custom-name"),
        InstallKind::Local,
        SyncTarget::None,
    )
    .unwrap();
    let installed = a.get_all_skills().unwrap();
    let custom = installed.iter().find(|skill| skill.name == "my-custom-name").unwrap();
    let custom_id = custom.id.clone();
    git(GitCommand::Commit { message: "custom name".to_string() }, &a);
    let skills = central_repo::skills_dir();
    let tag = git_in(&skills, &["tag", "--points-at", "HEAD"]);
    git_in(&skills, &["push", "-q", "origin", "HEAD:main"]);
    let recorded = |id: &str| -> serde_json::Value {
        serde_json::from_slice(&fs::read(record_file(id)).unwrap()).unwrap()
    };
    assert_eq!(recorded(&custom_id)["name"], "my-custom-name");
    assert!(recorded("plain").get("name").is_none());

    // Device B has no row of it: the record alone names it.
    let b = open_library(&root, "b");
    git(GitCommand::Clone { url: remote.to_string_lossy().to_string() }, &b);
    assert_eq!(b.get_skill_by_id(&custom_id).unwrap().unwrap().name, "my-custom-name");
    sync_metadata::write_all_from_db(&app_store()).unwrap();
    assert_eq!(recorded(&custom_id)["name"], "my-custom-name");

    // Device A deletes it, backs that up, then restores the snapshot.
    let _ = open_library(&root, "a");
    fs::remove_dir_all(PathBuf::from(&custom.central_path)).unwrap();
    a.delete_skill(&custom_id).unwrap();
    sync_metadata::write_all_from_db(&a).unwrap();
    git_backup::commit_all(&skills, "removed").unwrap();
    assert!(!record_file(&custom_id).exists());

    git(GitCommand::Restore { tag }, &a);
    assert_eq!(a.get_skill_by_id(&custom_id).unwrap().unwrap().name, "my-custom-name");
    sync_metadata::write_all_from_db(&app_store()).unwrap();
    assert_eq!(recorded(&custom_id)["name"], "my-custom-name");
}
