//! sm-m4g: with no preset active, opening the library from the CLI leaves it
//! that way, and the commands that need an active preset say so.
//!
//! sm-7ez: every command agrees on whether a preset is active, also when the
//! active mark names a preset that no longer exists, and `skills install
//! --sync` with none active is refused before it installs anything.
//!
//! sm-sxw: `presets deactivate` on the active preset leaves none active. It
//! used to apply the first other preset and deploy that preset's skills.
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

/// Makes `preset` the active one and deploys its skills, as the app does.
fn apply(store: &SkillStore, preset: &str) {
    let refusals = scenario_service::apply_scenario_to_default(store, preset).unwrap();
    assert!(refusals.is_empty(), "{refusals:?}");
}

/// The skills deployed to the agent, by the library's records and by the
/// agent's folder. The two must agree.
fn deployed_skills(store: &SkillStore, agent_dir: &Path) -> Vec<String> {
    let mut recorded: Vec<String> = store
        .get_all_targets()
        .unwrap()
        .into_iter()
        .map(|target| target.skill_id)
        .collect();
    recorded.sort();
    let mut in_folder: Vec<String> = fs::read_dir(agent_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    in_folder.sort();
    assert_eq!(recorded, in_folder, "records and agent folder disagree");
    recorded
}

fn deactivate_report(preset: &str, removed: usize, active: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "preset_id": preset,
        "preset_name": preset,
        "removed_target_count": removed,
        "active_preset_id": active,
        "active_preset_name": active,
    })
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

    // Closing another preset must not re-sync the gone one as if it were
    // active.
    let deactivate_kept = PresetArgs {
        command: PresetCommand::Deactivate {
            reference: "kept".to_string(),
        },
    };
    run_presets(deactivate_kept, &open(), true).unwrap();
    assert_eq!(footprint(&library, &agent_dir), before);
}

/// sm-sxw: closing the active preset removes its deployments and activates
/// nothing, even with other presets to choose from. Skills outside it keep
/// their deployments exactly as they were.
#[test]
fn deactivating_the_active_preset_activates_no_other() {
    run_probe("deactivate_active_preset_probe");
}

#[test]
#[ignore = "run by deactivating_the_active_preset_activates_no_other in a child process"]
fn deactivate_active_preset_probe() {
    let Some(root) = probe_root() else { return };
    let agent_dir = root.join("agent-skills");
    let library = library_with_one_agent(&root, &agent_dir);
    // `next` is the preset the old command applied in the closed one's place.
    add_preset(&library, "active", 0);
    add_preset(&library, "next", 1);
    add_preset(&library, "deployed", 2);
    apply(&library, "active");
    let open = || app_state::initialize_cli_store().unwrap();
    run_preset_deployment(&open(), "deployed", &[], true, false).unwrap();
    assert_eq!(deployed_skills(&library, &agent_dir), ["active-skill", "deployed-skill"]);
    let outside = library.get_targets_for_skill("deployed-skill").unwrap();

    let report = deactivate_preset(&open(), "active").unwrap();

    let current = current_preset(&open()).unwrap();
    assert!(current.is_none(), "{:?} became active", current.map(|preset| preset.name));
    assert_eq!(render_json(&current, true), "null", "presets current");
    assert_eq!(deployed_skills(&library, &agent_dir), ["deployed-skill"]);
    assert_eq!(
        serde_json::to_value(library.get_targets_for_skill("deployed-skill").unwrap()).unwrap(),
        serde_json::to_value(outside).unwrap()
    );

    // Both outputs keep the keys and say null, the JSON one and the
    // indented one a person reads.
    let expected = deactivate_report("active", 1, None);
    let compact: serde_json::Value = serde_json::from_str(&render_json(&report, true)).unwrap();
    assert_eq!(compact, expected);
    let indented = render_json(&report, false);
    assert!(indented.contains("\"active_preset_id\": null"), "{indented}");
    assert!(indented.contains("\"active_preset_name\": null"), "{indented}");
}

/// sm-sxw: closing the active preset when it is the only one leaves none
/// active, and closing it again with none active changes nothing.
#[test]
fn deactivating_the_only_preset_leaves_none_active() {
    run_probe("deactivate_only_preset_probe");
}

