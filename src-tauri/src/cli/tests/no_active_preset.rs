//! sm-m4g: with no preset active, opening the library from the CLI leaves it
//! that way, and the commands that need an active preset say so.
//!
//! sm-7ez: every command agrees on whether a preset is active, also when the
//! active mark names a preset that no longer exists, and `skills install
//! --sync` with none active is refused before it installs anything.
//!
//! Each case runs as a probe in a child test process, because the library
//! root is process-wide state.

use super::*;
use app_lib::core::skill_store::{ScenarioRecord, SkillRecord};
use std::fs;
use std::process::Command;
use tempfile::tempdir;

const PROBE_ENV: &str = "SKILLS_MANAGER_CLI_NO_ACTIVE_PRESET_PROBE";
const AGENT: &str = "test_agent";
const SYNC_NEEDS_A_PRESET: &str = "no active preset; pass --sync-preset <preset> instead of --sync";

/// Runs `probe` in a child test process whose library and temporary folder
/// are inside a scratch root.
fn run_probe(probe: &str) {
    let root = tempdir().unwrap();
    let temp = root.path().join("tmp");
    fs::create_dir_all(&temp).unwrap();
    let name = format!("{}::{probe}", module_path!().split_once("::").unwrap().1);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--ignored", "--nocapture", "--test-threads=1"])
        .env(PROBE_ENV, root.path())
        .env("TMP", &temp)
        .env("TEMP", &temp)
        .env("TMPDIR", &temp)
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

/// A scratch library whose only agent deploys to `agent_dir`.
fn library_with_one_agent(root: &Path, agent_dir: &Path) -> SkillStore {
    central_repo::set_runtime_base_dir_override(Some(root.join("base")));
    central_repo::set_runtime_skills_dir_override(Some(root.join("skills")));
    for dir in [&root.join("base/skills"), &root.join("skills"), agent_dir] {
        fs::create_dir_all(dir).unwrap();
    }

    let store = SkillStore::new(&central_repo::db_path()).unwrap();
    let custom_tools = [tool_adapters::CustomToolDef {
        key: AGENT.to_string(),
        display_name: "Test Agent".to_string(),
        skills_dir: agent_dir.to_string_lossy().to_string(),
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
        store.set_setting(setting, &value).unwrap();
    }

    // The probe runs a real sync, so no agent of this machine may be enabled.
    let enabled: Vec<String> = tool_adapters::enabled_installed_adapters(&store)
        .into_iter()
        .map(|adapter| adapter.key)
        .collect();
    assert_eq!(enabled, [AGENT]);
    store
}

/// A preset with one skill of its own, named `<preset>-skill`.
fn add_preset(store: &SkillStore, preset: &str, sort_order: i32) {
    let skill = format!("{preset}-skill");
    let dir = central_repo::skills_dir().join(&skill);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), format!("---\nname: {skill}\n---\n")).unwrap();
    store
        .insert_skill(&SkillRecord {
            id: skill.clone(),
            name: skill.clone(),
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
        })
        .unwrap();
    store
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
    store.add_skill_to_scenario(preset, &skill).unwrap();
    sync_metadata::write_all_from_db(store).unwrap();
}

/// Leave the active mark naming `preset` after its row is gone. The foreign
/// key prevents this in the app's own connections, so only a write made with
/// foreign keys off leaves it: another tool, or an old version.
fn delete_preset_but_keep_it_marked_active(store: &SkillStore, preset: &str) {
    store.set_active_scenario(preset).unwrap();
    let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    conn.execute("DELETE FROM scenarios WHERE id = ?1", [preset])
        .unwrap();
    sync_metadata::write_all_from_db(store).unwrap();
    assert_eq!(
        store.get_active_scenario_id().unwrap().as_deref(),
        Some(preset)
    );
}

/// A skill folder outside the library, to install with `--local`.
fn skill_source(root: &Path, name: &str) -> PathBuf {
    let dir = root.join("sources").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
    dir
}

fn install_local(
    store: &SkillStore,
    source: &Path,
    sync: SyncTarget,
) -> anyhow::Result<InstallReport> {
    run_install(store, &source.to_string_lossy(), None, InstallKind::Local, sync)
}

/// Everything an install or a sync could change: the library's skills and
/// folders, the deployment records and the agent's folder.
#[derive(Debug, PartialEq)]
struct Footprint {
    skill_ids: Vec<String>,
    library_folders: Vec<PathBuf>,
    deployments: serde_json::Value,
    agent_entries: Vec<PathBuf>,
}

fn footprint(store: &SkillStore, agent_dir: &Path) -> Footprint {
    let sorted_entries = |dir: &Path| {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        entries.sort();
        entries
    };
    let mut skill_ids: Vec<String> = store
        .get_all_skills()
        .unwrap()
        .into_iter()
        .map(|skill| skill.id)
        .collect();
    skill_ids.sort();

    Footprint {
        skill_ids,
        library_folders: sorted_entries(&central_repo::skills_dir()),
        deployments: serde_json::to_value(store.get_all_targets().unwrap()).unwrap(),
        agent_entries: sorted_entries(agent_dir),
    }
}

#[test]
fn a_command_with_no_active_preset_reports_none_and_syncs_nothing() {
    run_probe("no_active_preset_probe");
}

