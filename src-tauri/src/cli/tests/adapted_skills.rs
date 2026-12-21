//! Adapted skills (sm-69q.11): scenarios 1, 2, 4 and 5 of the epic's end-to-end
//! verification, through the CLI's own `skills install`, `skills update` and
//! `skills merge` code rather than the core functions the child issues tested.
//!
//! Each scenario runs as a probe in a child test process: the library root is
//! process-wide state, and the child's git is told, through `GIT_CONFIG_*` in
//! its environment only, to fetch a made-up https host from local
//! repositories. No network, and nothing outside a temp folder is touched.
//!
//! The automatic updater's round is `pub(crate)` in the library and cannot be
//! driven from here; scenario 4's unattended round is covered in
//! `core::baseline::overwrites` and `core::skill_update_merge` (never merges).
//! `skills update --all` is the CLI's unattended path and is tested here.
//!
//! sm-69q.26: `skills watch add --revision` takes an abbreviated or uppercase
//! commit id for the commit it names, and `watch list --check` agrees. An
//! abbreviation that several branch or tag heads start with is refused. One
//! an older version stored names a commit only when exactly one head starts
//! with it; otherwise the watch reads as moved.

use super::*;
use app_lib::core::baseline;
use app_lib::core::skill_update_merge::{self as merge, Take};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use tempfile::tempdir;

const PROBE_ENV: &str = "SKILLS_MANAGER_CLI_ADAPTED_PROBE";
const FAKE_HOST: &str = "https://adapted-cli-test.invalid/";

#[path = "../../../tests/cli_update_outcomes/mod.rs"]
pub(crate) mod update_outcomes;

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=t@t", "-c", "user.name=t", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `file://` wants forward slashes and, on Windows, a slash before the drive.
fn file_url(path: &Path) -> String {
    let raw = path.display().to_string().replace('\\', "/");
    if raw.starts_with('/') {
        format!("file://{raw}")
    } else {
        format!("file:///{raw}")
    }
}

/// Run `probe` (an ignored test in this module) in a child process.
fn run_probe(probe: &str) {
    let root = tempdir().unwrap();
    let upstreams = root.path().join("up");
    fs::create_dir_all(&upstreams).unwrap();
    let name = format!("{}::{probe}", module_path!().split_once("::").unwrap().1);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--ignored", "--nocapture", "--test-threads=1"])
        .env(PROBE_ENV, root.path())
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("url.{}/.insteadOf", file_url(&upstreams)))
        .env("GIT_CONFIG_VALUE_0", FAKE_HOST)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The probe's root, or `None` when the test runs outside its child process.
fn probe_root() -> Option<PathBuf> {
    std::env::var_os(PROBE_ENV).map(PathBuf::from)
}

/// A scratch library, opened the way the CLI opens one.
fn open_library(root: &Path) -> Arc<SkillStore> {
    central_repo::set_runtime_base_dir_override(Some(root.join("base")));
    central_repo::set_runtime_skills_dir_override(Some(root.join("skills")));
    app_state::initialize_cli_store().unwrap()
}

const SKILL_MD: &str = "---\nname: NAME\n---\nline one\nline two\nline three\nline four\nline five\n";

/// An upstream repository holding one skill at its root.
struct Upstream {
    dir: PathBuf,
    url: String,
}

impl Upstream {
    fn new(root: &Path, name: &str) -> Self {
        let dir = root.join("up").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), SKILL_MD.replace("NAME", name)).unwrap();
        fs::write(dir.join("notes.md"), "notes v1\n").unwrap();
        // Preserve the fixture's exact bytes in every checkout, including on Windows.
        fs::write(dir.join(".gitattributes"), "* -text\n").unwrap();
        git_in(&dir, &["init", "-q", "-b", "main"]);
        git_in(&dir, &["config", "uploadpack.allowFilter", "true"]);
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-qm", "init"]);
        Self {
            url: format!("{FAKE_HOST}{name}"),
            dir,
        }
    }

    /// Write files and commit. Returns the new revision.
    fn commit(&self, writes: &[(&str, &str)]) -> String {
        for (rel, body) in writes {
            fs::write(self.dir.join(rel), body).unwrap();
        }
        git_in(&self.dir, &["add", "-A"]);
        git_in(&self.dir, &["commit", "-qm", "upstream change"]);
        git_in(&self.dir, &["rev-parse", "HEAD"])
    }
}

