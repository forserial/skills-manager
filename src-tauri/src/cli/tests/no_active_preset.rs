//! sm-m4g: with no preset active, opening the library from the CLI leaves it
//! that way, and the commands that need an active preset say so.
//!
//! The case runs as a probe in a child test process, because the library root
//! is process-wide state.

use super::*;
use app_lib::core::skill_store::{ScenarioRecord, SkillRecord};
use std::fs;
use std::process::Command;
use tempfile::tempdir;

const PROBE_ENV: &str = "SKILLS_MANAGER_CLI_NO_ACTIVE_PRESET_PROBE";
const AGENT: &str = "test_agent";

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

#[test]
fn a_command_with_no_active_preset_reports_none_and_syncs_nothing() {
    let root = tempdir().unwrap();
    let probe = format!(
        "{}::no_active_preset_probe",
        module_path!().split_once("::").unwrap().1
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &probe, "--ignored", "--nocapture", "--test-threads=1"])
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

#[test]
#[ignore = "run by a_command_with_no_active_preset_reports_none_and_syncs_nothing in a child process"]
fn no_active_preset_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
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
