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

#[cfg(windows)]
fn is_junction(path: &Path) -> bool {
    sync_engine::entry_kind(path).unwrap() == sync_engine::EntryKind::Junction
}

#[cfg(windows)]
fn record_link(store: &SkillStore, skill_id: &str, agent: &str, target: &Path) {
    store
        .insert_target(&app_lib::core::skill_store::SkillTargetRecord {
            id: format!("{skill_id}-{agent}"),
            skill_id: skill_id.to_string(),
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
        record_link(&store, "skill-demo", agent, target);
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
    assert!(is_junction(&antigravity), "a dry run changes nothing");
    assert_eq!(recorded("antigravity"), "symlink");
    assert_eq!(store.list_audit(None).unwrap().len(), audit_before);

    let report = deploy_demo(&store, &agents, false);
    assert_eq!(report.changed_pairs, 1);
    assert!(!is_junction(&antigravity));
    let on_disk = if is_link(&antigravity) { "symlink" } else { "copy" };
    assert_eq!(recorded("antigravity"), on_disk);
    assert!(antigravity.join("SKILL.md").is_file());
    assert!(is_junction(&other), "Test Agent reads junctions: kept");
    assert_eq!(store.list_audit(None).unwrap().len(), audit_before + 1);
    assert!(deploy_demo(&store, &agents, true).conversions.is_empty());
}

/// Review finding 1: an Antigravity junction whose target is gone is still
/// listed (`junction::exists` followed it, found nothing, and called it no
/// junction), and a true symbolic link beside it is not.
#[cfg(windows)]
#[test]
fn a_dry_run_lists_a_dangling_antigravity_junction_and_not_a_true_symlink() {
    use app_lib::core::skill_store::SkillRecord;

    let tmp = tempdir().unwrap();
    let (store, _) = sync_mode_fixture(tmp.path(), "symlink");
    let antigravity_root = tmp.path().join("antigravity-skills");
    fs::create_dir_all(&antigravity_root).unwrap();
    store
        .set_setting(
            "custom_tool_paths",
            &serde_json::json!({ "antigravity": antigravity_root }).to_string(),
        )
        .unwrap();

    let gone = tmp.path().join("old-library/demo");
    fs::create_dir_all(&gone).unwrap();
    let dangling = antigravity_root.join("demo");
    junction::create(&gone, &dangling).unwrap();
    fs::remove_dir(&gone).unwrap();
    assert!(!dangling.exists(), "the junction resolves to nothing");
    record_link(&store, "skill-demo", "antigravity", &dangling);

    let kept_source = tmp.path().join("central/kept");
    fs::create_dir_all(&kept_source).unwrap();
    fs::write(kept_source.join("SKILL.md"), "---\nname: kept\n---\n").unwrap();
    let kept = antigravity_root.join("kept");
    let has_symlink = std::os::windows::fs::symlink_dir(&kept_source, &kept).is_ok();
    let mut references = vec!["demo".to_string()];
    if has_symlink {
        store
            .insert_skill(&SkillRecord {
                id: "skill-kept".to_string(),
                name: "kept".to_string(),
                description: None,
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: kept_source.to_string_lossy().to_string(),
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
        record_link(&store, "skill-kept", "antigravity", &kept);
        references.push("kept".to_string());
    } else {
        eprintln!("skipped the true-symlink half: this machine cannot create one");
    }

    let report = run_skill_deployment(
        &store,
        &references,
        &["antigravity".to_string()],
        true,
        true,
    )
    .unwrap();
    assert_eq!(
        listed(&report),
        [("antigravity", "symlink", OffModeReason::Junction)]
    );
    assert_eq!(report.conversions[0].skill, "demo");
    assert_eq!(report.changed_pairs, 1);
    assert!(is_junction(&dangling), "a dry run changes nothing");
    if has_symlink {
        assert_eq!(
            sync_engine::entry_kind(&kept).unwrap(),
            sync_engine::EntryKind::Symlink
        );
    }
}

/// Round 2 B6: two agents read one directory. Deploying to Antigravity alone
/// rewrites the junction both of them read, so the dry run lists both pairs
/// and the deploy audits both.
#[cfg(windows)]
#[test]
fn a_dry_run_lists_every_agent_reading_a_junction_it_rewrites() {
    let tmp = tempdir().unwrap();
    let (store, target_root) = sync_mode_fixture(tmp.path(), "symlink");
    store
        .set_setting(
            "custom_tool_paths",
            &serde_json::json!({ "antigravity": target_root }).to_string(),
        )
        .unwrap();
    let shared = target_root.join("demo");
    junction::create(tmp.path().join("central/demo"), &shared).unwrap();
    for agent in ["antigravity", "test_agent"] {
        record_link(&store, "skill-demo", agent, &shared);
    }
    let audit_before = store.list_audit(None).unwrap().len();

    let report = deploy_demo(&store, &["antigravity"], true);
    assert_eq!(
        listed(&report),
        [
            ("antigravity", "symlink", OffModeReason::Junction),
            ("test_agent", "symlink", OffModeReason::Junction)
        ]
    );
    assert_eq!(report.changed_pairs, 2);
    assert!(is_junction(&shared), "a dry run changes nothing");

    let report = deploy_demo(&store, &["antigravity"], false);
    assert_eq!(report.changed_pairs, 2);
    assert!(!is_junction(&shared));
    assert!(shared.join("SKILL.md").is_file());
    let audits = store.list_audit(None).unwrap();
    assert_eq!(audits.len(), audit_before + 2, "both pairs audited");
    assert!(deploy_demo(&store, &["antigravity"], true)
        .conversions
        .is_empty());
}

/// Round 2 B2: a deploy whose conversion fails is neither counted as done nor
/// audited: the command fails naming the pair, and the link and its record
/// stay. Once the failure is gone, the same deploy converts it.
#[test]
fn a_deploy_whose_conversion_fails_reports_it_and_audits_nothing() {
    let tmp = tempdir().unwrap();
    let (store, target_root) = sync_mode_fixture(tmp.path(), "symlink");
    let target = target_root.join("demo");
    deploy_demo(&store, &["test_agent"], false);
    assert!(is_link(&target));
    store.set_setting("sync_mode", "copy").unwrap();
    let audit_before = store.list_audit(None).unwrap().len();

    let Some(unreadable) = Unreadable::hold(&tmp.path().join("central/demo/SKILL.md")) else {
        eprintln!("skipped: this user can read a file it made unreadable");
        return;
    };
    let err = run_skill_deployment(
        &store,
        &["demo".to_string()],
        &["test_agent".to_string()],
        true,
        false,
    )
    .unwrap_err();
    drop(unreadable);

    assert!(
        format!("{err:#}").contains("skill-demo@test_agent: still on the old mode"),
        "{err:#}"
    );
    assert!(is_link(&target), "the link stays");
    assert_eq!(recorded_mode(&store), "symlink");
    assert_eq!(
        store.list_audit(None).unwrap().len(),
        audit_before,
        "nothing audited"
    );

    let report = deploy_demo(&store, &["test_agent"], false);
    assert_eq!(report.changed_pairs, 1);
    assert!(!is_link(&target));
    assert_eq!(recorded_mode(&store), "copy");
    assert_eq!(store.list_audit(None).unwrap().len(), audit_before + 1);
}

/// A file no copy can read while this lives: held open without sharing on
/// Windows, mode 000 on Unix (`None` where the user still reads it, as root).
struct Unreadable {
    #[cfg(windows)]
    _held: fs::File,
    #[cfg(unix)]
    path: std::path::PathBuf,
}

impl Unreadable {
    #[cfg(windows)]
    fn hold(file: &Path) -> Option<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        let held = fs::File::options()
            .read(true)
            .share_mode(0)
            .open(file)
            .unwrap();
        Some(Self { _held: held })
    }

    #[cfg(unix)]
    fn hold(file: &Path) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(file, fs::Permissions::from_mode(0o000)).unwrap();
        let guard = Self {
            path: file.to_path_buf(),
        };
        fs::read(file).is_err().then_some(guard)
    }
}

#[cfg(unix)]
impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o644));
    }
}
