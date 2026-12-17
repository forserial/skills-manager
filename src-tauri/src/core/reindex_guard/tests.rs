//! sm-69q.22 and the failed-reindex half of sm-69q.18, on scratch libraries:
//! the reindex and the metadata rewrite as the app runs them
//! (`reindex_from_metadata_unlocked`, then `write_all_from_db_unlocked`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::core::central_repo;
use crate::core::skill_store::{ScenarioRecord, SkillRecord, SkillStore};
use crate::core::sync_metadata::{
    self, ScenarioMetaFile, SkillMetaFile, SourceMeta,
};

struct Lib {
    _guard: std::sync::MutexGuard<'static, ()>,
    tmp: tempfile::TempDir,
    store: SkillStore,
}

impl Drop for Lib {
    fn drop(&mut self) {
        central_repo::set_test_base_dir_override(None);
    }
}

fn lib() -> Lib {
    let guard = central_repo::test_base_dir_lock();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("base");
    central_repo::set_test_base_dir_override(Some(base.clone()));
    std::fs::create_dir_all(central_repo::skills_dir()).unwrap();
    let store = SkillStore::new(&base.join("db.sqlite")).unwrap();
    Lib { _guard: guard, tmp, store }
}

fn meta_dir() -> PathBuf {
    sync_metadata::metadata_dir()
}

fn record_file(id: &str) -> PathBuf {
    meta_dir().join("skills").join(format!("{id}.json"))
}

fn skill_dir(rel: &str) -> PathBuf {
    let dir = central_repo::skills_dir().join(rel);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), format!("---\nname: {rel}\n---\nbody\n")).unwrap();
    dir
}

fn record(id: &str, dir: &Path) -> SkillRecord {
    SkillRecord {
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
        created_at: 1,
        updated_at: 1,
        status: "ok".to_string(),
        update_status: "local_only".to_string(),
        last_checked_at: None,
        last_check_error: None,
    }
}

/// A skill recorded the app's way: folder, row, metadata.
fn add_skill(store: &SkillStore, id: &str) -> PathBuf {
    let dir = skill_dir(id);
    store.insert_skill(&record(id, &dir)).unwrap();
    sync_metadata::write_all_from_db_unlocked(store).unwrap();
    dir
}

/// A record file as another device (or a pull) leaves it.
fn write_record_file(id: &str, path: &str) {
    let meta = SkillMetaFile {
        schema_version: 1,
        skill_id: id.to_string(),
        name: None,
        path: path.to_string(),
        path_key: sync_metadata::path_key(path),
        enabled: true,
        tags: vec!["pulled".to_string()],
        source: SourceMeta {
            source_type: "local".to_string(),
            ref_: None,
            subpath: None,
            branch: None,
        },
    };
    std::fs::create_dir_all(meta_dir().join("skills")).unwrap();
    std::fs::write(record_file(id), sync_metadata::canonical_json_bytes(&meta).unwrap()).unwrap();
}

fn write_preset_file(id: &str, name: &str) {
    let meta = ScenarioMetaFile {
        schema_version: 1,
        scenario_id: id.to_string(),
        name: name.to_string(),
        description: None,
        icon: None,
        sort_order: 0,
    };
    std::fs::write(
        meta_dir().join("scenarios").join(format!("{id}.json")),
        sync_metadata::canonical_json_bytes(&meta).unwrap(),
    )
    .unwrap();
}

/// Everything the reindex writes, so "as it was" can be compared.
fn db_state(store: &SkillStore) -> String {
    let skills: BTreeMap<String, String> = store
        .get_all_skills()
        .unwrap()
        .into_iter()
        .map(|s| (s.id, s.central_path))
        .collect();
    let tags: BTreeMap<String, Vec<String>> = store.get_tags_map().unwrap().into_iter().collect();
    let presets: BTreeMap<String, (String, Vec<String>)> = store
        .get_all_scenarios()
        .unwrap()
        .into_iter()
        .map(|p| {
            let members = store.get_skill_ids_for_scenario(&p.id).unwrap();
            (p.id, (p.name, members))
        })
        .collect();
    format!("skills={skills:?}\ntags={tags:?}\npresets={presets:?}")
}