/// `skills install <url> --git --name <name>`; returns the library copy.
fn install(store: &SkillStore, up: &Upstream, name: &str) -> PathBuf {
    let report = run_install(store, &up.url, Some(name), InstallKind::Git, SyncTarget::None).unwrap();
    PathBuf::from(report.central_path)
}

/// `skills update <name>` or `skills update --all`, as JSON rows keyed by name.
fn update(store: &SkillStore, name: Option<&str>) -> BTreeMap<String, Value> {
    run_update(store, name, name.is_none())
        .unwrap()
        .into_iter()
        .map(|r| (r.name.clone(), serde_json::to_value(&r).unwrap()))
        .collect()
}

fn status(store: &SkillStore, name: &str) -> Value {
    serde_json::to_value(skill_status(store, name).unwrap()).unwrap()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// Every file under `dir` with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            let rel = e.path().strip_prefix(dir).unwrap().display().to_string();
            (rel.replace('\\', "/"), fs::read(e.path()).unwrap())
        })
        .collect()
}

/// A report that applied with no question asked.
fn assert_applied_without_prompt(row: &Value) {
    assert_eq!(row["refreshed"], true, "{row}");
    assert!(row["error"].is_null(), "{row}");
    for held in ["held_back_removals", "held_back_overwrites", "merge_conflicts", "pinned"] {
        assert!(row.get(held).is_none(), "unexpected {held}: {row}");
    }
}

/// Nothing held, nothing changed: what an up-to-date skill reports.
fn assert_nothing_to_do(row: &Value) {
    assert_eq!(row["refreshed"], false, "{row}");
    assert!(row["error"].is_null(), "{row}");
    for held in ["held_back_removals", "held_back_overwrites", "merge_conflicts"] {
        assert!(row.get(held).is_none(), "unexpected {held}: {row}");
    }
}

fn changed_files(status: &Value) -> Vec<(String, String)> {
    status["local_changes"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap().to_string(), f["state"].as_str().unwrap().to_string()))
        .collect()
}

// ── scenarios 1 and 5 ──

#[test]
fn scenario_1_and_5_an_edit_and_a_local_file_survive_an_update_through_the_cli() {
    run_probe("scenario_1_and_5_probe");
}

#[test]
#[ignore = "run by scenario_1_and_5_an_edit_and_a_local_file_survive_an_update_through_the_cli"]
fn scenario_1_and_5_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    let up = Upstream::new(&root, "adapted");
    let dir = install(&store, &up, "adapted");

    // Scenario 1: the user edits one file, upstream changes another.
    let edited = format!("{}my local line\n", read(&dir.join("SKILL.md")));
    fs::write(dir.join("SKILL.md"), &edited).unwrap();
    // Scenario 5: a file only the library has.
    fs::create_dir_all(dir.join("local")).unwrap();
    fs::write(dir.join("local/mine.md"), "written by me\n").unwrap();
    let rev2 = up.commit(&[("notes.md", "notes v2\n")]);

    let rows = update(&store, Some("adapted"));
    assert_applied_without_prompt(&rows["adapted"]);
    assert_eq!(read(&dir.join("SKILL.md")), edited, "the edit survives");
    assert_eq!(read(&dir.join("notes.md")), "notes v2\n", "upstream's change lands");
    assert_eq!(read(&dir.join("local/mine.md")), "written by me\n", "the local file survives");

    let after = status(&store, "adapted");
    assert_eq!(after["baseline"]["revision"], rev2.as_str());
    assert_eq!(after["baseline"]["origin"], "merge");
    assert_eq!(
        changed_files(&after),
        vec![
            ("SKILL.md".to_string(), "modified".to_string()),
            ("local/mine.md".to_string(), "added".to_string()),
        ]
    );

    // F1: `update --all` (which never merges) has nothing to take while
    // upstream has not moved, so it neither holds nor writes anything.
    let id = after["id"].as_str().unwrap().to_string();
    let baseline_file = fs::read(fork_file(&root, "baseline", &id)).unwrap();
    let before = snapshot(&dir);
    let rows = update(&store, None);
    assert_nothing_to_do(&rows["adapted"]);
    assert_eq!(snapshot(&dir), before);
    assert_eq!(fs::read(fork_file(&root, "baseline", &id)).unwrap(), baseline_file);
    // And a second named update is a no-op too.
    assert_nothing_to_do(&update(&store, Some("adapted"))["adapted"]);
    assert_eq!(snapshot(&dir), before);
}

