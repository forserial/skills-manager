//! First connect by clone, end to end on scratch libraries: a local library
//! with no `.git` connects to a backup remote through the app's own clone,
//! then the app's post-clone reconcile and a later metadata rewrite run, as
//! they would in the app (`git_backup_clone`) or the CLI's next command.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

use crate::core::fork_files::{self, ForkConcern};
use crate::core::skill_store::{ScenarioRecord, SkillRecord, SkillStore};
use crate::core::sync_metadata::{
    self, ScenarioMetaFile, ScenarioSkillMetaFile, SkillMetaFile, SourceMeta,
};
use crate::core::{central_repo, git_backup};

const SCHEMA: &[u8] =
    b"{\n  \"schema_version\": 1,\n  \"app_min_version\": \"2.0.0\",\n  \"created_by\": \"skills-manager\"\n}\n";

struct TestOverridesGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl TestOverridesGuard {
    fn acquire() -> Self {
        Self {
            _lock: central_repo::test_base_dir_lock(),
        }
    }
}

impl Drop for TestOverridesGuard {
    fn drop(&mut self) {
        central_repo::set_test_base_dir_override(None);
        central_repo::set_test_home_dir_override(None);
        central_repo::set_test_config_path_override(None);
    }
}

struct Env {
    tmp: tempfile::TempDir,
    remote: PathBuf,
    seed: PathBuf,
    _guard: TestOverridesGuard,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Seed"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn setup() -> Env {
    let guard = TestOverridesGuard::acquire();
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote.git");
    let seed = tmp.path().join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(tmp.path(), &["init", "--bare", "--initial-branch=main", remote.to_str().unwrap()]);
    git(&seed, &["init", "-b", "main"]);
    git(&seed, &["remote", "add", "origin", remote.to_str().unwrap()]);
    Env {
        tmp,
        remote,
        seed,
        _guard: guard,
    }
}