/// Library before: skills `kept` and `leaving`, preset Work = {kept}. Then
/// the disk changes as a pull from another device would change it: `arrived`
/// is added, `leaving` is deleted, and two presets with the same name come in
/// (two devices each made a "Review" preset). `scenarios.name` is UNIQUE, so
/// the reindex fails after it has already deleted and upserted skill rows.
fn library_whose_reindex_fails(store: &SkillStore) {
    add_skill(store, "kept");
    add_skill(store, "leaving");
    store
        .insert_scenario(&ScenarioRecord {
            id: "work".to_string(),
            name: "Work".to_string(),
            description: None,
            icon: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        })
        .unwrap();
    store.add_skill_to_scenario("work", "kept").unwrap();
    sync_metadata::write_all_from_db_unlocked(store).unwrap();

    skill_dir("arrived");
    write_record_file("arrived", "arrived");
    std::fs::remove_dir_all(central_repo::skills_dir().join("leaving")).unwrap();
    std::fs::remove_file(record_file("leaving")).unwrap();
    write_preset_file("review-a", "Review");
    write_preset_file("review-b", "Review");
}

#[test]
fn a_failed_reindex_leaves_the_database_as_it_was() {
    let lib = lib();
    library_whose_reindex_fails(&lib.store);
    let before = db_state(&lib.store);

    let err = sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap_err();
    assert!(format!("{err:#}").contains("UNIQUE"), "{err:#}");

    assert_eq!(db_state(&lib.store), before, "the failed reindex changed the database");
}

/// sm-69q.18 through sm-69q.22: whatever the database holds after a failed
/// reindex, it is not what is on disk, and the next metadata rewrite (the
/// auto-backup's first step) must not delete the records it does not know.
#[test]
fn a_write_after_a_failed_reindex_keeps_the_records_on_disk() {
    let lib = lib();
    library_whose_reindex_fails(&lib.store);
    sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap_err();

    sync_metadata::write_all_from_db_unlocked(&lib.store).unwrap();
    assert!(
        record_file("arrived").is_file(),
        "the record of a skill on disk was deleted after a failed reindex"
    );
    assert!(meta_dir().join("scenarios/review-a.json").is_file());
    assert!(meta_dir().join("scenarios/review-b.json").is_file());

    // The duplicate is sorted out; the next reindex succeeds and the rewrite
    // goes back to removing what the database no longer has.
    std::fs::remove_file(meta_dir().join("scenarios/review-b.json")).unwrap();
    write_record_file("ghost", "ghost"); // a record whose folder is gone
    sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap();
    assert!(lib.store.get_skill_by_id("arrived").unwrap().is_some());
    assert!(lib.store.get_skill_by_id("leaving").unwrap().is_none());
    assert!(lib.store.get_skill_by_id("ghost").unwrap().is_none());
    sync_metadata::write_all_from_db_unlocked(&lib.store).unwrap();
    assert!(record_file("arrived").is_file());
    assert!(!record_file("ghost").exists(), "deletions did not resume after a good reindex");
}

/// Point `link` at `target`: a symlink, or on Windows without the privilege
/// for one, a junction. Returns false when neither can be made here.
fn link_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return true;
        }
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/// A skill whose folder is a link to a drive that is not mounted at startup.
#[test]
fn an_unmounted_linked_skill_keeps_its_record() {
    let lib = lib();
    add_skill(&lib.store, "plain");
    let target = lib.tmp.path().join("external").join("linked");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("SKILL.md"), "---\nname: linked\n---\nbody\n").unwrap();
    let link = central_repo::skills_dir().join("linked");
    if !link_dir(&target, &link) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }
    lib.store.insert_skill(&record("linked", &link)).unwrap();
    lib.store.set_tags_for_skill("linked", &["mine".to_string()]).unwrap();
    sync_metadata::write_all_from_db_unlocked(&lib.store).unwrap();
    sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap();
    let hash = lib.store.get_skill_by_id("linked").unwrap().unwrap().content_hash;
    assert!(hash.is_some());

    // The drive goes away.
    let unmounted = lib.tmp.path().join("external-unmounted");
    std::fs::rename(lib.tmp.path().join("external"), &unmounted).unwrap();
    assert!(!link.is_dir());

    sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap();
    let kept = lib.store.get_skill_by_id("linked").unwrap();
    assert!(kept.is_some(), "the record of an unmounted linked skill was dropped");
    let kept = kept.unwrap();
    assert_eq!(kept.central_path, link.to_string_lossy());
    assert_eq!(kept.content_hash, hash);
    assert_eq!(lib.store.get_tags_map().unwrap().remove("linked"), Some(vec!["mine".to_string()]));
    sync_metadata::write_all_from_db_unlocked(&lib.store).unwrap();
    assert!(record_file("linked").is_file());

    // The drive is back: nothing to recover.
    std::fs::rename(&unmounted, lib.tmp.path().join("external")).unwrap();
    sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap();
    assert!(lib.store.get_skill_by_id("linked").unwrap().is_some());

    // A folder that is really gone still drops its record.
    std::fs::remove_dir_all(central_repo::skills_dir().join("plain")).unwrap();
    sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap();
    assert!(lib.store.get_skill_by_id("plain").unwrap().is_none());
}