fn fork_file(root: &Path, concern: &str, id: &str) -> PathBuf {
    root.join("skills/.skills-manager")
        .join(format!("fork-{concern}.{id}.json"))
}

// ── scenario 2 ──

#[test]
fn scenario_2_a_clash_is_held_then_resolved_and_applied_through_the_cli() {
    run_probe("scenario_2_probe");
}

#[test]
#[ignore = "run by scenario_2_a_clash_is_held_then_resolved_and_applied_through_the_cli"]
fn scenario_2_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    let up = Upstream::new(&root, "clash");
    let dir = install(&store, &up, "clash");

    let mine = read(&dir.join("SKILL.md")).replace("line one\n", "line one, mine\n");
    fs::write(dir.join("SKILL.md"), &mine).unwrap();
    let theirs = SKILL_MD
        .replace("NAME", "clash")
        .replace("line one\n", "line one, theirs\n");
    let rev2 = up.commit(&[("SKILL.md", &theirs), ("notes.md", "notes v2\n")]);
    let before = snapshot(&dir);

    let row = &update(&store, Some("clash"))["clash"];
    assert_eq!(row["refreshed"], false, "{row}");
    assert!(row["error"].is_null(), "a hold is not an error: {row}");
    let conflicts = row["merge_conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{row}");
    assert_eq!(conflicts[0]["path"], "SKILL.md");
    assert_eq!(conflicts[0]["kind"], "text");
    assert_eq!(snapshot(&dir), before, "a held merge changes nothing");
    let leftovers: Vec<String> = fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.contains("staged"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // `skills merge resolve clash SKILL.md --file <hand merge>`, then apply.
    let skill = resolve_skill(&store, "clash").unwrap();
    let hand = mine.replace("line one, mine\n", "line one, theirs and mine\n");
    let hand_path = root.join("hand.md");
    fs::write(&hand_path, &hand).unwrap();
    let pending = serde_json::to_value(merge::resolve(&skill, "SKILL.md", Take::File, Some(&hand_path)).unwrap()).unwrap();
    assert_eq!(pending["unresolved"].as_array().unwrap().len(), 0, "{pending}");
    merge::require_pending(&skill).unwrap();
    let row = &update(&store, Some("clash"))["clash"]; // what `skills merge apply` runs
    assert_applied_without_prompt(row);
    assert_eq!(read(&dir.join("SKILL.md")), hand);
    assert_eq!(read(&dir.join("notes.md")), "notes v2\n");

    let after = status(&store, "clash");
    assert_eq!(after["baseline"]["revision"], rev2.as_str());
    assert_eq!(changed_files(&after), vec![("SKILL.md".to_string(), "modified".to_string())]);
    assert_eq!(serde_json::to_value(merge::status(&skill).unwrap()).unwrap()["pending"], false);
}

// ── scenario 4, and scenario 5 under `--all` ──

#[test]
fn scenario_4_update_all_moves_only_the_clean_skill() {
    run_probe("scenario_4_probe");
}