#[test]
#[ignore = "run by a_command_with_no_active_preset_reports_none_and_syncs_nothing in a child process"]
fn no_active_preset_probe() {
    let Some(root) = probe_root() else { return };
    let agent_dir = root.join("agent-skills");
    let library = library_with_one_agent(&root, &agent_dir);
    add_preset(&library, "active", 0);
    add_preset(&library, "remaining", 1);
    library.set_active_scenario("active").unwrap();
    preset_cmd::delete_preset_internal(&library, "active").unwrap();

    // Every command opens the library first, so each read gets its own open.
    let open = || app_state::initialize_cli_store().unwrap();
    // First, so that a failure names the preset a sync would have deployed.
    let synced = run_sync(&open(), None, None, false);
    let deployed = fs::read_dir(&agent_dir).unwrap().count();
    assert!(
        matches!(&synced, Err(err) if err.to_string() == "no active preset; pass --preset"),
        "sync reported {:?} and left {deployed} skill(s) with the agent",
        synced.map(|report| report.preset_name)
    );
    assert_eq!(deployed, 0);
    assert!(library.get_all_targets().unwrap().is_empty());

    let current = current_preset(&open()).unwrap();
    assert!(current.is_none(), "{:?}", current.map(|preset| preset.name));
    assert_eq!(repo_status(&open()).active_preset_id, None);
    let err = resolve_scenario(&open(), "current").unwrap_err();
    assert_eq!(err.to_string(), "no active preset");
    assert_eq!(list_presets(&open()).unwrap().len(), 1);
}

/// `install --sync` used to install the skill, sync nothing and report
/// success when no preset was active.
#[test]
fn install_sync_with_no_active_preset_installs_nothing() {
    run_probe("install_sync_probe");
}

#[test]
#[ignore = "run by install_sync_with_no_active_preset_installs_nothing in a child process"]
fn install_sync_probe() {
    let Some(root) = probe_root() else { return };
    let agent_dir = root.join("agent-skills");
    let library = library_with_one_agent(&root, &agent_dir);
    add_preset(&library, "named", 0);
    let open = || app_state::initialize_cli_store().unwrap();
    let before = footprint(&library, &agent_dir);

    let refused = install_local(&open(), &skill_source(&root, "refused"), SyncTarget::Active);
    assert_eq!(refused.unwrap_err().to_string(), SYNC_NEEDS_A_PRESET);
    assert_eq!(footprint(&library, &agent_dir), before);

    let plain = install_local(&open(), &skill_source(&root, "plain"), SyncTarget::None).unwrap();
    assert!(!plain.synced);
    assert_eq!(plain.preset_id, None);
    assert!(library.get_skill_by_id(&plain.skill_id).unwrap().is_some());

    let named_preset = SyncTarget::Specific("named".to_string());
    let into_named = install_local(&open(), &skill_source(&root, "into-named"), named_preset).unwrap();
    assert!(into_named.synced);
    assert_eq!(into_named.preset_id.as_deref(), Some("named"));
    let members = library.get_skill_ids_for_scenario("named").unwrap();
    assert!(members.contains(&into_named.skill_id), "{members:?}");

    let current = current_preset(&open()).unwrap();
    assert!(current.is_none(), "an install made {:?} active", current.map(|preset| preset.name));
}

/// A mark naming a preset that is gone: every command reports no active
/// preset, and none syncs the gone preset's skills, which its memberships
/// still list because the delete skipped the foreign key.
#[test]
fn an_active_mark_naming_a_deleted_preset_counts_as_none() {
    run_probe("dangling_active_mark_probe");
}

#[test]
#[ignore = "run by an_active_mark_naming_a_deleted_preset_counts_as_none in a child process"]
fn dangling_active_mark_probe() {
    let Some(root) = probe_root() else { return };
    let agent_dir = root.join("agent-skills");
    let library = library_with_one_agent(&root, &agent_dir);
    add_preset(&library, "kept", 0);
    add_preset(&library, "gone", 1);
    delete_preset_but_keep_it_marked_active(&library, "gone");
    let open = || app_state::initialize_cli_store().unwrap();
    let before = footprint(&library, &agent_dir);

    let current = current_preset(&open()).unwrap();
    assert!(current.is_none(), "{:?}", current.map(|preset| preset.name));
    assert_eq!(repo_status(&open()).active_preset_id, None);
    let err = resolve_scenario(&open(), "current").unwrap_err();
    assert_eq!(err.to_string(), "no active preset");
    let synced = run_sync(&open(), None, None, false);
    assert_eq!(
        synced.map(|report| report.preset_name).unwrap_err().to_string(),
        "no active preset; pass --preset"
    );
    let refused = install_local(&open(), &skill_source(&root, "refused"), SyncTarget::Active);
    assert_eq!(refused.unwrap_err().to_string(), SYNC_NEEDS_A_PRESET);
    assert_eq!(footprint(&library, &agent_dir), before);

    // What deactivating the active preset does is sm-sxw's; closing another
    // one must not re-sync the gone preset as if it were active.
    let deactivate_kept = PresetArgs {
        command: PresetCommand::Deactivate {
            reference: "kept".to_string(),
        },
    };
    run_presets(deactivate_kept, &open(), true).unwrap();
    assert_eq!(footprint(&library, &agent_dir), before);
}
