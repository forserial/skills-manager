//! sm-m4g / sm-z65: what opening a library does to its presets. Every test goes
//! through `initialize_store` (the app's start) or `initialize_cli_store` (what
//! each CLI command runs first), on a scratch library.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard};

use crate::commands::presets::delete_preset_internal;
use crate::core::skill_store::{ScenarioRecord, SkillRecord, SkillStore};
use crate::core::tool_adapters::{self, CustomToolDef};
use crate::core::{app_state, central_repo, scenario_service, sync_metadata};

const AGENT: &str = "test_agent";

fn start_app() -> Arc<SkillStore> {
    app_state::initialize_store().unwrap().0
}

fn open_from_cli() -> Arc<SkillStore> {
    app_state::initialize_cli_store().unwrap()
}

struct Library {
    _lock: MutexGuard<'static, ()>,
    tmp: tempfile::TempDir,
    store: SkillStore,
}

impl Drop for Library {
    fn drop(&mut self) {
        central_repo::set_test_base_dir_override(None);
        central_repo::set_test_home_dir_override(None);
        central_repo::set_test_config_path_override(None);
    }
}

impl Library {
    /// A library nobody has opened yet, with one agent that skills deploy to.
    fn new(sync_mode: &str) -> Self {
        let lock = central_repo::test_base_dir_lock();
        let tmp = tempfile::tempdir().unwrap();
        // Opening a library also reads the app's config and takes a lease beside
        // it, so those are redirected along with the library.
        central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_test_config_path_override(Some(tmp.path().join("config/repo.json")));
        central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
        fs::create_dir_all(central_repo::skills_dir()).unwrap();

        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        store.set_setting("sync_mode", sync_mode).unwrap();
        let library = Self {
            _lock: lock,
            tmp,
            store,
        };
        library.use_only_the_test_agent();
        library
    }

    fn agent_dir(&self) -> PathBuf {
        self.tmp.path().join("agent-skills")
    }

    fn use_only_the_test_agent(&self) {
        fs::create_dir_all(self.agent_dir()).unwrap();
        let custom_tools = vec![CustomToolDef {
            key: AGENT.to_string(),
            display_name: "Test Agent".to_string(),
            skills_dir: self.agent_dir().to_string_lossy().to_string(),
            project_relative_skills_dir: None,
            category: Default::default(),
            icon: None,
        }];
        let builtin_tools: Vec<String> = tool_adapters::default_tool_adapters()
            .into_iter()
            .map(|adapter| adapter.key)
            .collect();
        for (setting, value) in [
            ("custom_tools", serde_json::to_string(&custom_tools).unwrap()),
            ("disabled_tools", serde_json::to_string(&builtin_tools).unwrap()),
        ] {
            self.store.set_setting(setting, &value).unwrap();
        }
    }

    fn skill_dir(&self, skill: &str) -> PathBuf {
        central_repo::skills_dir().join(skill)
    }