#[test]
#[ignore = "run by scenario_4_update_all_moves_only_the_clean_skill"]
fn scenario_4_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    store.set_setting("auto_update_apply", "on").unwrap();
    let edited_up = Upstream::new(&root, "edited");
    let clean_up = Upstream::new(&root, "clean");
    let local_up = Upstream::new(&root, "with-local-file");
    let edited = install(&store, &edited_up, "edited");
    let clean = install(&store, &clean_up, "clean");
    let local = install(&store, &local_up, "with-local-file");

    let edit = format!("{}edited locally\n", read(&edited.join("SKILL.md")));
    fs::write(edited.join("SKILL.md"), &edit).unwrap();
    fs::create_dir_all(local.join("local")).unwrap();
    fs::write(local.join("local/mine.md"), "written by me\n").unwrap();
    for up in [&edited_up, &clean_up, &local_up] {
        up.commit(&[("notes.md", "notes v2\n")]);
    }
    let edited_before = snapshot(&edited);
    let local_before = snapshot(&local);

    let rows = update(&store, None);
    assert_applied_without_prompt(&rows["clean"]);
    assert_eq!(read(&clean.join("notes.md")), "notes v2\n");

    // `--all` never merges: the edited skill is held, untouched.
    let held = &rows["edited"];
    assert_eq!(held["refreshed"], false, "{held}");
    assert_eq!(held["held_back_overwrites"], serde_json::json!(["library: SKILL.md"]));
    assert_eq!(held["held_back_reason"], "local_changes");
    assert_eq!(snapshot(&edited), edited_before);
    assert_ne!(
        status(&store, "edited")["baseline"]["revision"],
        status(&store, "clean")["baseline"]["revision"],
        "the held skill keeps its old baseline"
    );

    // A local-only file is a local change too: held under `--all`, kept.
    let held = &rows["with-local-file"];
    assert_eq!(held["refreshed"], false, "{held}");
    assert_eq!(held["held_back_removals"], serde_json::json!(["library: local/"]));
    assert_eq!(snapshot(&local), local_before);

    // A named update of each then merges with no prompt (scenarios 1 and 5).
    assert_applied_without_prompt(&update(&store, Some("edited"))["edited"]);
    assert_eq!(read(&edited.join("SKILL.md")), edit);
    assert_eq!(read(&edited.join("notes.md")), "notes v2\n");
    assert_applied_without_prompt(&update(&store, Some("with-local-file"))["with-local-file"]);
    assert_eq!(read(&local.join("local/mine.md")), "written by me\n");

    // F1: with upstream where it is, a later `--all` reports nothing held.
    let rows = update(&store, None);
    for name in ["edited", "clean", "with-local-file"] {
        assert_nothing_to_do(&rows[name]);
    }
    assert!(baseline::load(&resolve_skill(&store, "edited").unwrap().id).unwrap().is_some());
}

// ── sm-69q.26: watch add --revision with an abbreviated or uppercase id ──

fn watch(store: &SkillStore, command: WatchCommand) -> anyhow::Result<()> {
    run_watch(WatchArgs { command }, store, true)
}

fn watch_add(store: &SkillStore, up: &Upstream, subpath: Option<&str>, revision: &str) {
    let add = WatchCommand::Add {
        reference: "mine".to_string(),
        git_url: up.url.clone(),
        subpath: subpath.map(str::to_string),
        branch: None,
        revision: Some(revision.to_string()),
        note: None,
    };
    watch(store, add).unwrap();
}

/// `watch add mine <git_url> --revision <revision>`, failing with its message.
fn try_watch_add(store: &SkillStore, git_url: &str, revision: &str) -> Result<(), String> {
    let add = WatchCommand::Add {
        reference: "mine".to_string(),
        git_url: git_url.to_string(),
        subpath: None,
        branch: None,
        revision: Some(revision.to_string()),
        note: None,
    };
    watch(store, add).map_err(|err| err.to_string())
}

/// `watch list mine --check`.
fn check_watches(store: &SkillStore) {
    let list = WatchCommand::List {
        reference: Some("mine".to_string()),
        all: false,
        moved: false,
        check: true,
    };
    watch(store, list).unwrap();
}

/// `watch list mine --check`, then the watches as it stored them, by subpath.
fn checked_watches(store: &SkillStore, skill_id: &str) -> BTreeMap<String, (String, bool)> {
    check_watches(store);
    watched_upstreams::list(skill_id)
        .unwrap()
        .into_iter()
        .map(|w| {
            let seen = w.last_seen_revision.unwrap_or_default();
            (w.subpath.unwrap_or_default(), (seen, w.moved))
        })
        .collect()
}

fn remove_watches(store: &SkillStore, skill_id: &str) {
    for w in watched_upstreams::list(skill_id).unwrap() {
        let remove = WatchCommand::Remove {
            reference: "mine".to_string(),
            id: w.id,
        };
        watch(store, remove).unwrap();
    }
}

