//! sm-1pg.3 (upstream 24f74cd): `skills install` takes exactly one skill,
//! from a folder, an archive or a repository, and a dry run of `skills
//! remove` or `skills adopt --git-url` fails where the real run fails.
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

/// Makes `link` a link to the folder `target`: a symbolic link, or a
/// junction where Windows refuses one. False when the system refuses both.
fn link_folder(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(target, link).is_ok();
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(target, link).is_ok()
        || Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|out| out.status.success());
    made
}

/// The scan follows directory links, so a link to a skill elsewhere on
/// disk (a symbolic link, or a junction on Windows) must not count as one
/// of the source's skills.
#[test]
fn a_linked_skill_outside_the_source_is_not_a_candidate() {
    let outside = tempdir().unwrap();
    write_skill(&outside.path().join("elsewhere"), "elsewhere");
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write_skill(&root.join("skills/inside"), "inside");
    if !link_folder(&outside.path().join("elsewhere"), &root.join("skills/linked")) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }

    assert_eq!(
        single_skill_dir(root, &root.join("skills")).unwrap(),
        root.join("skills/inside")
    );
}

/// Nor is a linked folder outside the source walked: its folders, the
/// skills deep inside it included, are neither entered nor returned
/// (sm-1pg.3 A9).
#[test]
fn the_walk_never_enters_a_folder_linked_from_outside_the_source() {
    let outside = tempdir().unwrap();
    write_skill(&outside.path().join("deep/nested/external"), "external");
    fs::create_dir_all(outside.path().join("deep/other/more")).unwrap();
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write_skill(&root.join("skills/inside"), "inside");
    if !link_folder(outside.path(), &root.join("skills/linked")) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }

    let mut visited = std::collections::HashSet::new();
    let mut found = Vec::new();
    installer::collect_source_skill_dirs(root, root, &mut visited, &mut found);

    let outside_on_disk = fs::canonicalize(outside.path()).unwrap();
    let entered_outside: Vec<_> =
        visited.iter().filter(|dir| dir.starts_with(&outside_on_disk)).collect();
    assert!(entered_outside.is_empty(), "the walk entered {entered_outside:?}");
    assert!(visited.len() >= 2, "the walk did not run: {visited:?}");
    assert_eq!(found, vec![root.join("skills/inside")]);
    assert_eq!(single_skill_dir(root, root).unwrap(), root.join("skills/inside"));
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