impl Env {
    /// The backup another device pushed: these files, committed and pushed.
    fn remote_holds(&self, files: &[(&str, Vec<u8>)]) {
        for (rel, bytes) in files {
            let path = self.seed.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        git(&self.seed, &["add", "-A"]);
        git(&self.seed, &["commit", "-m", "backup from another device"]);
        git(&self.seed, &["push", "-u", "origin", "main"]);
    }

    /// The device that connects: a library with no `.git` yet.
    fn local(&self) -> Local {
        let base = self.tmp.path().join("local");
        let skills = base.join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        central_repo::set_test_home_dir_override(Some(self.tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(self.tmp.path().join("config/repo.json")));
        central_repo::set_test_base_dir_override(Some(base.clone()));
        let store = SkillStore::new(&base.join("db.sqlite")).unwrap();
        Local { skills, store }
    }

    fn remote_url(&self) -> &str {
        self.remote.to_str().unwrap()
    }
}

struct Local {
    skills: PathBuf,
    store: SkillStore,
}

fn skill_md(name: &str) -> String {
    format!("---\nname: {name}\ndescription: test skill\n---\nsame on every device\n")
}

impl Local {
    fn add_skill(&self, id: &str, folder: &str, git_source: Option<&str>) {
        let dir = self.skills.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), skill_md(folder)).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        self.store
            .insert_skill(&SkillRecord {
                id: id.to_string(),
                name: folder.to_string(),
                description: None,
                source_type: if git_source.is_some() { "git" } else { "import" }.to_string(),
                source_ref: git_source.map(str::to_string),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: git_source.map(|_| "main".to_string()),
                source_revision: git_source.map(|_| "1111111111111111111111111111111111111111".to_string()),
                remote_revision: None,
                central_path: dir.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: now,
                updated_at: now,
                status: "ok".to_string(),
                update_status: "unknown".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
    }

    fn add_preset(&self, id: &str, name: &str, members: &[&str]) {
        self.store
            .insert_scenario(&ScenarioRecord {
                id: id.to_string(),
                name: name.to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        for member in members {
            self.store.add_skill_to_scenario(id, member).unwrap();
        }
    }

    /// Write the metadata the way the app does after every change.
    fn write_metadata(&self) {
        sync_metadata::write_all_from_db_unlocked(&self.store).unwrap();
    }

    fn fork_file(&self, concern: ForkConcern, id: &str) -> Option<Vec<u8>> {
        std::fs::read(fork_files::path_for(concern, id).unwrap()).ok()
    }

    /// The app's connect-by-clone (`git_backup_clone`): clone, reconcile the
    /// index; then a later operation rewrites the metadata (and sweeps fork
    /// files whose skill has no record).
    fn connect_by_clone(&self, url: &str) -> anyhow::Result<()> {
        git_backup::clone_into_unlocked(&self.skills, url, &[])?;
        crate::commands::git_backup::reconcile_skills_index_unlocked(&self.store)?;
        sync_metadata::write_all_from_db_unlocked(&self.store)?;
        Ok(())
    }

    fn ids_at(&self, folder: &str) -> Vec<String> {
        let path = self.skills.join(folder).to_string_lossy().to_string();
        self.store
            .get_all_skills()
            .unwrap()
            .into_iter()
            .filter(|s| s.central_path == path)
            .map(|s| s.id)
            .collect()
    }

    fn preset_members(&self, preset_id: &str) -> BTreeSet<String> {
        self.store
            .get_skill_ids_for_scenario(preset_id)
            .unwrap()
            .into_iter()
            .collect()
    }
}

fn skill_meta(id: &str, path: &str) -> Vec<u8> {
    sync_metadata::canonical_json_bytes(&SkillMetaFile {
        schema_version: 1,
        skill_id: id.to_string(),
        name: None,
        path: path.to_string(),
        path_key: sync_metadata::path_key(path),
        enabled: true,
        tags: Vec::new(),
        source: SourceMeta {
            source_type: "import".to_string(),
            ref_: None,
            subpath: None,
            branch: None,
        },
    })
    .unwrap()
}

fn preset_meta(id: &str, name: &str) -> Vec<u8> {
    sync_metadata::canonical_json_bytes(&ScenarioMetaFile {
        schema_version: 1,
        scenario_id: id.to_string(),
        name: name.to_string(),
        description: None,
        icon: None,
        sort_order: 0,
    })
    .unwrap()
}

fn member_meta(preset_id: &str, skill_id: &str, sort_order: i32) -> Vec<u8> {
    sync_metadata::canonical_json_bytes(&ScenarioSkillMetaFile {
        schema_version: 1,
        scenario_id: preset_id.to_string(),
        skill_id: skill_id.to_string(),
        sort_order,
        tools: Default::default(),
    })
    .unwrap()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

const ADAPTED: [ForkConcern; 4] = [
    ForkConcern::Baseline,
    ForkConcern::Pin,
    ForkConcern::Notes,
    ForkConcern::Watch,
];

const SOLO_REVISION: &str = "1111111111111111111111111111111111111111";

/// A baseline, a pin, a change note and a watch, each written as its own
/// module writes it (the pin through `pinning::pin` itself).
fn write_adapted_state(local: &Local, id: &str) {
    let baseline = crate::core::baseline::Baseline {
        skill_id: id.to_string(),
        revision: SOLO_REVISION.to_string(),
        origin: crate::core::baseline::Origin::Install,
        recorded_at: 1,
        tree_id: None,
        content_hash: None,
        files: Vec::new(),
    };
    fork_files::write(ForkConcern::Baseline, id, &baseline).unwrap();
    crate::core::pinning::pin(&local.store, id, Some("reviewed")).unwrap();
    let notes = json!({
        "skill_id": id,
        "notes": [{ "path": "SKILL.md", "note": "edited on this device", "updated_at": 1 }],
    });
    fork_files::write(ForkConcern::Notes, id, &notes).unwrap();
    let watch = json!({
        "version": 1,
        "upstreams": [{
            "id": "w1",
            "git_url": "https://example.invalid/borrowed.git",
            "last_seen_revision": SOLO_REVISION,
            "added_at": 1,
        }],
    });
    fork_files::write(ForkConcern::Watch, id, &watch).unwrap();
    assert_eq!(crate::core::change_notes::load(id).unwrap().len(), 1);
    assert_eq!(crate::core::watched_upstreams::list(id).unwrap().len(), 1);
}

/// The scenario from sm-69q.11 (11), widened to everything a first connect
/// can drop: a local-only adapted skill (source, tags, baseline, pin, notes,
/// watch), a skill both sides installed under different ids, a local-only
/// preset, and a local preset whose name the remote already uses.
#[test]
fn first_connect_by_clone_keeps_local_only_skills_presets_and_fork_state() {
    let env = setup();
    env.remote_holds(&[
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/shared-a.json", skill_meta("shared-a", "shared")),
        (".skills-manager/scenarios/work-a.json", preset_meta("work-a", "Work")),
        (".skills-manager/scenario-skills/work-a/shared-a.json", member_meta("work-a", "shared-a", 0)),
    ]);

    let local = env.local();
    local.add_skill("shared-d", "shared", None);
    local.add_skill("solo-d", "solo", Some("https://example.invalid/solo.git"));
    local
        .store
        .set_tags_for_skill("solo-d", &["mine".to_string()])
        .unwrap();
    local.add_preset("mine-d", "Mine", &["solo-d", "shared-d"]);
    local.add_preset("work-d", "Work", &["solo-d"]);
    local.write_metadata();
    write_adapted_state(&local, "solo-d");
    let fork_before: Vec<_> = ADAPTED.iter().map(|c| local.fork_file(*c, "solo-d")).collect();

    local.connect_by_clone(env.remote_url()).unwrap();

    let mut lost = Vec::new();
    // Read back the way `skills show` / `status` / `pins` / `watch list` do.
    if crate::core::baseline::summary_for("solo-d").map(|b| b.revision)
        != Some(SOLO_REVISION.to_string())
    {
        lost.push("solo-d: baseline (as skills show reads it)".to_string());
    }
    if crate::core::pinning::active("solo-d").and_then(|p| p.note).as_deref() != Some("reviewed") {
        lost.push("solo-d: pin (as skills pins reads it)".to_string());
    }
    if crate::core::change_notes::load("solo-d").map(|n| n.len()).unwrap_or(0) != 1 {
        lost.push("solo-d: change note (as skills changes reads it)".to_string());
    }
    if crate::core::watched_upstreams::list("solo-d").map(|w| w.len()).unwrap_or(0) != 1 {
        lost.push("solo-d: watch (as skills watch list reads it)".to_string());
    }
    match local.store.get_skill_by_id("solo-d").unwrap() {
        None => lost.push("solo-d: library record (skill not found)".to_string()),
        Some(solo) => {
            if solo.source_type != "git"
                || solo.source_ref.as_deref() != Some("https://example.invalid/solo.git")
                || solo.source_branch.as_deref() != Some("main")
            {
                lost.push(format!("solo-d: source ({} {:?})", solo.source_type, solo.source_ref));
            }
            let tags = local.store.get_tags_map().unwrap().remove("solo-d");
            if tags != Some(vec!["mine".to_string()]) {
                lost.push(format!("solo-d: tags ({tags:?})"));
            }
        }
    }
    if !local.skills.join("solo/SKILL.md").exists() {
        lost.push("solo/: the folder".to_string());
    }
    for (concern, before) in ADAPTED.iter().zip(&fork_before) {
        if local.fork_file(*concern, "solo-d") != *before {
            lost.push(format!("solo-d: {}", concern.stem()));
        }
    }
    let shared_ids = local.ids_at("shared");
    if shared_ids != vec!["shared-a".to_string()] {
        lost.push(format!("shared/: expected exactly the remote's record, got {shared_ids:?}"));
    }
    let presets: BTreeSet<(String, String)> = local
        .store
        .get_all_scenarios()
        .unwrap()
        .into_iter()
        .map(|p| (p.id, p.name))
        .collect();
    let expected_presets: BTreeSet<(String, String)> = [("mine-d", "Mine"), ("work-a", "Work")]
        .into_iter()
        .map(|(id, name)| (id.to_string(), name.to_string()))
        .collect();
    if presets != expected_presets {
        lost.push(format!("presets: {presets:?}"));
    }
    if local.preset_members("mine-d") != set(&["solo-d", "shared-a"]) {
        lost.push(format!("preset Mine members: {:?}", local.preset_members("mine-d")));
    }
    if local.preset_members("work-a") != set(&["shared-a", "solo-d"]) {
        lost.push(format!("preset Work members: {:?}", local.preset_members("work-a")));
    }

    assert!(lost.is_empty(), "first connect by clone lost:\n  {}", lost.join("\n  "));
}

/// Every file under `root` with its bytes, `.git` aside.
fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git")
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            let rel = e.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            (rel, std::fs::read(e.path()).unwrap())
        })
        .collect();
    files.sort();
    files
}

fn backups_beside(skills: &Path) -> Vec<String> {
    std::fs::read_dir(skills.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("skills-backup-before-clone"))
        .collect()
}

/// A failure inside the carry step keeps `clone_into_unlocked`'s rollback
/// contract: the library is as it was, with no `.git` and no backup left.
#[test]
fn a_failure_while_carrying_puts_the_local_library_back() {
    let env = setup();
    env.remote_holds(&[
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/shared-a.json", skill_meta("shared-a", "shared")),
    ]);
    let local = env.local();
    local.add_skill("solo-d", "solo", Some("https://example.invalid/solo.git"));
    local.add_preset("mine-d", "Mine", &["solo-d"]);
    local.write_metadata();
    fork_files::write(ForkConcern::Pin, "solo-d", &json!({ "pinned": true })).unwrap();
    // A record the carry step cannot read: it fails after the clone and the
    // merge of local folders have already happened.
    std::fs::write(local.skills.join(".skills-manager/skills/broken.json"), "{ not json").unwrap();
    let before = snapshot(&local.skills);

    let err = git_backup::clone_into_unlocked(&local.skills, env.remote_url(), &[]).unwrap_err();

    let msg = format!("{err:#}");
    assert!(msg.contains("broken.json"), "the unreadable file is not named: {msg}");
    assert!(!local.skills.join(".git").exists(), "the clone was left live");
    assert!(!local.skills.join("shared").exists(), "the clone's content was left live");
    assert_eq!(snapshot(&local.skills), before, "the local library changed");
    assert!(backups_beside(&local.skills).is_empty());
}

/// The same folder on both sides under different ids, the remote's folder
/// absent (excluded from its backup): the remote's record adopts the local
/// folder, and the local record and its fork files do not come across.
#[test]
fn a_folder_the_clone_has_a_record_for_keeps_only_that_record() {
    let env = setup();
    env.remote_holds(&[
        ("other/SKILL.md", skill_md("other").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/other-a.json", skill_meta("other-a", "other")),
        // Recorded on the remote, its folder never backed up.
        (".skills-manager/skills/solo-a.json", skill_meta("solo-a", "solo")),
    ]);
    let local = env.local();
    local.add_skill("solo-d", "solo", Some("https://example.invalid/solo.git"));
    local.write_metadata();
    fork_files::write(ForkConcern::Baseline, "solo-d", &json!({ "rev": "x" })).unwrap();

    local.connect_by_clone(env.remote_url()).unwrap();

    assert_eq!(local.ids_at("solo"), vec!["solo-a".to_string()]);
    assert!(local.store.get_skill_by_id("solo-d").unwrap().is_none());
    assert_eq!(local.fork_file(ForkConcern::Baseline, "solo-d"), None);
    assert_eq!(local.ids_at("other"), vec!["other-a".to_string()]);
}

/// A device that hit the bug backed its orphaned folder up: the remote has
/// the folder and no record. This device's record is the only one, so it
/// adopts the folder.
#[test]
fn a_folder_the_clone_has_without_a_record_is_adopted_by_the_local_record() {
    let env = setup();
    env.remote_holds(&[
        ("solo/SKILL.md", skill_md("solo").into_bytes()),
        ("other/SKILL.md", skill_md("other").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/other-a.json", skill_meta("other-a", "other")),
    ]);
    let local = env.local();
    local.add_skill("solo-d", "solo", Some("https://example.invalid/solo.git"));
    local.write_metadata();
    fork_files::write(ForkConcern::Notes, "solo-d", &json!({ "notes": ["mine"] })).unwrap();
    let notes = local.fork_file(ForkConcern::Notes, "solo-d");

    local.connect_by_clone(env.remote_url()).unwrap();

    assert_eq!(local.ids_at("solo"), vec!["solo-d".to_string()]);
    assert_eq!(local.fork_file(ForkConcern::Notes, "solo-d"), notes);
}

/// A remote whose `.skills-manager/` holds no skill index (no
/// `schema.json`): the app rebuilds the index from the database, which
/// keeps the local records, so only their fork files need to come across.
/// No index is created, so the remote's unrecorded folders are still
/// adopted by that rebuild.
#[test]
fn a_clone_without_a_skill_index_gets_the_fork_files_of_the_local_records() {
    let env = setup();
    env.remote_holds(&[
        ("legacy/SKILL.md", skill_md("legacy").into_bytes()),
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/protocol.json", b"{}\n".to_vec()),
    ]);
    let local = env.local();
    local.add_skill("shared-d", "shared", None);
    local.add_skill("solo-d", "solo", Some("https://example.invalid/solo.git"));
    local.write_metadata();
    for concern in ADAPTED {
        fork_files::write(concern, "solo-d", &json!({ "concern": concern.stem() })).unwrap();
    }
    let fork_before: Vec<_> = ADAPTED.iter().map(|c| local.fork_file(*c, "solo-d")).collect();

    git_backup::clone_into_unlocked(&local.skills, env.remote_url(), &[]).unwrap();
    assert!(
        !local.skills.join(".skills-manager/schema.json").exists(),
        "no index may be created: it would hide the remote's unrecorded folders"
    );
    crate::commands::git_backup::reconcile_skills_index_unlocked(&local.store).unwrap();

    assert!(local.store.get_skill_by_id("solo-d").unwrap().is_some());
    let after: Vec<_> = ADAPTED.iter().map(|c| local.fork_file(*c, "solo-d")).collect();
    assert_eq!(after, fork_before);
    assert_eq!(local.ids_at("shared"), vec!["shared-d".to_string()]);
    assert_eq!(local.ids_at("legacy").len(), 1, "the remote's folder is adopted");
}

/// A re-clone (the local `.git` set aside) goes through the same step.
#[test]
fn a_reclone_carries_local_only_records_too() {
    let env = setup();
    env.remote_holds(&[
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/shared-a.json", skill_meta("shared-a", "shared")),
    ]);
    let local = env.local();
    local.add_skill("solo-d", "solo", None);
    local.write_metadata();
    fork_files::write(ForkConcern::Watch, "solo-d", &json!({ "watch": true })).unwrap();
    git(&local.skills, &["init", "-b", "main"]);

    let outcome =
        git_backup::reclone_from_remote_unlocked(&local.skills, env.remote_url(), &[]).unwrap();
    if let Some(kept) = outcome.kept_git {
        let _ = std::fs::remove_dir_all(kept);
    }
    crate::commands::git_backup::reconcile_skills_index_unlocked(&local.store).unwrap();
    sync_metadata::write_all_from_db_unlocked(&local.store).unwrap();

    assert_eq!(local.ids_at("solo"), vec!["solo-d".to_string()]);
    assert!(local.fork_file(ForkConcern::Watch, "solo-d").is_some());
    assert_eq!(local.ids_at("shared"), vec!["shared-a".to_string()]);
}

/// First-connect clone carries `fork-preset-includes.<id>.json` files and
/// remaps local preset IDs when a local preset merges by name into a remote one.
#[test]
fn first_connect_by_clone_carries_and_remaps_preset_includes() {
    let env = setup();
    env.remote_holds(&[
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/shared-a.json", skill_meta("shared-a", "shared")),
        (".skills-manager/scenarios/core-a.json", preset_meta("core-a", "Core")),
        (
            ".skills-manager/scenario-skills/core-a/shared-a.json",
            member_meta("core-a", "shared-a", 0),
        ),
    ]);

    let local = env.local();
    local.add_skill("shared-d", "shared", None);
    local.add_skill("solo-d", "solo", None);
    // Local has "Core" under id `core-d` (collides by name with remote `core-a`)
    // and local-only "Persona" (`persona-d`) which includes `core-d`.
    local.add_preset("core-d", "Core", &["shared-d"]);
    local.add_preset("persona-d", "Persona", &["solo-d"]);
    crate::core::preset_composition::add_preset_include(&local.store, "persona-d", "core-d")
        .unwrap();
    local.write_metadata();

    local.connect_by_clone(env.remote_url()).unwrap();

    // After clone + reindex, `persona-d` must include `core-a` (remapped from `core-d`).
    let includes =
        crate::core::preset_composition::list_preset_includes(&local.store, "persona-d").unwrap();
    assert_eq!(includes.len(), 1);
    assert_eq!(includes[0].included_preset_id, "core-a");

    let effective: BTreeSet<String> =
        crate::core::preset_composition::resolve_preset_effective_skills(&local.store, "persona-d")
            .unwrap()
            .into_iter()
            .collect();
    assert_eq!(effective, set(&["solo-d", "shared-a"]));
}

/// AGY-W9-W1-6 + CODEX-W9-W1-18: clone fails closed (rolling back cleanly) when
/// merging local children into an unreadable destination `fork-preset-includes`
/// file, and retrying after repairing the destination carries the child once.
#[test]
fn r1_agy6_codex18_clone_refuses_unreadable_dest_composition_and_recovers_on_retry() {
    let env = setup();
    env.remote_holds(&[
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/shared-a.json", skill_meta("shared-a", "shared")),
        (".skills-manager/scenarios/work-a.json", preset_meta("work-a", "Work")),
        (
            ".skills-manager/scenario-skills/work-a/shared-a.json",
            member_meta("work-a", "shared-a", 0),
        ),
        (
            ".skills-manager/fork-preset-includes.work-a.json",
            b"{ not valid json".to_vec(),
        ),
    ]);

    let local = env.local();
    local.add_skill("shared-d", "shared", None);
    local.add_skill("solo-d", "solo", None);
    local.add_preset("work-d", "Work", &["shared-d"]);
    local.add_preset("child-d", "Local Child", &["solo-d"]);
    crate::core::preset_composition::add_preset_include(&local.store, "work-d", "child-d")
        .unwrap();
    local.write_metadata();

    let err = local.connect_by_clone(env.remote_url()).unwrap_err();
    assert!(
        format!("{err:#}").contains("unreadable clone file"),
        "expected unreadable clone composition error, got: {err:#}"
    );
    // Rollback preserved local library and local includes cleanly.
    assert!(!local.skills.join(".git").exists());
    assert_eq!(
        crate::core::preset_composition::list_preset_includes(&local.store, "work-d")
            .unwrap()
            .len(),
        1
    );

    // Repair remote file and retry: carries child-d onto remapped work-a exactly once.
    env.remote_holds(&[(
        ".skills-manager/fork-preset-includes.work-a.json",
        br#"{"schema_version":1,"preset_id":"work-a","includes":[]}"#.to_vec(),
    )]);
    local.connect_by_clone(env.remote_url()).unwrap();
    let carried =
        crate::core::preset_composition::list_preset_includes(&local.store, "work-a").unwrap();
    assert_eq!(carried.len(), 1);
    assert_eq!(carried[0].included_preset_id, "child-d");
}

/// CODEX-W9-W1-20: first-connect clone preserves device-local
/// `target_preset_bindings` and `target_preset_exclusions` across same-name
/// preset ID remapping and same-folder skill ID remapping without writing them
/// into `.skills-manager/`.
#[test]
fn r1_codex20_first_connect_clone_preserves_local_bindings_and_exclusions_across_id_remap() {
    let env = setup();
    env.remote_holds(&[
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/shared-a.json", skill_meta("shared-a", "shared")),
        (".skills-manager/scenarios/work-a.json", preset_meta("work-a", "Work")),
        (
            ".skills-manager/scenario-skills/work-a/shared-a.json",
            member_meta("work-a", "shared-a", 0),
        ),
    ]);

    let local = env.local();
    local.add_skill("shared-d", "shared", None);
    local.add_preset("work-d", "Work", &["shared-d"]);

    let agent_dir = env.tmp.path().join("local-agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let target = crate::core::target_registry::DeploymentTargetRecord {
        id: crate::core::target_registry::global_target_id("clone_policy_agent"),
        kind: crate::core::target_registry::TargetKind::GlobalAgent,
        agent_key: "clone_policy_agent".into(),
        instance_key: None,
        project_id: None,
        display_name: "Clone Policy Agent".into(),
        skills_dir: agent_dir.to_string_lossy().to_string(),
        disabled_dir: None,
        recursive_scan: false,
        sync_mode_override: None,
        auto_link_identical: false,
        discovery_source: "manual".into(),
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 1,
    };
    local.store.upsert_deployment_target(&target).unwrap();
    crate::core::preset_bindings::bind_preset_to_target(&local.store, &target.id, "work-d")
        .unwrap();
    crate::core::preset_bindings::set_target_skill_exclusion(
        &local.store,
        &target.id,
        "shared-d",
        true,
        Some("keep off this host"),
    )
    .unwrap();
    local.write_metadata();

    local.connect_by_clone(env.remote_url()).unwrap();

    // Local policy survived ID remapping: work-d -> work-a, shared-d -> shared-a.
    let bindings =
        crate::core::preset_bindings::list_target_preset_bindings(&local.store, Some(&target.id), None)
            .unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].preset_id, "work-a");

    let exclusions =
        crate::core::preset_bindings::list_target_preset_exclusions(&local.store, Some(&target.id))
            .unwrap();
    assert_eq!(exclusions.len(), 1);
    assert_eq!(exclusions[0].skill_id, "shared-a");
    assert_eq!(exclusions[0].reason.as_deref(), Some("keep off this host"));

    // Repeat reconciliation preserves them once and writes zero binding files into `.skills-manager/`.
    crate::commands::git_backup::reconcile_skills_index_unlocked(&local.store).unwrap();
    assert_eq!(
        crate::core::preset_bindings::list_target_preset_bindings(&local.store, Some(&target.id), None)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        crate::core::preset_bindings::list_target_preset_exclusions(&local.store, Some(&target.id))
            .unwrap()
            .len(),
        1
    );
    for entry in walkdir::WalkDir::new(local.skills.join(".skills-manager")) {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(!name.contains("binding") && !name.contains("exclusion"), "leaked {name}");
    }
}

/// Repair-Delta #2 (Item C): an ordinary `reindex_from_metadata` pull where a
/// bound preset `id-old` ("Ops") was deleted and an unrelated preset `id-new`
/// ("Ops") was created MUST NOT transfer `id-old`'s local target binding to
/// `id-new`.
#[test]
fn r2_item_c_ordinary_reindex_same_name_delete_recreate_does_not_transfer_binding() {
    let env = setup();
    let local = env.local();
    local.add_skill("s-ops", "s-ops", None);
    local.add_preset("id-old", "Ops", &["s-ops"]);

    let agent_dir = env.tmp.path().join("ops-agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let target = crate::core::target_registry::DeploymentTargetRecord {
        id: crate::core::target_registry::global_target_id("ops_agent"),
        kind: crate::core::target_registry::TargetKind::GlobalAgent,
        agent_key: "ops_agent".into(),
        instance_key: None,
        project_id: None,
        display_name: "Ops Agent".into(),
        skills_dir: agent_dir.to_string_lossy().to_string(),
        disabled_dir: None,
        recursive_scan: false,
        sync_mode_override: None,
        auto_link_identical: false,
        discovery_source: "manual".into(),
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 1,
    };
    local.store.upsert_deployment_target(&target).unwrap();
    crate::core::preset_bindings::bind_preset_to_target(&local.store, &target.id, "id-old")
        .unwrap();
    local.write_metadata();

    // Simulate an ordinary remote pull that deleted `id-old` ("Ops") and added
    // a brand-new unrelated preset `id-new` ("Ops") without any first-connect clone.
    let meta = local.skills.join(".skills-manager");
    std::fs::remove_file(meta.join("scenarios").join("id-old.json")).unwrap();
    let old_ss_dir = meta.join("scenario-skills").join("id-old");
    if old_ss_dir.exists() {
        std::fs::remove_dir_all(&old_ss_dir).unwrap();
    }
    std::fs::write(
        meta.join("scenarios").join("id-new.json"),
        preset_meta("id-new", "Ops"),
    )
    .unwrap();
    std::fs::create_dir_all(meta.join("scenario-skills").join("id-new")).unwrap();
    std::fs::write(
        meta.join("scenario-skills")
            .join("id-new")
            .join("s-ops.json"),
        member_meta("id-new", "s-ops", 0),
    )
    .unwrap();

    crate::core::sync_metadata::reindex_from_metadata(&local.store).unwrap();

    let scenarios = local.store.get_all_scenarios().unwrap();
    assert!(scenarios.iter().any(|s| s.id == "id-new"));
    assert!(!scenarios.iter().any(|s| s.id == "id-old"));
    let bindings =
        crate::core::preset_bindings::list_target_preset_bindings(&local.store, Some(&target.id), None)
            .unwrap();
    assert!(
        bindings.is_empty(),
        "ordinary reindex must NEVER transfer binding from deleted id-old to unrelated same-name id-new: {bindings:?}"
    );
}

/// Item C: a failed sidecar write for confirmed clone ID remaps rolls back
/// `clone_into_unlocked` cleanly (preserving the local library and local policy),
/// and retrying once writable carries bindings and exclusions cleanly.
#[test]
fn r2_item_c_sidecar_write_failure_rolls_back_clone_and_retry_carries_policy() {
    let env = setup();
    env.remote_holds(&[
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/shared-a.json", skill_meta("shared-a", "shared")),
        (".skills-manager/scenarios/work-a.json", preset_meta("work-a", "Work")),
        (
            ".skills-manager/scenario-skills/work-a/shared-a.json",
            member_meta("work-a", "shared-a", 0),
        ),
    ]);

    let local = env.local();
    local.add_skill("shared-d", "shared", None);
    local.add_preset("work-d", "Work", &["shared-d"]);

    let agent_dir = env.tmp.path().join("sidecar-fail-agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let target = crate::core::target_registry::DeploymentTargetRecord {
        id: crate::core::target_registry::global_target_id("sidecar_fail_agent"),
        kind: crate::core::target_registry::TargetKind::GlobalAgent,
        agent_key: "sidecar_fail_agent".into(),
        instance_key: None,
        project_id: None,
        display_name: "Sidecar Fail Agent".into(),
        skills_dir: agent_dir.to_string_lossy().to_string(),
        disabled_dir: None,
        recursive_scan: false,
        sync_mode_override: None,
        auto_link_identical: false,
        discovery_source: "manual".into(),
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 1,
    };
    local.store.upsert_deployment_target(&target).unwrap();
    crate::core::preset_bindings::bind_preset_to_target(&local.store, &target.id, "work-d")
        .unwrap();
    crate::core::preset_bindings::set_target_skill_exclusion(
        &local.store,
        &target.id,
        "shared-d",
        true,
        Some("local rule"),
    )
    .unwrap();
    local.write_metadata();

    // Inject sidecar write failure by placing a directory at the unified sidecar path.
    let sidecar_path = super::pending_clone_id_remaps_path();
    std::fs::create_dir_all(&sidecar_path).unwrap();

    let err = local.connect_by_clone(env.remote_url()).unwrap_err();
    assert!(
        format!("{err:#}").contains("Failed to persist confirmed clone ID remaps"),
        "expected sidecar write failure, got: {err:#}"
    );
    // Rollback kept the local library intact (not converted to a git clone) and
    // preserved local target bindings and exclusions untouched!
    assert!(!local.skills.join(".git").exists());
    assert!(local.skills.join("shared/SKILL.md").is_file());
    assert_eq!(
        crate::core::preset_bindings::list_target_preset_bindings(
            &local.store,
            Some(&target.id),
            None
        )
        .unwrap()[0]
            .preset_id,
        "work-d"
    );
    assert_eq!(
        crate::core::preset_bindings::list_target_preset_exclusions(
            &local.store,
            Some(&target.id)
        )
        .unwrap()[0]
            .skill_id,
        "shared-d"
    );

    // Clear the injected obstacle and retry: clone succeeds and carries local policy once.
    std::fs::remove_dir_all(&sidecar_path).unwrap();
    local.connect_by_clone(env.remote_url()).unwrap();
    let bindings = crate::core::preset_bindings::list_target_preset_bindings(
        &local.store,
        Some(&target.id),
        None,
    )
    .unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].preset_id, "work-a");
    let exclusions = crate::core::preset_bindings::list_target_preset_exclusions(
        &local.store,
        Some(&target.id),
    )
    .unwrap();
    assert_eq!(exclusions.len(), 1);
    assert_eq!(exclusions[0].skill_id, "shared-a");
    assert_eq!(exclusions[0].reason.as_deref(), Some("local rule"));
    assert!(!sidecar_path.exists());
}