/// Make `dir` case-sensitive where the platform can; false when it cannot.
fn make_case_sensitive(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("fsutil")
            .args(["file", "setCaseSensitiveInfo"])
            .arg(dir)
            .arg("enable")
            .output();
    }
    let probe = dir.join("case-probe");
    std::fs::create_dir_all(&probe).unwrap();
    let sensitive = !dir.join("CASE-PROBE").exists();
    std::fs::remove_dir_all(&probe).unwrap();
    sensitive
}

/// The record says `My-Skill`, the folder in the tree is `my-skill`: a
/// case-only rename made on a case-insensitive device that Git did not see,
/// checked out on a case-sensitive one.
#[test]
fn a_case_only_mismatch_keeps_its_record() {
    let lib = lib();
    if !make_case_sensitive(&central_repo::skills_dir()) {
        eprintln!("skipped: no case-sensitive directory available here");
        return;
    }
    add_skill(&lib.store, "other");
    let actual = skill_dir("my-skill");
    write_record_file("cased", "My-Skill");

    sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap();
    let kept = lib.store.get_skill_by_id("cased").unwrap();
    assert!(kept.is_some(), "the record of a case-mismatched folder was dropped");
    assert_eq!(kept.unwrap().central_path, actual.to_string_lossy());

    sync_metadata::write_all_from_db_unlocked(&lib.store).unwrap();
    let written: SkillMetaFile =
        serde_json::from_slice(&std::fs::read(record_file("cased")).unwrap()).unwrap();
    assert_eq!(written.path, "my-skill");
}

// ── the write guard must not stop a deliberate delete from spreading ──

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Device {
    base: PathBuf,
    store: SkillStore,
}

impl Device {
    fn new(root: &Path, name: &str) -> Self {
        let base = root.join(name);
        std::fs::create_dir_all(&base).unwrap();
        let store = SkillStore::new(&base.join("db.sqlite")).unwrap();
        let device = Self { base, store };
        device.activate();
        std::fs::create_dir_all(central_repo::skills_dir()).unwrap();
        device
    }

    fn activate(&self) {
        central_repo::set_test_base_dir_override(Some(self.base.clone()));
    }

    fn skills(&self) -> PathBuf {
        self.activate();
        central_repo::skills_dir()
    }

    /// Back up and push, as the app's sync does it.
    fn sync(&self) {
        let skills = self.skills();
        sync_metadata::write_all_from_db_unlocked(&self.store).unwrap();
        if crate::core::git_backup::has_uncommitted_changes(&skills).unwrap() {
            crate::core::git_backup::commit_all(&skills, "backup").unwrap();
        }
        if crate::core::git_backup::get_status(&skills).unwrap().behind > 0 {
            crate::core::merge::gated_pull_unlocked(&self.store, &skills).unwrap();
            crate::commands::git_backup::reconcile_skills_index_unlocked(&self.store).unwrap();
        }
        git(&skills, &["push", "-q", "origin", "HEAD:main"]);
    }

    /// Fetch and pull, as the app's sync does it.
    fn pull(&self) {
        let skills = self.skills();
        crate::core::git_backup::fetch_remote(&skills).unwrap();
        crate::core::merge::gated_pull_unlocked(&self.store, &skills).unwrap();
        crate::commands::git_backup::reconcile_skills_index_unlocked(&self.store).unwrap();
        sync_metadata::write_all_from_db_unlocked(&self.store).unwrap();
    }

    fn has(&self, id: &str) -> (bool, bool, bool) {
        let skills = self.skills();
        (
            self.store.get_skill_by_id(id).unwrap().is_some(),
            record_file(id).exists(),
            skills.join(id).exists(),
        )
    }
}