    fn add_skill(&self, skill: &str, enabled: bool) {
        let dir = self.skill_dir(skill);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("---\nname: {skill}\n---\n")).unwrap();
        self.store
            .insert_skill(&SkillRecord {
                id: skill.to_string(),
                name: skill.to_string(),
                description: None,
                source_type: "import".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: dir.to_string_lossy().to_string(),
                content_hash: None,
                enabled,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
    }

    /// A preset with one skill of its own, named `<preset>-skill`.
    fn add_preset(&self, preset: &str, sort_order: i32) {
        let skill = format!("{preset}-skill");
        self.add_skill(&skill, true);
        self.store
            .insert_scenario(&ScenarioRecord {
                id: preset.to_string(),
                name: preset.to_string(),
                description: None,
                icon: None,
                sort_order,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        self.store.add_skill_to_scenario(preset, &skill).unwrap();
        sync_metadata::write_all_from_db(&self.store).unwrap();
    }

    /// Two presets, "first" at the top of the list and "applied" below it. Only
    /// "applied" was ever applied, so only its skill is deployed.
    fn with_an_applied_preset(sync_mode: &str) -> Self {
        let library = Self::new(sync_mode);
        library.add_preset("first", 0);
        library.add_preset("applied", 1);
        let refusals =
            scenario_service::apply_scenario_to_default(&library.store, "applied").unwrap();
        assert!(refusals.is_empty(), "{refusals:?}");
        assert_eq!(library.deployed_skills(), ["applied-skill"]);
        library
    }

    /// A library that has a skill and had a preset, which its owner deleted.
    fn with_every_preset_deleted() -> Self {
        let library = Self::new("copy");
        library.add_preset("only", 0);
        library.store.set_active_scenario("only").unwrap();
        delete_preset_internal(&library.store, "only").unwrap();
        library
    }

    fn deployed_skills(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.agent_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn deployments(&self) -> Deployments {
        let links = self
            .deployed_skills()
            .into_iter()
            .map(|name| {
                let destination = fs::read_link(self.agent_dir().join(&name)).ok();
                (name, destination)
            })
            .collect();
        Deployments {
            records: serde_json::to_value(self.store.get_all_targets().unwrap()).unwrap(),
            links,
            files: files_under(&self.agent_dir()),
        }
    }

    /// The id in the active-preset record, if a preset with that id exists.
    fn active_preset(&self) -> Option<String> {
        let active = self.store.get_active_scenario_id().unwrap()?;
        self.preset_ids().contains(&active).then_some(active)
    }

    fn preset_ids(&self) -> Vec<String> {
        let presets = self.store.get_all_scenarios().unwrap();
        presets.into_iter().map(|preset| preset.id).collect()
    }

    /// Delete a preset's row and leave the active-preset record pointing at it.
    /// The foreign key prevents this in the app's own connections.
    fn delete_preset_but_keep_it_recorded_as_active(&self, preset: &str) {
        self.store.set_active_scenario(preset).unwrap();
        let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        conn.execute("DELETE FROM scenarios WHERE id = ?1", [preset])
            .unwrap();
        sync_metadata::write_all_from_db(&self.store).unwrap();
        assert_eq!(
            self.store.get_active_scenario_id().unwrap().as_deref(),
            Some(preset)
        );
    }
}

/// Everything startup could change about what agents have.
#[derive(Debug, PartialEq)]
struct Deployments {
    records: serde_json::Value,
    /// Each entry of the agent's skills folder with its link destination, or
    /// `None` for a copy.
    links: Vec<(String, Option<PathBuf>)>,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

fn files_under(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    walkdir::WalkDir::new(dir)
        .follow_links(true)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let content = fs::read(entry.path()).unwrap();
            (entry.into_path(), content)
        })
        .collect()
}

// ── presets exist, none is active ──

#[test]
fn app_start_without_an_active_preset_changes_nothing() {
    for sync_mode in ["symlink", "copy"] {
        let library = Library::with_an_applied_preset(sync_mode);
        library.store.clear_active_scenario().unwrap();
        let before = library.deployments();

        start_app();

        assert_eq!(library.active_preset(), None, "{sync_mode}");
        assert_eq!(library.deployments(), before, "{sync_mode}");
        assert_eq!(library.preset_ids(), ["first", "applied"], "{sync_mode}");
    }
}

#[test]
fn app_start_with_a_deleted_preset_recorded_as_active_changes_nothing() {
    for sync_mode in ["symlink", "copy"] {
        let library = Library::with_an_applied_preset(sync_mode);
        library.delete_preset_but_keep_it_recorded_as_active("applied");
        let before = library.deployments();

        start_app();

        assert_eq!(library.active_preset(), None, "{sync_mode}");
        assert_eq!(library.deployments(), before, "{sync_mode}");
    }
}

/// The worst case of the old fallback: activating the remaining preset replaced
/// an agent's copy whose library content had changed since, and with it a file
/// that existed nowhere else.
#[test]
fn app_start_after_deleting_the_active_preset_keeps_files_only_the_agent_has() {
    let library = Library::with_an_applied_preset("copy");
    scenario_service::apply_skills_to_tools(
        &library.store,
        &["first-skill".to_string()],
        &[AGENT.to_string()],
        scenario_service::BatchApplyMode::Add,
    )
    .unwrap();
    delete_preset_internal(&library.store, "applied").unwrap();
    let note = library.agent_dir().join("first-skill/notes.md");
    fs::write(&note, "only the agent has this").unwrap();
    fs::write(library.skill_dir("first-skill").join("SKILL.md"), "changed").unwrap();
    let before = library.deployments();

    start_app();

    assert_eq!(fs::read_to_string(&note).unwrap(), "only the agent has this");
    assert_eq!(library.deployments(), before);
    assert_eq!(library.active_preset(), None);
}

#[test]
fn a_cli_command_does_not_choose_a_preset() {
    let after_deleting_the_active_preset = |library: &Library| {
        delete_preset_internal(&library.store, "applied").unwrap();
    };
    let with_a_deleted_preset_recorded_as_active = |library: &Library| {
        library.delete_preset_but_keep_it_recorded_as_active("applied");
    };
    let cases: [(&str, &dyn Fn(&Library)); 2] = [
        ("none active", &after_deleting_the_active_preset),
        ("deleted preset", &with_a_deleted_preset_recorded_as_active),
    ];

    for (case, prepare) in cases {
        let library = Library::with_an_applied_preset("copy");
        prepare(&library);
        let before = library.deployments();

        open_from_cli();
        assert_eq!(library.active_preset(), None, "{case}");
        assert_eq!(library.preset_ids(), ["first"], "{case}");

        // A start after the command must not find a preset to deploy either.
        start_app();
        assert_eq!(library.active_preset(), None, "{case}");
        assert_eq!(library.deployments(), before, "{case}");
    }
}

// ── v12: active_scenario is retired — startup never activates or auto-syncs ──

#[test]
fn app_start_never_auto_deploys_or_overwrites_even_with_stale_active_row() {
    let library = Library::new("copy");
    library.add_preset("first", 0);
    library.add_preset("chosen", 1);
    library.store.set_active_scenario("chosen").unwrap();

    start_app();
    assert!(
        library.deployed_skills().is_empty(),
        "v12 startup must not auto-deploy a preset"
    );

    // Even when a skill is already deployed in copy mode and the library changes,
    // startup must not silently overwrite the agent's copy.
    scenario_service::apply_skills_to_tools(
        &library.store,
        &["chosen-skill".to_string()],
        &[AGENT.to_string()],
        scenario_service::BatchApplyMode::Add,
    )
    .unwrap();
    let deployed = library.agent_dir().join("chosen-skill/SKILL.md");
    let before = fs::read_to_string(&deployed).unwrap();
    fs::write(library.skill_dir("chosen-skill").join("SKILL.md"), "changed").unwrap();
    start_app();
    assert_eq!(fs::read_to_string(&deployed).unwrap(), before);
}

#[test]
fn apply_and_cli_open_leave_no_active_preset_in_v12() {
    let library = Library::with_an_applied_preset("copy");
    assert_eq!(library.active_preset(), None);

    open_from_cli();

    assert_eq!(library.active_preset(), None);
    assert_eq!(library.deployed_skills(), ["applied-skill"]);
}

// ── no presets ──

fn assert_opens_with_one_stable_default(library: &Library, case: &str, opens: &[fn() -> Arc<SkillStore>]) {
    opens[0]();
    let presets = library.store.get_all_scenarios().unwrap();
    assert_eq!(presets.len(), 1, "{case}: {presets:?}");
    assert_eq!(presets[0].name, "Default", "{case}");
    let created = presets[0].id.clone();
    assert_eq!(library.active_preset(), None, "{case}");

    for open in &opens[1..] {
        open();
        assert_eq!(library.preset_ids(), [created.clone()], "{case}");
        assert_eq!(library.active_preset(), None, "{case}");
    }
}

#[test]
fn a_new_library_gets_one_default_preset() {
    let cases: [(&str, [fn() -> Arc<SkillStore>; 3]); 2] = [
        ("app first", [start_app, start_app, open_from_cli]),
        ("CLI first", [open_from_cli, open_from_cli, start_app]),
    ];
    for (case, opens) in cases {
        let library = Library::new("copy");
        assert_opens_with_one_stable_default(&library, case, &opens);
    }
}

/// From before the library had metadata: skills in the database only. A skill
/// that was switched off makes opening the library write the metadata, which
/// must not turn it into a library whose presets were deleted.
#[test]
fn a_library_from_before_metadata_gets_one_default_preset() {
    let cases: [(&str, [fn() -> Arc<SkillStore>; 3]); 2] = [
        ("app first", [start_app, start_app, open_from_cli]),
        ("CLI first", [open_from_cli, open_from_cli, start_app]),
    ];
    for (case, opens) in cases {
        let library = Library::new("copy");
        library.add_skill("switched-off", false);
        assert!(!sync_metadata::metadata_exists());
        assert_opens_with_one_stable_default(&library, case, &opens);
    }
}

#[test]
fn a_library_whose_presets_were_all_deleted_stays_without_presets() {
    let opens: [(&str, fn() -> Arc<SkillStore>); 2] = [("app", start_app), ("CLI", open_from_cli)];
    for (opened_by, open) in opens {
        // Git does not keep the empty folder that records "no presets", so after
        // a clone or a restore only the skills' metadata is left.
        for preset_folder_survives in [true, false] {
            let library = Library::with_every_preset_deleted();
            if !preset_folder_survives {
                fs::remove_dir_all(sync_metadata::metadata_dir().join("scenarios")).unwrap();
            }

            for _ in 0..2 {
                open();
                let case = format!("{opened_by}, preset folder: {preset_folder_survives}");
                assert_eq!(library.preset_ids(), Vec::<String>::new(), "{case}");
                assert_eq!(library.store.get_active_scenario_id().unwrap(), None, "{case}");
            }
        }
    }
}

/// The app cannot tell this library from an emptied one, so it does not get a
/// "Default" preset. See `is_new_library`.
#[test]
fn a_new_database_on_a_library_without_preset_records_gets_no_preset() {
    let opens: [(&str, fn() -> Arc<SkillStore>); 2] = [("app", start_app), ("CLI", open_from_cli)];
    for (opened_by, open) in opens {
        let library = Library::new("copy");
        library.add_skill("cloned", true);
        sync_metadata::ensure_skill_metadata(&library.store, "cloned").unwrap();
        assert!(!sync_metadata::metadata_dir().join("scenarios").exists());
        // What is left for a new database to find: the folder and its metadata.
        library.store.delete_skill("cloned").unwrap();

        for _ in 0..2 {
            open();
            assert_eq!(library.preset_ids(), Vec::<String>::new(), "{opened_by}");
            assert_eq!(library.active_preset(), None, "{opened_by}");
        }
        assert!(library.store.get_skill_by_id("cloned").unwrap().is_some());
    }
}

/// The "Default" preset of a new library is in the database only until
/// something writes all metadata. Metadata that says nothing about presets must
/// not take it away.
#[test]
fn metadata_without_preset_records_leaves_the_presets_in_the_database() {
    let library = Library::new("copy");
    start_app();
    let default_preset = library.preset_ids();
    assert_eq!(default_preset.len(), 1);
    library.add_skill("installed", true);
    sync_metadata::ensure_skill_metadata(&library.store, "installed").unwrap();
    assert!(!sync_metadata::metadata_dir().join("scenarios").exists());

    for open in [start_app, open_from_cli] {
        open();
        assert_eq!(library.preset_ids(), default_preset);
        assert_eq!(library.active_preset(), None);
    }
}

/// sm-0c6: concurrent first opens on a brand-new empty library atomically seed
/// at most one unselected `"Default"` preset without duplicate-key errors.
#[test]
fn concurrent_first_open_seeds_exactly_one_default_preset_sm_0c6() {
    let library = Library::new("copy");
    let db_path = central_repo::db_path();
    let results: Vec<Result<Option<ScenarioRecord>, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let db = db_path.clone();
                scope.spawn(move || {
                    let store = SkillStore::new(&db).map_err(|e| format!("{e:#}"))?;
                    store
                        .seed_default_scenario_if_empty()
                        .map_err(|e| format!("{e:#}"))
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for res in &results {
        assert!(res.is_ok(), "concurrent seed failed: {res:?}");
    }
    let seeded_count = results
        .iter()
        .filter(|r| r.as_ref().ok().and_then(|o| o.as_ref()).is_some())
        .count();
    assert_eq!(seeded_count, 1, "exactly one opener should insert Default");

    let presets = library.store.get_all_scenarios().unwrap();
    assert_eq!(presets.len(), 1);
    assert_eq!(presets[0].name, "Default");
    assert_eq!(library.active_preset(), None);
}