/// Item C: in external-store layouts (`skills_dir.parent() != central_repo::base_dir()`),
/// producer and consumer share `central_repo::base_dir()/.skills-manager.clone-id-remaps.json`
/// so local bindings and exclusions survive first-connect clone ID remapping.
#[test]
fn r2_item_c_external_store_layout_uses_unified_base_dir_sidecar() {
    struct ExternalSkillsOverrideGuard;
    impl Drop for ExternalSkillsOverrideGuard {
        fn drop(&mut self) {
            central_repo::set_runtime_skills_dir_override(None);
        }
    }

    let env = setup();
    let ext_base = env.tmp.path().join("external-base");
    let ext_parent = env.tmp.path().join("external-workspace");
    let ext_skills = ext_parent.join("my-skills-root");
    std::fs::create_dir_all(&ext_base).unwrap();
    std::fs::create_dir_all(&ext_skills).unwrap();
    central_repo::set_test_home_dir_override(Some(env.tmp.path().join("home")));
    central_repo::set_test_config_path_override(Some(env.tmp.path().join("config/repo.json")));
    central_repo::set_test_base_dir_override(Some(ext_base.clone()));
    let _ext_guard = ExternalSkillsOverrideGuard;
    central_repo::set_runtime_skills_dir_override(Some(ext_skills.clone()));

    env.remote_holds(&[
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (".skills-manager/skills/shared-a.json", skill_meta("shared-a", "shared")),
        (".skills-manager/scenarios/work-a.json", preset_meta("work-a", "Work")),
        (
            ".skills-manager/scenario-skills/work-a/shared-a.json",
            member_meta("work-a", "shared-a", 0),
        ),
    ]);

    let store = SkillStore::new(&central_repo::db_path()).unwrap();
    let local = Local {
        skills: ext_skills.clone(),
        store,
    };
    assert_ne!(
        ext_skills.parent().unwrap(),
        central_repo::base_dir().as_path(),
        "external-store layout must place skills_dir outside central_repo::base_dir()"
    );
    local.add_skill("shared-d", "shared", None);
    local.add_preset("work-d", "Work", &["shared-d"]);

    let agent_dir = env.tmp.path().join("ext-agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let target = crate::core::target_registry::DeploymentTargetRecord {
        id: crate::core::target_registry::global_target_id("ext_agent"),
        kind: crate::core::target_registry::TargetKind::GlobalAgent,
        agent_key: "ext_agent".into(),
        instance_key: None,
        project_id: None,
        display_name: "External Store Agent".into(),
        skills_dir: agent_dir.to_string_lossy().to_string(),
        disabled_dir: None,
        recursive_scan: false,
        sync_mode_override: None,
        auto_link_identical: false,
        discovery_source: "manual".into(),
        enabled: true,
        hidden: false,
        created_at: 1,
        updated_at: 1,
    };
    local.store.upsert_deployment_target(&target).unwrap();
    crate::core::preset_bindings::bind_preset_to_target(&local.store, &target.id, "work-d")
        .unwrap();
    crate::core::preset_bindings::set_target_skill_exclusion(
        &local.store,
        &target.id,
        "shared-d",
        true,
        Some("ext keep off"),
    )
    .unwrap();
    local.write_metadata();

    local.connect_by_clone(env.remote_url()).unwrap();

    assert!(
        !ext_parent.join(".skills-manager.clone-id-remaps.json").exists(),
        "sidecar must NEVER be written beside external skills_dir.parent()"
    );
    assert!(
        !super::pending_clone_id_remaps_path().exists(),
        "unified base_dir sidecar must be consumed cleanly after reindex"
    );
    let bindings = crate::core::preset_bindings::list_target_preset_bindings(
        &local.store,
        Some(&target.id),
        None,
    )
    .unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].preset_id, "work-a");
    let exclusions = crate::core::preset_bindings::list_target_preset_exclusions(
        &local.store,
        Some(&target.id),
    )
    .unwrap();
    assert_eq!(exclusions.len(), 1);
    assert_eq!(exclusions[0].skill_id, "shared-a");
    assert_eq!(exclusions[0].reason.as_deref(), Some("ext keep off"));
}