/// Device A deletes a skill and syncs; device B syncs and the skill is gone
/// there: no row, no record file, no folder. Run twice: once as usual, once
/// with A's deletions deferred by a failed reindex, where A's sync carries
/// the folder's removal but not yet the record file's.
#[test]
fn a_skill_deleted_on_one_device_is_gone_on_the_other_after_sync() {
    for a_reindex_failed in [false, true] {
        let _guard = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        git(tmp.path(), &["init", "-q", "--bare", "-b", "main", remote.to_str().unwrap()]);

        let a = Device::new(tmp.path(), "a");
        // Both devices must use the same fixture bytes regardless of Git defaults.
        std::fs::write(a.skills().join(".gitattributes"), "* -text\n").unwrap();
        crate::core::git_backup::init_repo(&a.skills(), "Device A").unwrap();
        a.activate();
        add_skill(&a.store, "doomed");
        add_skill(&a.store, "stays");
        git(&a.skills(), &["remote", "add", "origin", remote.to_str().unwrap()]);
        a.sync();
        git(&a.skills(), &["branch", "-q", "--set-upstream-to=origin/main"]);

        let b = Device::new(tmp.path(), "b");
        crate::core::git_backup::clone_into_strict(&b.skills(), remote.to_str().unwrap()).unwrap();
        crate::core::git_backup::configure_device_identity(&b.skills(), "Device B").unwrap();
        b.activate();
        sync_metadata::reindex_from_metadata_unlocked(&b.store).unwrap();
        assert_eq!(b.has("doomed"), (true, true, true));

        // A deletes the skill the way the app does: folder, row, metadata.
        a.activate();
        if a_reindex_failed {
            super::record_reindex_outcome(&Err(anyhow::anyhow!("an earlier reindex failed")));
        }
        std::fs::remove_dir_all(a.skills().join("doomed")).unwrap();
        a.store.delete_skill("doomed").unwrap();
        a.sync();
        assert_eq!(a.has("doomed").2, false);
        assert_eq!(a.has("doomed").1, a_reindex_failed, "record file on A");

        b.pull();
        assert_eq!(
            b.has("doomed"),
            (false, false, false),
            "deleted skill still on device B (A's reindex failed: {a_reindex_failed})"
        );
        assert_eq!(b.has("stays"), (true, true, true));

        // B's sync carries the record file's removal back to A, whose next
        // good reindex lifts the deferral.
        b.sync();
        a.pull();
        assert_eq!(a.has("doomed"), (false, false, false));
        assert!(super::deletions_allowed());
        central_repo::set_test_base_dir_override(None);
    }
}

// ── a pull ends the audit holds of what it changed, on every route (sm-2eo.2) ──

/// Put `id` in an audit hold, as an update that held it logs it.
fn hold(store: &SkillStore, id: &str) {
    store.log_audit(
        crate::core::audit_log::AuditDraft::new("update")
            .skill(id, id)
            .ok()
            .holds(format!("{id} held over a local edit")),
    );
}

/// Whether `id` is in an audit hold.
fn held(store: &SkillStore, id: &str) -> bool {
    let slot = store
        .get_setting(&format!("audit_active_hold:{id}"))
        .unwrap();
    slot.and_then(|slot| serde_json::from_str::<serde_json::Value>(&slot).ok())
        .is_some_and(|slot| !slot["hold"].is_null())
}

