//! sm-1pg.3 (upstream 24f74cd): `skills install` takes exactly one skill,
//! and a dry run of `skills remove` or `skills adopt --git-url` fails where
//! the real run fails.
//!
//! What touches a library runs as a probe in a child test process, because
//! the library root is process-wide state.

use super::*;
use app_lib::core::skill_store::SkillRecord;
use std::fs;
use std::process::Command;
use tempfile::tempdir;

const PROBE_ENV: &str = "SKILLS_MANAGER_CLI_CONTRACTS_PROBE";

fn write_skill(dir: &Path, name: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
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

/// A scratch library at `root/library`, opened the way the CLI opens one.
fn open_library(root: &Path) -> Arc<SkillStore> {
    let lib = root.join("library");
    central_repo::set_runtime_base_dir_override(Some(lib.join("base")));
    central_repo::set_runtime_skills_dir_override(Some(lib.join("skills")));
    app_state::initialize_cli_store().unwrap()
}

fn install_local(store: &SkillStore, folder: &Path) -> anyhow::Result<InstallReport> {
    run_install(
        store,
        &folder.to_string_lossy(),
        None,
        InstallKind::Local,
        SyncTarget::None,
    )
}

fn library_entries() -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = fs::read_dir(central_repo::skills_dir())
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    entries.sort();
    entries
}

fn library_skill_names(store: &SkillStore) -> Vec<String> {
    let mut names: Vec<String> = store
        .get_all_skills()
        .unwrap()
        .into_iter()
        .map(|skill| skill.name)
        .collect();
    names.sort();
    names
}

// ── one skill per install ──

/// `skills install <repo>` on a repository that groups its skills under
/// `skills/` used to copy that whole folder in as one skill and report
/// success. It must refuse and name the skills to choose from instead.
#[test]
fn a_source_with_several_skills_is_refused_with_its_candidates() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path();
    write_skill(&repo.join("skills/alpha"), "alpha");
    write_skill(&repo.join("skills/beta"), "beta-name");

    let err = single_skill_dir(repo, &repo.join("skills")).unwrap_err();
    let envelope = error_envelope(&err);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["code"], "MULTIPLE_SKILLS_FOUND");
    let candidates = envelope["details"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    // Relative to the repository root, so the path can go straight into a
    // `…/tree/<branch>/<path>` URL.
    assert_eq!(candidates[0]["path"], "skills/alpha");
    assert_eq!(candidates[0]["name"], "alpha");
    assert_eq!(candidates[1]["path"], "skills/beta");
    assert_eq!(candidates[1]["name"], "beta-name");
}

#[test]
fn a_source_with_no_skill_is_refused() {
    let tmp = tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("docs")).unwrap();

    let err = single_skill_dir(tmp.path(), tmp.path()).unwrap_err();
    let envelope = error_envelope(&err);
    assert_eq!(envelope["code"], "SKILL_NOT_FOUND");
    assert!(envelope.get("details").is_none());
}

#[test]
fn a_source_with_one_skill_resolves_to_it() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write_skill(root, "root-skill");
    assert_eq!(single_skill_dir(root, root).unwrap(), root);

    let nested = tempdir().unwrap();
    write_skill(&nested.path().join("skills/only"), "only");
    assert_eq!(
        single_skill_dir(nested.path(), nested.path()).unwrap(),
        nested.path().join("skills/only")
    );
}

/// The scan follows directory links, so a link to a skill elsewhere on
/// disk must not count as one of the source's skills.
#[cfg(unix)]
#[test]
fn a_linked_skill_outside_the_source_is_not_a_candidate() {
    let outside = tempdir().unwrap();
    write_skill(&outside.path().join("elsewhere"), "elsewhere");
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write_skill(&root.join("skills/inside"), "inside");
    std::os::unix::fs::symlink(outside.path().join("elsewhere"), root.join("skills/linked"))
        .unwrap();

    assert_eq!(
        single_skill_dir(root, &root.join("skills")).unwrap(),
        root.join("skills/inside")
    );
}

#[test]
fn install_takes_exactly_one_skill() {
    run_probe("install_probe");
}