/// An upstream whose folder `lib` holds one file, as of its head.
fn upstream_with_lib(root: &Path) -> (Upstream, String) {
    let theirs = Upstream::new(root, "theirs");
    fs::create_dir_all(theirs.dir.join("lib")).unwrap();
    let head = theirs.commit(&[("lib/part.md", "a part\n")]);
    (theirs, head)
}

#[test]
fn watch_add_takes_an_abbreviated_or_uppercase_revision_for_its_commit() {
    run_probe("watch_revision_probe");
}

#[test]
#[ignore = "run by watch_add_takes_an_abbreviated_or_uppercase_revision_for_its_commit in a child process"]
fn watch_revision_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    install(&store, &Upstream::new(&root, "mine"), "mine");
    let skill_id = resolve_skill(&store, "mine").unwrap().id;
    let (theirs, head) = upstream_with_lib(&root);
    let unmoved = |subpath: &str| (subpath.to_string(), (head.clone(), false));

    // The owner's report: a 7-character id of the head read as moved.
    watch_add(&store, &theirs, None, &head[..7]);
    watch_add(&store, &theirs, Some("lib"), &head[..7]);
    assert_eq!(
        checked_watches(&store, &skill_id),
        BTreeMap::from([unmoved(""), unmoved("lib")])
    );

    remove_watches(&store, &skill_id);
    watch_add(&store, &theirs, None, &head.to_uppercase());
    watch_add(&store, &theirs, Some("lib"), &head.to_uppercase());
    assert_eq!(
        checked_watches(&store, &skill_id),
        BTreeMap::from([unmoved(""), unmoved("lib")])
    );

    // Still a real comparison: a commit outside `lib` moves only the
    // repository, one inside it moves both.
    theirs.commit(&[("notes.md", "notes v2\n")]);
    let moved = checked_watches(&store, &skill_id);
    assert_eq!((moved[""].1, moved["lib"].1), (true, false), "{moved:?}");
    theirs.commit(&[("lib/part.md", "a changed part\n")]);
    let moved = checked_watches(&store, &skill_id);
    assert_eq!((moved[""].1, moved["lib"].1), (true, true), "{moved:?}");
}

#[test]
fn watch_add_refuses_an_abbreviated_revision_it_cannot_expand() {
    run_probe("unexpandable_revision_probe");
}

#[test]
#[ignore = "run by watch_add_refuses_an_abbreviated_revision_it_cannot_expand in a child process"]
fn unexpandable_revision_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    install(&store, &Upstream::new(&root, "mine"), "mine");
    let skill_id = resolve_skill(&store, "mine").unwrap().id;
    let (theirs, head) = upstream_with_lib(&root);
    let first = git_in(&theirs.dir, &["rev-list", "--max-parents=0", "HEAD"]);
    let add = |git_url: &str, revision: &str| try_watch_add(&store, git_url, revision);

    // An older commit no branch or tag points at is named only in full.
    let err = add(&theirs.url, &first[..7]).unwrap_err();
    assert!(err.contains("Pass the full commit id"), "{err}");
    let unreachable = "https://127.0.0.1:1/owner/repo.git";
    let err = add(unreachable, &head[..7]).unwrap_err();
    assert!(err.contains("Pass the full commit id to add it without a lookup"), "{err}");
    assert!(watched_upstreams::list(&skill_id).unwrap().is_empty());

    // A full id needs no lookup, as before, and is kept in lowercase.
    add(unreachable, &head.to_uppercase()).unwrap();
    let stored = watched_upstreams::list(&skill_id).unwrap();
    assert_eq!(stored[0].last_seen_revision.as_deref(), Some(head.as_str()));
}

/// One of two commits whose ids share their first seven characters,
/// `TWINS_SHARE`, and differ in the eighth: the text of its `lib/part.md`, and
/// its message. Both hold `same/part.md` with the same text. The messages
/// were found by trying numbers until the ids `write_twin` gives collided.
struct Twin {
    lib: &'static str,
    message: &'static str,
}

const TWINS: [Twin; 2] = [
    Twin {
        lib: "a part\n",
        message: "twin a 134948",
    },
    Twin {
        lib: "a changed part\n",
        message: "twin b 5249",
    },
];
const TWINS_SHARE: &str = "77b9daa";