/// Devices `a` and `b` backing up to one remote, each with skills `x` and
/// `y`, indexed.
fn two_devices(root: &Path) -> (Device, Device) {
    let remote = root.join("remote.git");
    git(
        root,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );

    let a = Device::new(root, "a");
    std::fs::write(a.skills().join(".gitattributes"), "* -text\n").unwrap();
    crate::core::git_backup::init_repo(&a.skills(), "Device A").unwrap();
    a.activate();
    add_skill(&a.store, "x");
    add_skill(&a.store, "y");
    git(
        &a.skills(),
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    a.sync();
    git(
        &a.skills(),
        &["branch", "-q", "--set-upstream-to=origin/main"],
    );
    sync_metadata::reindex_from_metadata_unlocked(&a.store).unwrap();

    let b = Device::new(root, "b");
    crate::core::git_backup::clone_into_strict(&b.skills(), remote.to_str().unwrap()).unwrap();
    crate::core::git_backup::configure_device_identity(&b.skills(), "Device B").unwrap();
    b.activate();
    sync_metadata::reindex_from_metadata_unlocked(&b.store).unwrap();
    (a, b)
}

/// A skill edited here since the library was last indexed, and backed up,
/// is no different after a pull that brings nothing: its hold stays, with
/// either merge engine.
#[test]
fn a_pull_that_brings_nothing_keeps_the_hold_of_a_skill_edited_here() {
    for engine in ["object", "system"] {
        let _guard = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        let (a, _b) = two_devices(tmp.path());
        a.activate();
        a.store
            .set_setting(crate::core::merge::SETTING_MERGE_ENGINE, engine)
            .unwrap();
        hold(&a.store, "x");
        std::fs::write(a.skills().join("x/SKILL.md"), "---\nname: x\n---\nmine\n").unwrap();
        a.sync();

        let skills = a.skills();
        crate::commands::git_backup::pull_and_reconcile_unlocked(&a.store, &skills).unwrap();

        assert!(held(&a.store, "x"), "{engine}: the hold of x ended");
        central_repo::set_test_base_dir_override(None);
    }
}

/// The CLI's pull, the app's sync and the automatic backup each end the hold
/// of the skill the pull changed, and keep the other's.
#[test]
fn every_route_that_pulls_ends_the_hold_of_the_skill_it_changed_only() {
    let _guard = central_repo::test_base_dir_lock();
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = two_devices(tmp.path());
    let cli = |b: &Device| {
        let skills = b.skills();
        super::pull_and_reindex(&b.store, &skills, "Device B").unwrap();
    };
    let app_sync = |b: &Device| {
        let skills = b.skills();
        let _lock = crate::core::repo_lock::RepoLock::acquire_foreground("sync").unwrap();
        crate::commands::git_backup::run_sync_blocking(&b.store, &skills, "sync").unwrap();
    };
    let auto_backup = |b: &Device| {
        b.activate();
        let outcome = crate::core::auto_backup::run_round_blocking(&b.store);
        assert!(
            matches!(
                outcome,
                crate::core::auto_backup::Outcome::UpToDate
                    | crate::core::auto_backup::Outcome::BackedUp
            ),
            "{outcome:?}"
        );
    };
    let routes: [(&str, &dyn Fn(&Device)); 3] = [
        ("cli", &cli),
        ("app sync", &app_sync),
        ("auto backup", &auto_backup),
    ];

    for (round, (route, pull)) in routes.into_iter().enumerate() {
        b.activate();
        hold(&b.store, "x");
        hold(&b.store, "y");
        // Another device changes y and backs it up.
        a.pull();
        let y = a.skills().join("y/SKILL.md");
        std::fs::write(y, format!("---\nname: y\n---\nround {round}\n")).unwrap();
        a.sync();

        pull(&b);

        assert!(held(&b.store, "x"), "{route}: the hold of x ended");
        assert!(!held(&b.store, "y"), "{route}: the hold of y stayed");
    }
    central_repo::set_test_base_dir_override(None);
}

/// A skill whose folder is out of reach takes the name its record keeps,
/// with or without a row of it here; without one, the row's name, or the
/// link's (9d54a1c).
#[test]
fn an_unreachable_skill_takes_the_name_its_record_keeps() {
    let link = PathBuf::from("skills").join("linked");
    let mut meta = SkillMetaFile {
        schema_version: 1,
        skill_id: "linked".to_string(),
        name: Some("my-custom-name".to_string()),
        path: "linked".to_string(),
        path_key: sync_metadata::path_key("linked"),
        enabled: true,
        tags: Vec::new(),
        source: SourceMeta {
            source_type: "local".to_string(),
            ref_: None,
            subpath: None,
            branch: None,
        },
    };
    let previous = SkillRecord { name: "row-name".to_string(), ..record("linked", &link) };
    let name_with = |meta: &SkillMetaFile, previous: Option<&SkillRecord>| {
        super::unreachable_record(meta, &link, previous, 7).name
    };

    assert_eq!(name_with(&meta, None), "my-custom-name");
    assert_eq!(name_with(&meta, Some(&previous)), "my-custom-name");
    meta.name = None;
    assert_eq!(name_with(&meta, None), "linked");
    assert_eq!(name_with(&meta, Some(&previous)), "row-name");
}

// ── sm-1pg.3 A3: a record without a name keeps the row's only at its folder ──

/// A record written before names were kept, for the skill in `dir`.
fn nameless_meta(id: &str, dir: &str) -> SkillMetaFile {
    SkillMetaFile {
        schema_version: 1,
        skill_id: id.to_string(),
        name: None,
        path: dir.to_string(),
        path_key: sync_metadata::path_key(dir),
        enabled: true,
        tags: Vec::new(),
        source: SourceMeta {
            source_type: "local".to_string(),
            ref_: None,
            subpath: None,
            branch: None,
        },
    }
}

fn row_named(id: &str, name: &str, central_path: &Path) -> SkillRecord {
    SkillRecord { name: name.to_string(), ..record(id, central_path) }
}

fn name_of(store: &SkillStore, id: &str) -> String {
    store.get_skill_by_id(id).unwrap().unwrap().name
}

/// A reachable folder whose row spells its path through a linked parent, or
/// in other case on Windows, keeps the row's name; a folder the record moved
/// is named by what it holds.
#[test]
fn a_nameless_record_keeps_the_row_name_of_the_same_folder_however_spelled() {
    let lib = lib();
    let alias = lib.tmp.path().join("alias-skills");
    if !link_dir(&central_repo::skills_dir(), &alias) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }
    add_skill(&lib.store, "plain");
    let guide = skill_dir("guide");
    lib.store.insert_skill(&row_named("guide", "team-guide", &alias.join("guide"))).unwrap();
    write_record_file("guide", "guide");
    if cfg!(windows) {
        skill_dir("cased-guide");
        let cased = central_repo::skills_dir().join("CASED-GUIDE");
        lib.store.insert_skill(&row_named("cased", "team-cased", &cased)).unwrap();
        write_record_file("cased", "cased-guide");
    }
    skill_dir("new-home");
    let old_home = central_repo::skills_dir().join("old-home");
    lib.store.insert_skill(&row_named("moved", "stale-name", &old_home)).unwrap();
    write_record_file("moved", "new-home");

    sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap();

    let kept = lib.store.get_skill_by_id("guide").unwrap().unwrap();
    assert_eq!(kept.name, "team-guide");
    assert_eq!(kept.central_path, guide.to_string_lossy());
    if cfg!(windows) {
        assert_eq!(name_of(&lib.store, "cased"), "team-cased");
    }
    assert_eq!(name_of(&lib.store, "moved"), "new-home");
}