/// CODEX-W10-W1-16: first-connect clone + reindex carries a local-only skill
/// curation note onto the winning remote skill ID when both devices have the
/// same folder path under different IDs, while preserving any existing remote note.
#[test]
fn w10_r1_first_connect_clone_carries_same_path_skill_curation_note_and_survives_reindex() {
    let env = setup();
    env.remote_holds(&[
        ("shared/SKILL.md", skill_md("shared").into_bytes()),
        (".skills-manager/schema.json", SCHEMA.to_vec()),
        (
            ".skills-manager/skills/shared-a.json",
            skill_meta("shared-a", "shared"),
        ),
    ]);

    let local = env.local();
    local.add_skill("shared-d", "shared", None);
    local.write_metadata();
    crate::core::curation_notes::set_curation_note(
        crate::core::curation_notes::CurationNoteScope::Skill,
        "shared-d",
        "Keep tuned for Acumatica workflows",
    )
    .unwrap();

    local.connect_by_clone(env.remote_url()).unwrap();

    let carried = crate::core::curation_notes::get_curation_note(
        crate::core::curation_notes::CurationNoteScope::Skill,
        "shared-a",
    )
    .unwrap()
    .expect("local skill curation note should be remapped to winning remote ID shared-a");
    assert_eq!(carried.target_key, "shared-a");
    assert_eq!(carried.note, "Keep tuned for Acumatica workflows");
    assert!(
        crate::core::curation_notes::get_curation_note(
            crate::core::curation_notes::CurationNoteScope::Skill,
            "shared-d",
        )
        .unwrap()
        .is_none(),
        "old unmapped skill note should not remain after reindex"
    );
}