/// `git_in` with `input` on standard input.
fn git_with_input(dir: &Path, args: &[&str], input: &str) -> String {
    use std::io::Write;
    use std::process::Stdio;
    let mut git = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git must be runnable");
    git.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = git.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Writes `twin` into `up` as a commit with no parent and a fixed author and
/// date, object by object, so its id is the same on every machine. Returns
/// the id.
fn write_twin(up: &Upstream, twin: &Twin) -> String {
    let blob = |text: &str| git_with_input(&up.dir, &["hash-object", "-w", "--stdin"], text);
    let tree = |entries: String| git_with_input(&up.dir, &["mktree"], &entries);
    let lib = tree(format!("100644 blob {}\tpart.md\n", blob(twin.lib)));
    let same = tree(format!("100644 blob {}\tpart.md\n", blob("same\n")));
    let root = tree(format!("040000 tree {lib}\tlib\n040000 tree {same}\tsame\n"));
    let commit = format!(
        "tree {root}\nauthor t <t@t> 0 +0000\ncommitter t <t@t> 0 +0000\n\n{}\n",
        twin.message
    );
    git_with_input(&up.dir, &["hash-object", "-t", "commit", "-w", "--stdin"], &commit)
}

fn write_twins(up: &Upstream) -> [String; 2] {
    let twins = [write_twin(up, &TWINS[0]), write_twin(up, &TWINS[1])];
    assert!(twins.iter().all(|twin| twin.starts_with(TWINS_SHARE)), "{twins:?}");
    twins
}

/// An upstream whose `main` is at the second twin, with the first tagged
/// `looked-at`. Returns it and the twins.
fn upstream_at_second_twin(root: &Path) -> (Upstream, [String; 2]) {
    let theirs = Upstream::new(root, "theirs");
    let twins = write_twins(&theirs);
    git_in(&theirs.dir, &["tag", "looked-at", &twins[0]]);
    git_in(&theirs.dir, &["update-ref", "refs/heads/main", &twins[1]]);
    (theirs, twins)
}

/// Writes the skill's watch file as a version before `add` expanded
/// revisions could leave it: one watch of `url` per `(id, subpath,
/// revision)`, the revision stored as given.
fn write_old_watch_file(
    root: &Path,
    skill_id: &str,
    url: &str,
    watches: &[(&str, Option<&str>, &str)],
) {
    let upstreams: Vec<Value> = watches
        .iter()
        .map(|(id, subpath, revision)| {
            serde_json::json!({
                "id": id,
                "git_url": url,
                "subpath": subpath,
                "last_seen_revision": revision,
                "added_at": 1,
            })
        })
        .collect();
    let file = serde_json::json!({ "version": 1, "upstreams": upstreams });
    fs::write(fork_file(root, "watch", skill_id), file.to_string()).unwrap();
}

/// `watch list mine --check`, then whether each watch moved, by id. Every
/// watch must have been checked.
fn moved_by_id(store: &SkillStore, skill_id: &str) -> BTreeMap<String, bool> {
    check_watches(store);
    watched_upstreams::list(skill_id)
        .unwrap()
        .into_iter()
        .map(|w| {
            assert_eq!(w.check_error, None, "{}", w.id);
            (w.id, w.moved)
        })
        .collect()
}

#[test]
fn watch_add_refuses_an_abbreviated_revision_two_heads_start_with() {
    run_probe("ambiguous_revision_probe");
}

#[test]
#[ignore = "run by watch_add_refuses_an_abbreviated_revision_two_heads_start_with in a child process"]
fn ambiguous_revision_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    install(&store, &Upstream::new(&root, "mine"), "mine");
    let skill_id = resolve_skill(&store, "mine").unwrap().id;
    let theirs = Upstream::new(&root, "theirs");
    let twins = write_twins(&theirs);
    git_in(&theirs.dir, &["branch", "twin-a", &twins[0]]);
    git_in(&theirs.dir, &["branch", "twin-b", &twins[1]]);

    let err = try_watch_add(&store, &theirs.url, TWINS_SHARE).unwrap_err();
    assert!(err.contains(&format!("The commit id {TWINS_SHARE} is ambiguous")), "{err}");
    assert!(err.contains("2 commits start with it"), "{err}");
    assert!(watched_upstreams::list(&skill_id).unwrap().is_empty());

    // One more character tells them apart.
    let longer = &twins[1][..TWINS_SHARE.len() + 1];
    try_watch_add(&store, &theirs.url, longer).unwrap();
    let stored = watched_upstreams::list(&skill_id).unwrap();
    assert_eq!(stored[0].last_seen_revision.as_deref(), Some(twins[1].as_str()));
}