#[test]
#[ignore = "run by deactivating_the_only_preset_leaves_none_active in a child process"]
fn deactivate_only_preset_probe() {
    let Some(root) = probe_root() else { return };
    let agent_dir = root.join("agent-skills");
    let library = library_with_one_agent(&root, &agent_dir);
    add_preset(&library, "only", 0);
    apply(&library, "only");
    let open = || app_state::initialize_cli_store().unwrap();
    assert_eq!(deployed_skills(&library, &agent_dir), ["only-skill"]);

    let report = deactivate_preset(&open(), "only").unwrap();
    assert_eq!(serde_json::to_value(&report).unwrap(), deactivate_report("only", 1, None));
    assert!(current_preset(&open()).unwrap().is_none());
    assert!(deployed_skills(&library, &agent_dir).is_empty());

    let closed = footprint(&library, &agent_dir);
    let again = deactivate_preset(&open(), "only").unwrap();
    assert_eq!(serde_json::to_value(&again).unwrap(), deactivate_report("only", 0, None));
    assert_eq!(footprint(&library, &agent_dir), closed);
}

/// In v12 (`active_scenario` retired), `apply_scenario_to_default` deploys
/// without leaving a global active preset, so `presets deactivate` removes
/// only that preset's deployments and reports `active_preset_id: null`.
/// If a legacy `active_scenario` row is explicitly present on disk, deactivating
/// another preset still preserves and re-syncs that active preset.
#[test]
fn deactivating_another_preset_keeps_the_active_one() {
    run_probe("deactivate_other_preset_probe");
}

#[test]
#[ignore = "run by deactivating_another_preset_keeps_the_active_one in a child process"]
fn deactivate_other_preset_probe() {
    let Some(root) = probe_root() else { return };
    let agent_dir = root.join("agent-skills");
    let library = library_with_one_agent(&root, &agent_dir);
    add_preset(&library, "active", 0);
    add_preset(&library, "other", 1);
    library.add_skill_to_scenario("other", "active-skill").unwrap();
    sync_metadata::write_all_from_db(&library).unwrap();
    apply(&library, "active");
    let open = || app_state::initialize_cli_store().unwrap();
    assert!(
        current_preset(&open()).unwrap().is_none(),
        "v12 apply_scenario_to_default must not leave active_scenario set"
    );
    run_preset_deployment(&open(), "other", &[], true, false).unwrap();
    assert_eq!(deployed_skills(&library, &agent_dir), ["active-skill", "other-skill"]);

    // With no global active preset in v12, deactivating "other" removes its
    // deployments (both active-skill and other-skill) and leaves none active.
    let report = deactivate_preset(&open(), "other").unwrap();
    let expected = deactivate_report("other", 2, None);
    assert_eq!(serde_json::to_value(&report).unwrap(), expected);
    assert!(current_preset(&open()).unwrap().is_none());
    assert!(deployed_skills(&library, &agent_dir).is_empty());

    // Legacy compatibility: if an explicit active_scenario row exists,
    // deactivating another preset still preserves and re-syncs it.
    apply(&library, "active");
    library.set_active_scenario("active").unwrap();
    run_preset_deployment(&open(), "other", &[], true, false).unwrap();
    let report_legacy = deactivate_preset(&open(), "other").unwrap();
    assert_eq!(
        serde_json::to_value(&report_legacy).unwrap(),
        deactivate_report("other", 1, Some("active"))
    );
    assert_eq!(
        current_preset(&open()).unwrap().map(|p| p.id).as_deref(),
        Some("active")
    );
    assert_eq!(deployed_skills(&library, &agent_dir), ["active-skill"]);
}

/// sm-sxw + sm-4bv: `apply_scenario_to_default` and `deactivate_preset` both
/// serialize under `RepoLock`, and v12 `apply_scenario_to_default` never leaves
/// `active_scenario` populated.
#[test]
fn deactivating_a_preset_keeps_the_one_another_client_applied_meanwhile() {
    run_probe("deactivate_while_another_applies_probe");
}