/// A zip archive at `path` holding `files`, each a path and its text.
fn write_archive(path: &Path, files: &[(&str, &str)]) {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    for (name, body) in files {
        zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn an_archive_installs_exactly_one_skill() {
    run_probe("archive_probe");
}

/// Through `skills install --local <archive>`: an archive with no skill (a
/// name given or not) or with several is refused with the folder's codes
/// and candidates, installing nothing; one holding a single nested skill
/// installs that skill, recorded as from the archive. No staging folder is
/// left either way (sm-1pg.3 A8).
#[test]
#[ignore = "run by an_archive_installs_exactly_one_skill in a child process"]
fn archive_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    let before = library_entries();
    let sources = root.join("sources");
    fs::create_dir_all(&sources).unwrap();
    let staging_left = || fs::read_dir(std::env::temp_dir()).unwrap().count();
    let install_archive = |archive: &Path, name: Option<&str>| {
        let reference = archive.to_string_lossy();
        run_install(&store, &reference, name, InstallKind::Local, SyncTarget::None)
    };

    let empty = sources.join("empty.zip");
    write_archive(&empty, &[("docs/readme.md", "no skill here\n")]);
    for name in [None, Some("named")] {
        let err = install_archive(&empty, name).unwrap_err();
        assert_eq!(error_envelope(&err)["code"], "SKILL_NOT_FOUND");
    }

    let several = sources.join("several.SKILL");
    write_archive(
        &several,
        &[
            ("pack/alpha/SKILL.md", "---\nname: alpha\n---\n"),
            ("pack/beta/SKILL.md", "---\nname: beta-name\n---\n"),
        ],
    );
    let err = install_archive(&several, Some("named")).unwrap_err();
    let envelope = error_envelope(&err);
    assert_eq!(envelope["code"], "MULTIPLE_SKILLS_FOUND");
    let candidates = envelope["details"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["path"], "pack/alpha");
    assert_eq!(candidates[1]["path"], "pack/beta");
    assert_eq!(candidates[1]["name"], "beta-name");

    assert!(library_skill_names(&store).is_empty(), "a refused archive wrote a skill");
    assert_eq!(library_entries(), before, "a refused archive copied a folder in");
    assert_eq!(staging_left(), 0, "a refused archive left its staging folder");

    let nested = sources.join("nested.zip");
    write_archive(
        &nested,
        &[
            ("wrapper/skills/only/SKILL.md", "---\nname: only\n---\n"),
            ("wrapper/skills/only/notes.md", "kept\n"),
            ("wrapper/README.md", "not part of the skill\n"),
        ],
    );
    let report = install_archive(&nested, None).unwrap();
    assert_eq!(report.name, "only");
    let installed = store.get_skill_by_id(&report.skill_id).unwrap().unwrap();
    assert_eq!(installed.source_ref.as_deref().map(PathBuf::from), Some(nested.clone()));
    let central = Path::new(&installed.central_path);
    assert!(central.join("SKILL.md").is_file() && central.join("notes.md").is_file());
    assert!(!central.join("README.md").exists());
    assert_eq!(staging_left(), 0, "an installed archive left its staging folder");
}

#[test]
fn a_check_and_an_update_read_the_skill_an_archive_installed() {
    run_probe("archive_source_probe");
}

/// `skills check` and `skills update` of a skill installed from an archive
/// read the skill the install chose: in an archive whose extension is in
/// capitals, and one nested deeper than any fixed search depth. An archive
/// unchanged is up to date, and an edit of the skill inside it is what the
/// update brings in, without the folders wrapping it (sm-1pg.3 A8).
#[test]
#[ignore = "run by a_check_and_an_update_read_the_skill_an_archive_installed in a child process"]
fn archive_source_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    let sources = root.join("sources");
    fs::create_dir_all(&sources).unwrap();
    let install_archive = |archive: &Path| {
        let reference = archive.to_string_lossy();
        run_install(&store, &reference, None, InstallKind::Local, SyncTarget::None).unwrap()
    };
    let check = |skill_id: &str| run_check(&store, Some(skill_id), false, false).unwrap().remove(0);
    let update = |skill_id: &str| run_update(&store, Some(skill_id), false).unwrap().remove(0);

    let capitals = sources.join("capitals.SKILL");
    write_archive(
        &capitals,
        &[("capitals/SKILL.md", "---\nname: capitals\n---\n"), ("capitals/notes.md", "kept\n")],
    );
    let installed = install_archive(&capitals);
    let before = store.get_skill_by_id(&installed.skill_id).unwrap().unwrap();
    let checked = check(&installed.skill_id);
    assert_eq!(checked.update_status, "up_to_date", "{:?}", checked.last_check_error);
    assert_eq!(checked.last_check_error, None);
    let updated = update(&installed.skill_id);
    assert_eq!(updated.error, None);
    assert!(!updated.refreshed, "an unchanged archive was brought in again");
    let after = store.get_skill_by_id(&installed.skill_id).unwrap().unwrap();
    assert_eq!((after.name, after.content_hash), (before.name, before.content_hash));

    let deep = sources.join("deep.zip");
    let skill_md = "a/b/c/d/e/f/SKILL.md";
    let deep_files = |skill_text: &'static str| {
        [(skill_md, skill_text), ("a/b/c/d/e/f/body.md", "body\n"), ("a/README.md", "wrapper\n")]
    };
    write_archive(&deep, &deep_files("---\nname: deep\n---\n"));
    let installed = install_archive(&deep);
    assert_eq!(installed.name, "deep");
    let checked = check(&installed.skill_id);
    assert_eq!(checked.update_status, "up_to_date", "{:?}", checked.last_check_error);

    write_archive(&deep, &deep_files("---\nname: deep\n---\nedited\n"));
    assert_eq!(check(&installed.skill_id).update_status, "update_available");
    let updated = update(&installed.skill_id);
    assert_eq!(updated.error, None);
    assert!(updated.refreshed, "the edit of the skill was not brought in");
    let row = store.get_skill_by_id(&installed.skill_id).unwrap().unwrap();
    assert_eq!(row.name, "deep");
    let central = Path::new(&row.central_path);
    assert_eq!(fs::read_to_string(central.join("SKILL.md")).unwrap(), "---\nname: deep\n---\nedited\n");
    assert!(central.join("body.md").is_file());
    assert!(!central.join("README.md").exists() && !central.join("b").exists());
    assert_eq!(check(&installed.skill_id).update_status, "up_to_date");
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