/// A folder that is a link leading nowhere keeps the row's name while the
/// row names that same link, through a linked parent or in other case on
/// Windows; a moved one takes its link's name, and a name the record keeps
/// follows it anywhere.
#[test]
fn a_dangling_nameless_record_keeps_the_row_name_only_at_the_same_folder() {
    let lib = lib();
    let alias = lib.tmp.path().join("alias-skills");
    let target = lib.tmp.path().join("external").join("linked");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("SKILL.md"), "---\nname: upstream-linked\n---\nbody\n").unwrap();
    let link = central_repo::skills_dir().join("linked");
    if !link_dir(&central_repo::skills_dir(), &alias) || !link_dir(&target, &link) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }
    add_skill(&lib.store, "plain");
    lib.store.insert_skill(&row_named("linked", "team-linked", &alias.join("linked"))).unwrap();
    write_record_file("linked", "linked");
    std::fs::remove_dir_all(lib.tmp.path().join("external")).unwrap();
    assert!(!link.is_dir() && dunce::canonicalize(&link).is_err());

    sync_metadata::reindex_from_metadata_unlocked(&lib.store).unwrap();

    let kept = lib.store.get_skill_by_id("linked").unwrap().unwrap();
    assert_eq!(kept.name, "team-linked");
    assert_eq!(kept.central_path, link.to_string_lossy());

    let mut meta = nameless_meta("linked", "linked");
    let name_with = |meta: &SkillMetaFile, row_path: &Path| {
        let previous = row_named("linked", "team-linked", row_path);
        super::unreachable_record(meta, &link, Some(&previous), 7).name
    };
    if cfg!(windows) {
        let cased = central_repo::skills_dir().join("LINKED");
        assert_eq!(name_with(&meta, &cased), "team-linked");
    }
    let old_home = central_repo::skills_dir().join("old-home");
    assert_eq!(name_with(&meta, &old_home), "linked");
    meta.name = Some("custom-linked".to_string());
    assert_eq!(name_with(&meta, &old_home), "custom-linked");
    assert_eq!(name_with(&meta, &alias.join("linked")), "custom-linked");
}