/// AGY-W10-W1-5 part 3: when the remote clone has no `schema.json` and the local
/// library has not yet exported `scenarios/*.json`, local `fork-preset-note.*.json`
/// files are still carried cleanly.
#[test]
fn w10_r1_schema_absent_clone_carries_local_preset_note_without_scenarios_dir() {
    let env = setup();
    env.remote_holds(&[
        ("remote-only/SKILL.md", skill_md("remote-only").into_bytes()),
        (".skills-manager/.keep", b"".to_vec()),
    ]);

    let local = env.local();
    local.add_preset("p-unexported", "Unexported", &[]);
    crate::core::curation_notes::set_curation_note(
        crate::core::curation_notes::CurationNoteScope::Preset,
        "p-unexported",
        "Preserved across schema-absent clone",
    )
    .unwrap();
    // Ensure `local/.skills-manager/scenarios/` does not exist before clone.
    let scenarios_dir = local.skills.join(".skills-manager/scenarios");
    if scenarios_dir.exists() {
        std::fs::remove_dir_all(&scenarios_dir).unwrap();
    }

    local.connect_by_clone(env.remote_url()).unwrap();

    let note = crate::core::curation_notes::get_curation_note(
        crate::core::curation_notes::CurationNoteScope::Preset,
        "p-unexported",
    )
    .unwrap()
    .expect("preset note must survive schema-absent clone even without scenarios/");
    assert_eq!(note.note, "Preserved across schema-absent clone");
}