#[test]
fn a_stored_abbreviated_or_uppercase_revision_compares_as_its_commit() {
    run_probe("stored_revision_probe");
}

/// Watch files written before `add` expanded revisions may hold one as
/// given; the check compares it with the head as the commit it names.
#[test]
#[ignore = "run by a_stored_abbreviated_or_uppercase_revision_compares_as_its_commit in a child process"]
fn stored_revision_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    install(&store, &Upstream::new(&root, "mine"), "mine");
    let skill_id = resolve_skill(&store, "mine").unwrap().id;
    let (theirs, head) = upstream_with_lib(&root);
    let upper = head.to_uppercase();
    let watches = [("short", None, &head[..7]), ("upper", Some("lib"), upper.as_str())];
    write_old_watch_file(&root, &skill_id, &theirs.url, &watches);

    let checked = checked_watches(&store, &skill_id);
    assert_eq!((checked[""].1, checked["lib"].1), (false, false), "{checked:?}");
}

/// Wave 6 review: a stored abbreviation that the head and another branch or
/// tag head both start with names neither for sure, so the watch reads as
/// moved instead of taking it for the head. One only the head starts with
/// still reads as unmoved.
#[test]
fn a_stored_abbreviation_two_heads_start_with_reads_as_moved() {
    run_probe("ambiguous_stored_revision_probe");
}

#[test]
#[ignore = "run by a_stored_abbreviation_two_heads_start_with_reads_as_moved in a child process"]
fn ambiguous_stored_revision_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    install(&store, &Upstream::new(&root, "mine"), "mine");
    let skill_id = resolve_skill(&store, "mine").unwrap().id;
    let (theirs, [_, head]) = upstream_at_second_twin(&root);
    let only_the_head = &head[..TWINS_SHARE.len() + 1];
    let watches = [("shared", None, TWINS_SHARE), ("unique", None, only_the_head)];
    write_old_watch_file(&root, &skill_id, &theirs.url, &watches);

    let expected = BTreeMap::from([("shared".to_string(), true), ("unique".to_string(), false)]);
    assert_eq!(moved_by_id(&store, &skill_id), expected);
}

/// A stored abbreviation never stands in for the head's commit on a subpath
/// either: shared with another head, it reads as moved. One that names an
/// older commit alone gets that commit's subpath compared with the head's,
/// as a full id does: `lib` changed between the twins, `same` did not.
#[test]
fn a_stored_abbreviation_compares_the_subpath_of_the_commit_it_names() {
    run_probe("stored_revision_subpath_probe");
}

#[test]
#[ignore = "run by a_stored_abbreviation_compares_the_subpath_of_the_commit_it_names in a child process"]
fn stored_revision_subpath_probe() {
    let Some(root) = probe_root() else { return };
    let store = open_library(&root);
    install(&store, &Upstream::new(&root, "mine"), "mine");
    let skill_id = resolve_skill(&store, "mine").unwrap().id;
    let (theirs, [looked_at, _]) = upstream_at_second_twin(&root);
    let only_the_older = &looked_at[..TWINS_SHARE.len() + 1];
    let watches = [
        ("shared-lib", Some("lib"), TWINS_SHARE),
        ("changed-lib", Some("lib"), only_the_older),
        ("unchanged-same", Some("same"), only_the_older),
    ];
    write_old_watch_file(&root, &skill_id, &theirs.url, &watches);

    let expected = BTreeMap::from([
        ("changed-lib".to_string(), true),
        ("shared-lib".to_string(), true),
        ("unchanged-same".to_string(), false),
    ]);
    assert_eq!(moved_by_id(&store, &skill_id), expected);
}
