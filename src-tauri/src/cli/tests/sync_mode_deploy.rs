//! sm-1pg.2: `skills deploy --dry-run` lists the deployments that the deploy
//! and the conversion at app start would rewrite for their mode alone, and
//! changes nothing on disk, in the database or in the audit log.
//!
//! Every agent here deploys under a temporary directory: a custom agent, and
//! Antigravity through a path override, never the machine's own folders.

use super::tests::{recorded_mode, sync_mode_fixture};
use super::*;
use scenario_service::OffModeReason;
use std::fs;
use tempfile::tempdir;

fn deploy_demo(store: &SkillStore, agents: &[&str], dry_run: bool) -> SkillDeploymentReport {
    let agents: Vec<String> = agents.iter().map(|agent| agent.to_string()).collect();
    run_skill_deployment(store, &["demo".to_string()], &agents, true, dry_run).unwrap()
}

fn listed(report: &SkillDeploymentReport) -> Vec<(&str, &str, OffModeReason)> {
    report
        .conversions
        .iter()
        .map(|conversion| (conversion.agent.as_str(), conversion.recorded_mode.as_str(), conversion.reason))
        .collect()
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).unwrap().file_type().is_symlink()
}

#[test]
fn a_dry_run_lists_the_links_a_switch_to_copy_converts() {
    let tmp = tempdir().unwrap();
    let (store, target_root) = sync_mode_fixture(tmp.path(), "symlink");
    let target = target_root.join("demo");
    deploy_demo(&store, &["test_agent"], false);
    assert!(is_link(&target));
    let report = deploy_demo(&store, &["test_agent"], true);
    assert!(report.conversions.is_empty(), "same mode: nothing to convert");
    let json = serde_json::to_value(&report).unwrap();
    assert!(json.get("conversions").is_none(), "omitted when empty");

    store.set_setting("sync_mode", "copy").unwrap();
    let audit_before = store.list_audit(None).unwrap().len();
    let report = deploy_demo(&store, &["test_agent"], true);
    assert_eq!(report.changed_pairs, 1);
    assert_eq!(listed(&report), [("test_agent", "symlink", OffModeReason::SyncMode)]);
    assert_eq!(report.conversions[0].skill, "demo");
    assert_eq!(Path::new(&report.conversions[0].target_path), target);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["conversions"][0]["reason"], "sync_mode");
    assert!(is_link(&target), "a dry run changes nothing on disk");
    assert_eq!(recorded_mode(&store), "symlink", "nor in the database");
    assert_eq!(store.list_audit(None).unwrap().len(), audit_before, "nor in the audit log");

    let conversion = scenario_service::convert_targets_to_sync_mode(&store).unwrap();
    assert_eq!(
        conversion.converted,
        [("skill-demo".to_string(), "test_agent".to_string())],
        "the conversion changes what the dry run listed"
    );
    assert!(!is_link(&target));
    assert_eq!(recorded_mode(&store), "copy");
    assert!(deploy_demo(&store, &["test_agent"], true).conversions.is_empty());
}

/// #653, adapted: an Antigravity junction is listed and another agent's is
/// not; the deploy then replaces only the Antigravity one, and its record says
/// what is on disk now.
#[cfg(windows)]
#[test]
fn a_dry_run_lists_an_antigravity_junction_and_not_another_agents() {
    use app_lib::core::skill_store::SkillTargetRecord;

    let tmp = tempdir().unwrap();
    let (store, target_root) = sync_mode_fixture(tmp.path(), "symlink");
    let antigravity_root = tmp.path().join("antigravity-skills");
    store
        .set_setting(
            "custom_tool_paths",
            &serde_json::json!({ "antigravity": antigravity_root }).to_string(),
        )
        .unwrap();
    let source = tmp.path().join("central/demo");
    let antigravity = antigravity_root.join("demo");
    let other = target_root.join("demo");
    for (agent, target) in [("antigravity", &antigravity), ("test_agent", &other)] {
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        junction::create(&source, target).unwrap();
        store
            .insert_target(&SkillTargetRecord {
                id: format!("demo-{agent}"),
                skill_id: "skill-demo".to_string(),
                tool: agent.to_string(),
                target_path: target.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
            })
            .unwrap();
    }
    let recorded = |agent: &str| {
        store
            .get_all_targets()
            .unwrap()
            .into_iter()
            .find(|target| target.tool == agent)
            .unwrap()
            .mode
    };
    let agents = ["antigravity", "test_agent"];
    let audit_before = store.list_audit(None).unwrap().len();

    let report = deploy_demo(&store, &agents, true);
    assert_eq!(report.changed_pairs, 1);
    assert_eq!(listed(&report), [("antigravity", "symlink", OffModeReason::Junction)]);
    assert!(sync_engine::is_directory_junction(&antigravity), "a dry run changes nothing");
    assert_eq!(recorded("antigravity"), "symlink");
    assert_eq!(store.list_audit(None).unwrap().len(), audit_before);

    let report = deploy_demo(&store, &agents, false);
    assert_eq!(report.changed_pairs, 1);
    assert!(!sync_engine::is_directory_junction(&antigravity));
    let on_disk = if is_link(&antigravity) { "symlink" } else { "copy" };
    assert_eq!(recorded("antigravity"), on_disk);
    assert!(antigravity.join("SKILL.md").is_file());
    assert!(sync_engine::is_directory_junction(&other), "Test Agent reads junctions: kept");
    assert_eq!(store.list_audit(None).unwrap().len(), audit_before + 1);
    assert!(deploy_demo(&store, &agents, true).conversions.is_empty());
}