/// Through `skills install --local`: the refusals install nothing, and a
/// folder holding one nested skill installs that skill, not the folder.
#[test]
#[ignore = "run by install_takes_exactly_one_skill in a child process"]
fn install_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    let before = library_entries();

    let several = root.join("sources/several");
    write_skill(&several.join("skills/alpha"), "alpha");
    write_skill(&several.join("skills/beta"), "beta");
    let err = install_local(&store, &several).unwrap_err();
    let envelope = error_envelope(&err);
    assert_eq!(envelope["code"], "MULTIPLE_SKILLS_FOUND");
    assert_eq!(envelope["details"]["candidates"].as_array().unwrap().len(), 2);

    let empty = root.join("sources/empty");
    fs::create_dir_all(empty.join("docs")).unwrap();
    let err = install_local(&store, &empty).unwrap_err();
    assert_eq!(error_envelope(&err)["code"], "SKILL_NOT_FOUND");

    assert!(library_skill_names(&store).is_empty(), "a refused install wrote a skill");
    assert_eq!(library_entries(), before, "a refused install copied a folder in");

    let wrapper = root.join("sources/wrapper");
    write_skill(&wrapper.join("skills/only"), "only");
    let report = install_local(&store, &wrapper).unwrap();
    assert_eq!(report.name, "only");
    let installed = store.get_skill_by_id(&report.skill_id).unwrap().unwrap();
    assert_eq!(
        installed.source_ref.as_deref().map(PathBuf::from),
        Some(wrapper.join("skills/only")),
        "an update must re-import the skill's folder, not the wrapper"
    );
    assert!(Path::new(&installed.central_path).join("SKILL.md").is_file());
}

// ── a dry run fails where the real run fails ──

#[test]
fn dry_runs_refuse_what_the_real_run_refuses() {
    run_probe("dry_run_probe");
}

/// A local skill row named `id` for the folder `dir`.
fn local_row(id: &str, dir: &Path) -> SkillRecord {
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

/// A dry run used to preview a success for refs it could not resolve, for
/// a skill recorded outside the library, which the real run never deletes
/// (sm-1pg.3 A7), and for an adopt `--git-url` that the real run refuses.
#[test]
#[ignore = "run by dry_runs_refuse_what_the_real_run_refuses in a child process"]
fn dry_run_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    let kept = central_repo::skills_dir().join("kept");
    write_skill(&kept, "kept");
    store.insert_skill(&local_row("kept", &kept)).unwrap();

    let refs = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    let err = run_remove(&store, &refs(&["kept", "no-such-skill"]), false, true).unwrap_err();
    assert!(format!("{err:#}").contains("no-such-skill"), "{err:#}");
    let preview = run_remove(&store, &refs(&["kept"]), false, true).unwrap();
    assert_eq!(preview.deleted, 1);
    assert!(kept.join("SKILL.md").is_file(), "a dry run deleted the skill");

    let elsewhere = root.join("elsewhere").join("outside");
    write_skill(&elsewhere, "outside");
    store.insert_skill(&local_row("outside", &elsewhere)).unwrap();
    for dry_run in [true, false] {
        let err = run_remove(&store, &refs(&["kept", "outside"]), true, dry_run).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("outside: This skill is recorded outside the library"), "{message}");
        assert!(store.get_skill_by_id("outside").unwrap().is_some());
        assert!(store.get_skill_by_id("kept").unwrap().is_some());
        assert!(elsewhere.join("SKILL.md").is_file() && kept.join("SKILL.md").is_file());
    }

    let scan = root.join("agent-skills");
    write_skill(&scan.join("one"), "one");
    write_skill(&scan.join("two"), "two");
    let git_url = Some("https://github.com/owner/repo/tree/main/one");
    let err = run_adopt(&store, &[scan.clone()], git_url, None, true).unwrap_err();
    assert!(format!("{err:#}").contains("exactly one adoptable skill"), "{err:#}");
    let preview = run_adopt(&store, &[scan.join("one")], git_url, None, true).unwrap();
    assert_eq!(preview.candidates.len(), 1);
    assert_eq!(library_skill_names(&store), vec!["kept".to_string(), "outside".to_string()]);
}