#[test]
#[ignore = "run by deactivating_a_preset_keeps_the_one_another_client_applied_meanwhile in a child process"]
fn deactivate_while_another_applies_probe() {
    let Some(root) = probe_root() else { return };
    let agent_dir = root.join("agent-skills");
    let library = library_with_one_agent(&root, &agent_dir);
    add_preset(&library, "closed", 0);
    add_preset(&library, "applied", 1);
    library.add_skill_to_scenario("applied", "closed-skill").unwrap();
    sync_metadata::write_all_from_db(&library).unwrap();
    apply(&library, "closed");
    let cli = app_state::initialize_cli_store().unwrap();

    // Verify sm-4bv: apply_scenario_to_default blocks until another thread's RepoLock drops.
    let holder = RepoLock::acquire_foreground("test lock holder").unwrap();
    std::thread::scope(|scope| {
        let apply_handle = scope.spawn(|| apply(&library, "applied"));
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert!(
            !apply_handle.is_finished(),
            "sm-4bv: apply_scenario_to_default must wait for RepoLock"
        );
        drop(holder);
        apply_handle.join().unwrap();
    });
    assert!(current_preset(&cli).unwrap().is_none());
    assert_eq!(
        deployed_skills(&library, &agent_dir),
        ["applied-skill", "closed-skill"]
    );

    // And deactivate_preset likewise waits on RepoLock and removes only "closed"'s skill.
    let other_client = RepoLock::acquire_foreground("another client").unwrap();
    let report = std::thread::scope(|scope| {
        let deactivate = scope.spawn(|| deactivate_preset(&cli, "closed"));
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert!(!deactivate.is_finished(), "the close did not wait for the repo lock");
        drop(other_client);
        deactivate.join().unwrap()
    })
    .unwrap();

    let expected = deactivate_report("closed", 1, None);
    assert_eq!(serde_json::to_value(&report).unwrap(), expected);
    assert!(current_preset(&cli).unwrap().is_none());
    assert_eq!(deployed_skills(&library, &agent_dir), ["applied-skill"]);
}

/// CODEX-W9-W1-12: `skills sync --preset P --tool T` never populates retired
/// `active_scenario` on either success or refusal, and only deploys to `T`.
#[test]
fn skills_sync_with_preset_and_tool_never_sets_active_preset_sm_w1_12() {
    run_probe("skills_sync_preset_tool_probe");
}

#[test]
#[ignore = "run by skills_sync_with_preset_and_tool_never_sets_active_preset_sm_w1_12 in a child process"]
fn skills_sync_preset_tool_probe() {
    let Some(root) = probe_root() else { return };
    let agent_a = root.join("agent-a");
    let agent_b = root.join("agent-b");
    central_repo::set_runtime_base_dir_override(Some(root.join("base")));
    central_repo::set_runtime_skills_dir_override(Some(root.join("skills")));
    for dir in [&root.join("base/skills"), &root.join("skills"), &agent_a, &agent_b] {
        fs::create_dir_all(dir).unwrap();
    }
    let store = SkillStore::new(&central_repo::db_path()).unwrap();
    let custom_tools = [
        tool_adapters::CustomToolDef {
            key: "agent_a".to_string(),
            display_name: "Agent A".to_string(),
            skills_dir: agent_a.to_string_lossy().to_string(),
            project_relative_skills_dir: None,
            category: Default::default(),
            icon: None,
        },
        tool_adapters::CustomToolDef {
            key: "agent_b".to_string(),
            display_name: "Agent B".to_string(),
            skills_dir: agent_b.to_string_lossy().to_string(),
            project_relative_skills_dir: None,
            category: Default::default(),
            icon: None,
        },
    ];
    let builtin_tools: Vec<String> = tool_adapters::default_tool_adapters()
        .into_iter()
        .map(|adapter| adapter.key)
        .collect();
    store
        .set_setting("custom_tools", &serde_json::to_string(&custom_tools).unwrap())
        .unwrap();
    store
        .set_setting(
            "disabled_tools",
            &serde_json::to_string(&builtin_tools).unwrap(),
        )
        .unwrap();

    add_preset(&store, "work", 0);

    // 1. Successful tool-filtered sync deploys ONLY to agent_a and keeps active_scenario empty.
    let report = run_sync(&store, Some("work"), Some("agent_a"), false).unwrap();
    assert!(report.ok);
    assert!(current_preset(&store).unwrap().is_none());
    assert!(agent_a.join("work-skill").exists());
    assert!(!agent_b.join("work-skill").exists());

    // 2. Refused tool-filtered sync (unmanaged occupant in agent_b) ALSO leaves active_scenario empty.
    fs::create_dir_all(agent_b.join("work-skill")).unwrap();
    fs::write(agent_b.join("work-skill").join("SKILL.md"), "unmanaged").unwrap();
    let err = run_sync(&store, Some("work"), Some("agent_b"), false);
    assert!(err.is_err(), "unmanaged occupant must refuse sync");
    assert!(current_preset(&store).unwrap().is_none());
}
