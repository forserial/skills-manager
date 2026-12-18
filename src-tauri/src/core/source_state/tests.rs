//! Source states (sm-2eo.4): what records `source_gone` and
//! `source_unreachable`, what each keeps, and what ends them.
//!
//! Updates refuse `file://` URLs, so the scenario that needs a real upstream
//! runs in a child test process whose git is told, through `GIT_CONFIG_*` in
//! the child's environment only, to fetch a made-up https host from a local
//! repository (as in `core::pinning`). Unreachable repositories are simulated
//! in process: a closed local port, and a local HTTP server that answers 403
//! or 404. Nothing leaves the machine and no credential is asked for.

use super::*;
use crate::commands::skills as cmd;
use crate::core::repo_lock::RepoLock;
use crate::core::skill_update_merge::{pending, MergeMode};
use crate::core::fork_files::{self, ForkConcern};
use crate::core::skill_store::{ScenarioRecord, SkillTargetRecord};
use crate::core::{
    baseline, central_repo, git_fetcher, installer, pinning, skill_auto_updater, sync_metadata,
};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::MutexGuard;
use tempfile::{tempdir, TempDir};

const REVISION: &str = "1111111111111111111111111111111111111111";

struct TestRepo {
    _lock: MutexGuard<'static, ()>,
    _tmp: TempDir,
    store: SkillStore,
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        central_repo::set_test_config_path_override(None);
        central_repo::set_test_home_dir_override(None);
        central_repo::set_test_base_dir_override(None);
    }
}

fn test_repo() -> TestRepo {
    let lock = central_repo::test_base_dir_lock();
    let tmp = tempdir().unwrap();
    let base = tmp.path().join("repo");
    central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
    central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
    central_repo::set_test_base_dir_override(Some(base.clone()));
    fs::create_dir_all(central_repo::skills_dir()).unwrap();
    let store = SkillStore::new(&base.join("test.db")).unwrap();
    TestRepo {
        _lock: lock,
        _tmp: tmp,
        store,
    }
}

fn write(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn stored(store: &SkillStore, id: &str) -> SkillRecord {
    store.get_skill_by_id(id).unwrap().unwrap()
}

/// Every file under `dir` with its bytes.
fn files_of(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = walkdir::WalkDir::new(dir)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let rel = entry.path().strip_prefix(dir).unwrap();
            (rel.display().to_string(), fs::read(entry.path()).unwrap())
        })
        .collect();
    files.sort();
    files
}

/// What a source state must keep: the library copy, the source binding and
/// the baseline.
#[derive(Debug, PartialEq)]
struct Kept {
    files: Vec<(String, Vec<u8>)>,
    binding: [Option<String>; 5],
    baseline: Option<baseline::Baseline>,
}

impl Kept {
    fn of(store: &SkillStore, id: &str) -> Self {
        let skill = stored(store, id);
        Self {
            files: files_of(Path::new(&skill.central_path)),
            binding: [
                skill.source_ref,
                skill.source_ref_resolved,
                skill.source_subpath,
                skill.source_branch,
                skill.source_revision,
            ],
            baseline: baseline::load(id).unwrap(),
        }
    }
}

/// A git skill from `skills/a` of `url`, with a local edit and a baseline,
/// as an install and some use leave it.
fn installed_from(store: &SkillStore, id: &str, url: &str) {
    let dir = central_repo::skills_dir().join(id);
    write(&dir, "SKILL.md", &format!("---\nname: {id}\n---\nv1\n"));
    baseline::record(id, REVISION, baseline::Origin::Install, &dir).unwrap();
    write(&dir, "notes.md", "my local edit\n");
    store
        .insert_skill(&SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: "git".to_string(),
            source_ref: Some(url.to_string()),
            source_ref_resolved: Some(url.to_string()),
            source_subpath: Some("skills/a".to_string()),
            source_branch: None,
            source_revision: Some(REVISION.to_string()),
            remote_revision: Some(REVISION.to_string()),
            central_path: dir.display().to_string(),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "up_to_date".to_string(),
            last_checked_at: Some(1),
            last_check_error: None,
        })
        .unwrap();
}

/// A repository on a local port nothing listens on, so the connection is
/// refused. Port 1 is outside the ephemeral range: no other test's server can
/// take it, as one could a port bound and released (sm-7rw). Each call names
/// another repository.
fn closed_port_url() -> String {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    format!("http://127.0.0.1:1/unreachable-{call}/skills.git")
}

/// A local host that answers every request with `status`: a refused
/// credential (403), or a repository hidden from this account (404).
fn host_answering(status: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/owner/skills.git", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut request = [0u8; 8192];
            let _ = stream.read(&mut request);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    url
}

// ── which failures are unreachable ──

#[test]
fn contact_failures_are_unreachable_and_other_failures_are_errors() {
    for message in [
        // Network.
        "fatal: unable to access 'https://github.com/o/r.git/': Could not resolve host: github.com",
        "failed to resolve address for github.com: No such host is known. ; class=Net (12)",
        "failed to connect to 127.0.0.1: No connection could be made because the target machine actively refused it. ; class=Os (2)",
        "failed to send request: The operation timed out ; class=Os (2)",
        // `git_fetcher`'s limit on a network clone.
        "Git clone timed out after 120s — check your network connection",
        // Credentials.
        "remote: Invalid username or password.\nfatal: Authentication failed for 'https://github.com/o/r.git/'",
        "remote authentication required but no callback set; class=Http (34)",
        "too many redirects or authentication replays; class=Http (34)",
        "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.",
        "fatal: unable to access 'https://github.com/o/r.git/': The requested URL returned error: 403",
        "request failed with status code: 403; class=Http (34)",
        // The host does not say whether the repository exists.
        "remote: Repository not found.\nfatal: repository 'https://github.com/o/r.git/' not found",
        "unexpected http status code: 404; class=Http (34)",
        "request failed with status code: 401; class=Http (34)",
    ] {
        assert!(is_unreachable(message), "{message}");
        assert_eq!(status_for_contact_failure(message), SOURCE_UNREACHABLE);
    }
    for message in [
        "Unable to resolve remote revision for https://example.test/o/r.git",
        "fatal: Remote branch dev not found in upstream origin",
        "failed to create directory 'C:\\cache\\x': Access is denied. (os error 5)",
        "failed to create directory '/cache/x': Permission denied (os error 13)",
        "Path 'skills/a' does not exist in the repository",
        "unsupported URL protocol; class=Net (12)",
        // Copying `git_fetcher`'s local cache is a disk matter.
        "Local clone from cache timed out after 120s",
    ] {
        assert!(!is_unreachable(message), "{message}");
        assert_eq!(status_for_contact_failure(message), "error");
    }
}

// ── source_unreachable ──

/// A network failure, a refused credential and a host's "not found" each
/// record `source_unreachable`, never `source_gone`, and keep everything.
#[test]
fn a_repository_that_does_not_answer_is_unreachable_and_never_gone() {
    let repo = test_repo();
    for (id, url) in [
        ("offline", closed_port_url()),
        ("refused", host_answering("403 Forbidden")),
        ("hidden", host_answering("404 Not Found")),
    ] {
        installed_from(&repo.store, id, &url);
        let before = Kept::of(&repo.store, id);

        let result = cmd::update_git_skill_internal(&repo.store, id, None, None, None)
            .unwrap_or_else(|err| panic!("{id}: {}", err.message));

        assert_eq!(result.skill.update_status, SOURCE_UNREACHABLE, "{id}");
        assert!(!result.content_changed);
        assert!(result.pending_removals.is_empty() && result.pending_overwrites.is_empty());
        let error = result.skill.last_check_error.clone().unwrap_or_default();
        assert!(is_unreachable(&error), "{id}: {error}");
        assert_eq!(Kept::of(&repo.store, id), before, "{id}");
    }
}

/// A check that cannot reach the repository records the same state, and a
/// later check, even a forced one, does not end it.
#[test]
fn a_check_records_an_unreachable_repository_and_checks_never_end_it() {
    let repo = test_repo();
    installed_from(&repo.store, "hidden", &host_answering("404 Not Found"));

    let err = cmd::check_skill_update_internal(&repo.store, "hidden", true, None).unwrap_err();
    let skill = stored(&repo.store, "hidden");
    assert_eq!(skill.update_status, SOURCE_UNREACHABLE);
    assert_eq!(skill.last_check_error.as_deref(), Some(err.message.as_str()));

    let dto = cmd::check_skill_update_internal(&repo.store, "hidden", true, None).unwrap();
    assert_eq!(dto.update_status, SOURCE_UNREACHABLE);
    assert_eq!(stored(&repo.store, "hidden").last_checked_at, skill.last_checked_at);
}

// ── both states ──

#[test]
fn automatic_rounds_and_checks_pass_over_both_states() {
    let repo = test_repo();
    let url = closed_port_url();
    for (id, state) in [("gone", SOURCE_GONE), ("unreachable", SOURCE_UNREACHABLE)] {
        installed_from(&repo.store, id, &url);
        repo.store
            .update_skill_check_state(id, Some(REVISION), state, None)
            .unwrap();
    }
    let checked_at = |id| stored(&repo.store, id).last_checked_at;
    let before = [checked_at("gone"), checked_at("unreachable")];

    repo.store.set_setting("auto_update_apply", "on").unwrap();
    let round = skill_auto_updater::run_round_blocking(&repo.store).unwrap();
    assert_eq!(round.updated, 0);
    for id in ["gone", "unreachable"] {
        assert!(cmd::prefetch_skill_remote(&repo.store, id, true, None).is_none());
        cmd::check_skill_update_internal(&repo.store, id, true, None).unwrap();
    }

    assert_eq!(stored(&repo.store, "gone").update_status, SOURCE_GONE);
    assert_eq!(stored(&repo.store, "unreachable").update_status, SOURCE_UNREACHABLE);
    assert_eq!([checked_at("gone"), checked_at("unreachable")], before);
}

/// Owner's decision, detail 2: a pin does not hide that the source is gone,
/// and the source state does not hide the pin.
#[test]
fn a_pinned_skill_whose_source_is_gone_shows_both_states() {
    let repo = test_repo();
    installed_from(&repo.store, "held", &closed_port_url());
    repo.store
        .update_skill_check_state("held", Some(REVISION), SOURCE_GONE, None)
        .unwrap();
    pinning::pin(&repo.store, "held", Some("reviewed")).unwrap();

    let dto = cmd::check_skill_update_internal(&repo.store, "held", true, None).unwrap();
    assert_eq!(dto.update_status, SOURCE_GONE);
    assert!(dto.pin.as_ref().is_some_and(|pin| pin.pinned));

    let err = cmd::update_git_skill_internal(&repo.store, "held", None, None, None).unwrap_err();
    assert!(err.message.contains("unpin"), "{}", err.message);
    assert_eq!(stored(&repo.store, "held").update_status, SOURCE_GONE);
}

fn watch(git_url: &str, subpath: Option<&str>, branch: Option<&str>) -> watched_upstreams::NewWatch {
    watched_upstreams::NewWatch {
        git_url: git_url.to_string(),
        subpath: subpath.map(str::to_string),
        branch: branch.map(str::to_string),
        revision: Some(REVISION.to_string()),
        ..Default::default()
    }
}

/// Owner's decision, detail 4.
#[test]
fn a_gone_skill_suggests_its_watched_upstreams_but_not_the_location_that_is_gone() {
    let repo = test_repo();
    let url = closed_port_url();
    installed_from(&repo.store, "a", &url);
    watched_upstreams::add(&repo.store, "a", watch(&url, Some("skills/a"), None), None).unwrap();
    let fork = watched_upstreams::add(
        &repo.store,
        "a",
        watch("https://example.test/fork.git", Some("skills/a"), None),
        None,
    )
    .unwrap();
    assert!(switch_suggestions(&stored(&repo.store, "a")).is_empty());

    repo.store
        .update_skill_check_state("a", Some(REVISION), SOURCE_GONE, None)
        .unwrap();

    assert_eq!(
        switch_suggestions(&stored(&repo.store, "a")),
        vec![SourceSuggestion {
            git_url: fork.git_url,
            subpath: Some("skills/a".to_string()),
            branch: None,
        }]
    );
}

/// Review #5: the gone location is recognised however its URL and path are
/// spelled, another branch of it is a real alternative, and a watch that
/// `set-source` would refuse is never offered.
#[test]
fn suggestions_compare_locations_as_set_source_would_use_them() {
    let repo = test_repo();
    let url = closed_port_url();
    let local_fork = repo._tmp.path().join("fork");
    fs::create_dir_all(&local_fork).unwrap();
    let bare_url = format!("{}/", url.trim_end_matches(".git"));
    let cases: [(&str, watched_upstreams::NewWatch, bool); 5] = [
        ("spelled", watch(&bare_url, Some("/skills/a/"), None), false),
        ("windows", watch(&url, Some("skills/a"), None), false),
        ("branch", watch(&url, Some("skills/a"), Some("dev")), true),
        ("file-url", watch(&file_url(&local_fork), Some("skills/a"), None), false),
        ("local-path", watch(local_fork.to_str().unwrap(), Some("skills/a"), None), false),
    ];
    for (id, watch, offered) in cases {
        installed_from(&repo.store, id, &url);
        if id == "windows" {
            repo.store
                .update_skill_source_metadata(id, Some(&url), Some("skills\\a"), None, Some(REVISION))
                .unwrap();
        }
        watched_upstreams::add(&repo.store, id, watch, None).unwrap();
        repo.store
            .update_skill_check_state(id, Some(REVISION), SOURCE_GONE, None)
            .unwrap();

        let suggestions = switch_suggestions(&stored(&repo.store, id));

        assert_eq!(suggestions.len(), usize::from(offered), "{id}: {suggestions:?}");
    }
    let branch = switch_suggestions(&stored(&repo.store, "branch"));
    assert_eq!(branch[0].branch.as_deref(), Some("dev"));
}

// ── keeping the copy as a local skill ──

/// Review #6: the owner's way out keeps the skill where it is, with its id,
/// files, deployments, presets, tags, notes and watches, and forgets what
/// belonged to the source: its binding, revisions, status, held merge,
/// baseline and pin.
#[test]
fn keeping_a_gone_skill_as_local_keeps_it_in_place_and_forgets_its_source() {
    let repo = test_repo();
    installed_from(&repo.store, "a", &closed_port_url());
    repo.store
        .update_skill_check_state("a", Some(REVISION), SOURCE_GONE, None)
        .unwrap();
    pinning::pin(&repo.store, "a", Some("reviewed")).unwrap();
    watched_upstreams::add(&repo.store, "a", watch("https://example.test/fork.git", None, None), None)
        .unwrap();
    repo.store.set_tags_for_skill("a", &["mine".to_string()]).unwrap();
    fork_files::write(ForkConcern::Notes, "a", &serde_json::json!({ "text": "why I keep it" })).unwrap();
    let central = PathBuf::from(stored(&repo.store, "a").central_path);
    repo.store
        .insert_target(&SkillTargetRecord {
            id: "t1".to_string(),
            skill_id: "a".to_string(),
            tool: "claude_code".to_string(),
            target_path: repo._tmp.path().join("agent/a").display().to_string(),
            mode: "symlink".to_string(),
            status: "ok".to_string(),
            synced_at: Some(1),
            last_error: None,
            source_hash: None,
        })
        .unwrap();
    repo.store
        .insert_scenario(&ScenarioRecord {
            id: "s1".to_string(),
            name: "Daily".to_string(),
            description: None,
            icon: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        })
        .unwrap();
    repo.store.add_skill_to_scenario("s1", "a").unwrap();
    let held = pending::dir_for("a").unwrap();
    fs::create_dir_all(&held).unwrap();
    fs::write(
        held.join("merge.json"),
        serde_json::to_vec(&pending::PendingMerge {
            skill_id: "a".to_string(),
            skill_name: "a".to_string(),
            target_revision: "2".repeat(40),
            baseline_revision: REVISION.to_string(),
            created_at: 1,
            updated_at: 1,
            merged: Vec::new(),
            conflicts: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();
    let files = files_of(&central);

    let report = cmd::keep_skill_as_local_internal(&repo.store, "a", true).unwrap();
    assert!(report.dry_run);
    assert_eq!(report.previous_update_status, SOURCE_GONE);
    assert_eq!(stored(&repo.store, "a").source_type, "git");
    assert!(held.exists() && pinning::holds("a"));

    let report = cmd::keep_skill_as_local_internal(&repo.store, "a", false).unwrap();

    assert_eq!(report.previous_source_type, "git");
    let skill = stored(&repo.store, "a");
    assert_eq!(skill.source_type, "local");
    assert_eq!(
        [
            skill.source_ref.clone(),
            skill.source_ref_resolved.clone(),
            skill.source_subpath.clone(),
            skill.source_branch.clone(),
            skill.source_revision.clone(),
            skill.remote_revision.clone(),
        ],
        [None, None, None, None, None, None]
    );
    assert_eq!(skill.update_status, "local_only");
    assert!(skill.last_check_error.is_none());
    assert_eq!(PathBuf::from(&skill.central_path), central);
    assert_eq!(files_of(&central), files);
    assert_eq!(baseline::load("a").unwrap(), None, "upstream fork-baseline removed after keep-local");
    let converted = baseline::load_checkpoint("a")
        .unwrap()
        .expect("keep-local converts the upstream baseline into a fork-checkpoint");
    assert_eq!(converted.origin, baseline::Origin::Checkpoint);
    assert!(
        converted
            .tree_id
            .as_deref()
            .is_some_and(baseline::base_store_has_tree),
        "converted checkpoint keeps its base tree in baselines.git"
    );
    let local_changes = baseline::local_changes(&repo.store, &skill).unwrap();
    assert_eq!(local_changes.state, baseline::LocalState::Changed);
    let diff = baseline::local_diff(&repo.store, &skill, None).unwrap();
    assert_eq!(diff.base_source, Some(baseline::BaseSource::BaseStore));
    assert!(!pinning::holds("a"));
    assert!(!held.exists());
    assert_eq!(watched_upstreams::list("a").unwrap().len(), 1);
    assert!(fork_files::read::<serde_json::Value>(ForkConcern::Notes, "a").unwrap().is_some());
    assert_eq!(repo.store.get_tags_map().unwrap()["a"], vec!["mine".to_string()]);
    assert_eq!(repo.store.get_targets_for_skill("a").unwrap().len(), 1);
    assert_eq!(repo.store.get_scenarios_for_skill("a").unwrap(), vec!["s1".to_string()]);
    let audit = repo.store.list_audit(Some(5)).unwrap();
    assert!(audit.iter().any(|entry| entry.action == "keep_local" && entry.skill_id.as_deref() == Some("a")));

    // The synced metadata says so too, so a reindex keeps it local.
    sync_metadata::reindex_from_metadata(&repo.store).unwrap();
    assert_eq!(stored(&repo.store, "a").source_type, "local");

    // Asked again, it has nothing left to do and says so (round 2, A2).
    let again = cmd::keep_skill_as_local_internal(&repo.store, "a", false).unwrap();
    assert_eq!(again.previous_source_type, "local");
    assert_eq!(stored(&repo.store, "a").update_status, "local_only");
}

/// A held merge for `id`, as an update held over conflicts leaves it.
fn hold_merge(id: &str) {
    let held = pending::dir_for(id).unwrap();
    fs::create_dir_all(held.join("versions")).unwrap();
    let record = pending::PendingMerge {
        skill_id: id.to_string(),
        skill_name: id.to_string(),
        target_revision: "2".repeat(40),
        baseline_revision: REVISION.to_string(),
        created_at: 1,
        updated_at: 1,
        merged: Vec::new(),
        conflicts: Vec::new(),
    };
    fs::write(held.join("merge.json"), serde_json::to_vec(&record).unwrap()).unwrap();
}

/// Make the database refuse to update any skill row `condition` (SQL over
/// `NEW`) matches, until the returned connection drops the trigger.
fn refuse_skill_updates(condition: &str) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(central_repo::base_dir().join("test.db")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER refuse BEFORE UPDATE ON skills WHEN {condition} \
         BEGIN SELECT RAISE(ABORT, 'refused by the test'); END;"
    ))
    .unwrap();
    db
}

/// Everything keeping a skill as local changes, to see none of it changed:
/// the row's source fields and status, the baseline, the pin and the merge.
type SourceBoundState = (Vec<Option<String>>, Option<baseline::Baseline>, Option<serde_json::Value>, Option<String>);

fn source_bound_state(store: &SkillStore, id: &str) -> SourceBoundState {
    let skill = stored(store, id);
    (
        vec![
            Some(skill.source_type),
            skill.source_ref,
            skill.source_ref_resolved,
            skill.source_subpath,
            skill.source_branch,
            skill.source_revision,
            skill.remote_revision,
            Some(skill.update_status),
            skill.last_check_error,
        ],
        baseline::load(id).unwrap(),
        fork_files::read(ForkConcern::Pin, id).unwrap(),
        pending::fingerprint(id).unwrap(),
    )
}

/// Rounds 2 to 4, A2: the held merge, baseline and pin go only once the
/// skill is saved as local, and are not touched before. A keep-local that
/// cannot note it is under way saves nothing. Stopped at the database write
/// (here the database refuses it, as a hard stop there would leave it), the
/// git skill keeps all three, and the next start leaves them alone. A failed
/// metadata write undoes the row, and the skill can be kept as local
/// afterwards. A failure takes its note with it.
#[test]
fn keeping_as_local_leaves_everything_in_place_until_it_is_saved() {
    let repo = test_repo();
    installed_from(&repo.store, "a", &closed_port_url());
    repo.store
        .update_skill_check_state("a", Some(REVISION), SOURCE_GONE, Some("gone"))
        .unwrap();
    pinning::pin(&repo.store, "a", Some("reviewed")).unwrap();
    hold_merge("a");
    let before = source_bound_state(&repo.store, "a");
    assert!(before.1.is_some() && before.2.is_some() && before.3.is_some());
    // A second link to the pin file reaches it only while the file was never
    // removed and written back.
    let pin_link = repo._tmp.path().join("pin-link.json");
    fs::hard_link(fork_files::path_for(ForkConcern::Pin, "a").unwrap(), &pin_link).unwrap();
    let marker = pending::keeping_local_marker_for("a").unwrap();

    // A folder where the note goes: it cannot be written.
    fs::create_dir_all(&marker).unwrap();
    assert!(cmd::keep_skill_as_local_internal(&repo.store, "a", false).is_err());
    assert_eq!(source_bound_state(&repo.store, "a"), before, "an unwritable note");
    fs::remove_dir(&marker).unwrap();

    let refusal = refuse_skill_updates("NEW.source_type = 'local'");
    assert!(cmd::keep_skill_as_local_internal(&repo.store, "a", false).is_err());
    refusal.execute_batch("DROP TRIGGER refuse;").unwrap();
    assert!(!marker.exists(), "a refused database write");
    let reopened = SkillStore::new(&central_repo::base_dir().join("test.db")).unwrap();
    crate::core::swap_leftovers::recover_at_startup(&reopened);
    assert_eq!(source_bound_state(&reopened, "a"), before, "a refused database write");
    assert!(pending::dir_for("a").unwrap().join("versions").is_dir());
    let mut through_link = pinning::load("a").unwrap().unwrap();
    through_link.note = Some("written through the link".to_string());
    fs::write(&pin_link, serde_json::to_vec(&through_link).unwrap()).unwrap();
    assert_eq!(pinning::load("a").unwrap(), Some(through_link));
    let before = source_bound_state(&repo.store, "a");

    // The metadata write comes after the database took the change.
    let blocker = sync_metadata::metadata_dir().join("scenarios");
    let _ = fs::remove_dir_all(&blocker);
    fs::create_dir_all(blocker.parent().unwrap()).unwrap();
    fs::write(&blocker, "not a folder").unwrap();
    assert!(cmd::keep_skill_as_local_internal(&repo.store, "a", false).is_err());
    assert_eq!(source_bound_state(&repo.store, "a"), before, "a failed metadata write");
    assert!(!marker.exists(), "a failed metadata write");
    fs::remove_file(&blocker).unwrap();

    cmd::keep_skill_as_local_internal(&repo.store, "a", false).unwrap();
    let (_, upstream_baseline, pin, held) = source_bound_state(&repo.store, "a");
    let skill = stored(&repo.store, "a");
    assert_eq!((skill.source_type.as_str(), skill.update_status.as_str()), ("local", "local_only"));
    assert_eq!(upstream_baseline, None);
    assert_eq!(
        baseline::load_checkpoint("a").unwrap().map(|b| b.origin),
        Some(baseline::Origin::Checkpoint)
    );
    assert_eq!((pin, held), (None, None));
    let leftovers: Vec<_> = fs::read_dir(pending::dir_for("a").unwrap().parent().unwrap())
        .map(|entries| entries.map(|entry| entry.unwrap().file_name()).collect())
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// Rounds 3 and 4, A2: a keep-local stopped by a hard stop after the skill
/// was saved as local in the database and the synced metadata, before its
/// source files went. The skill already reads as a local skill: unpinned,
/// with no held merge and nothing to update. The next start, with the
/// database opened again, removes the files and the keep-local's note.
#[test]
fn a_keep_local_stopped_after_its_save_reads_as_local_and_the_next_start_finishes_it() {
    let repo = test_repo();
    installed_from(&repo.store, "a", &closed_port_url());
    pinning::pin(&repo.store, "a", Some("reviewed")).unwrap();
    hold_merge("a");
    // What keeping it as local saved before the stop.
    note_keeping_local("a").unwrap();
    repo.store
        .update_skill_after_reinstall(
            "a", "a", None, "local", None, None, None, None, None, None, None, "local_only",
        )
        .unwrap();
    sync_metadata::write_all_from_db(&repo.store).unwrap();
    assert_eq!(source_files("a").unwrap().len(), 3, "the held merge, baseline and pin are left");

    let skill = stored(&repo.store, "a");
    assert!(cmd::managed_skill_by_id(&repo.store, "a").unwrap().pin.is_none());
    assert!(!pinning::holds_for("a", &skill.source_type));
    assert!(!crate::core::skill_update_merge::status(&skill).unwrap().pending);
    assert!(crate::core::skill_update_merge::require_pending(&skill).is_err());
    let batch = cmd::batch_update_skills_internal(&repo.store, vec!["a".to_string()]).unwrap();
    assert!(batch.pinned.is_empty() && batch.failed.is_empty(), "{batch:?}");
    assert_eq!(batch.unchanged, 1);

    let reopened = SkillStore::new(&central_repo::base_dir().join("test.db")).unwrap();
    crate::core::swap_leftovers::recover_at_startup(&reopened);
    assert!(source_files("a").unwrap().is_empty());
    assert!(!pending::keeping_local_marker_for("a").unwrap().exists());
    assert_eq!(stored(&reopened, "a").update_status, "local_only");
}

/// A held merge for `id` with one choice made: keep the library's SKILL.md.
fn hold_merge_with_a_choice(id: &str) {
    use crate::core::skill_update_merge::{ConflictKind, MergeConflict};
    hold_merge(id);
    let path = pending::dir_for(id).unwrap().join("merge.json");
    let mut record: pending::PendingMerge = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record.conflicts.push(pending::PendingConflict {
        conflict: MergeConflict {
            path: "SKILL.md".to_string(),
            kind: ConflictKind::Text,
            local_sha256: Some("1".repeat(64)),
            upstream_sha256: Some("2".repeat(64)),
        },
        resolution: Some(pending::Resolution { take: pending::Take::Local, resolved_at: 1 }),
    });
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
}

/// What a skill keeps for its source: its baseline, pin and held merge.
fn kept_for_source(store: &SkillStore, id: &str) -> (Option<baseline::Baseline>, Option<serde_json::Value>, Option<String>) {
    let (_, baseline, pin, held) = source_bound_state(store, id);
    (baseline, pin, held)
}

/// What a keep-local stopped by a hard stop left of a pinned git skill `a`
/// with a baseline, a held merge with a choice made and its synced record,
/// in a library at the path a start opens.
struct StoppedKeepLocal {
    _repo: TestRepo,
    url: String,
    kept: (Option<baseline::Baseline>, Option<serde_json::Value>, Option<String>),
}

/// The stop came after the keep-local's note, if `noted`, and after the
/// database saved the skill as local, if `saved`; never after the synced
/// metadata was written.
fn keep_local_stopped(noted: bool, saved: bool) -> StoppedKeepLocal {
    let repo = test_repo();
    let store = SkillStore::new(&central_repo::db_path()).unwrap();
    let url = closed_port_url();
    installed_from(&store, "a", &url);
    pinning::pin(&store, "a", Some("reviewed")).unwrap();
    hold_merge_with_a_choice("a");
    sync_metadata::write_all_from_db(&store).unwrap();
    let kept = kept_for_source(&store, "a");
    assert!(kept.0.is_some() && kept.1.is_some() && kept.2.is_some());

    if noted {
        note_keeping_local("a").unwrap();
    }
    if saved {
        store
            .update_skill_after_reinstall(
                "a", "a", None, "local", None, None, None, None, None, None, None, "local_only",
            )
            .unwrap();
    }
    assert_eq!(sync_metadata::recorded_source_type("a").unwrap().as_deref(), Some("git"));
    StoppedKeepLocal { _repo: repo, url, kept }
}

/// Round 4, A2: the stop came between the database and the synced metadata.
/// A full start finishes the keep-local: the skill's synced record is made
/// local before its held merge, baseline and pin go, so the reindex that
/// follows keeps it local.
#[test]
fn a_keep_local_stopped_between_its_two_saves_ends_local_in_both_after_a_start() {
    let _stopped = keep_local_stopped(true, true);

    let started = crate::core::app_state::initialize_cli_store().unwrap();

    let skill = stored(&started, "a");
    assert_eq!(
        (skill.source_type.as_str(), skill.source_ref.as_deref(), skill.update_status.as_str()),
        ("local", None, "local_only")
    );
    assert_eq!(sync_metadata::recorded_source_type("a").unwrap().as_deref(), Some("local"));
    assert!(source_files("a").unwrap().is_empty());
    assert!(!pending::keeping_local_marker_for("a").unwrap().exists());
}

/// Round 4, A2: the same stop with no note (left by a build before the note,
/// or the note lost with the disk cache). The synced record still names the
/// git source and the start's reindex gives the skill that source back, so
/// it keeps its pin note, baseline and merge choices.
#[test]
fn a_local_row_whose_synced_record_names_git_keeps_its_source_files_through_a_start() {
    let stopped = keep_local_stopped(false, true);

    let started = crate::core::app_state::initialize_cli_store().unwrap();

    let skill = stored(&started, "a");
    assert_eq!((skill.source_type.as_str(), skill.source_ref.as_deref()), ("git", Some(stopped.url.as_str())));
    assert_eq!(kept_for_source(&started, "a"), stopped.kept);
    let pin = pinning::active_for("a", &skill.source_type).unwrap();
    assert_eq!(pin.note.as_deref(), Some("reviewed"));
    let held = pending::load("a").unwrap().unwrap();
    assert_eq!(held.conflicts[0].resolution.as_ref().map(|choice| choice.take), Some(pending::Take::Local));
}

/// Round 4, A2: the stop came after the note, before the database saved
/// anything. A start removes the note and leaves the git skill as it was.
#[test]
fn a_keep_local_stopped_before_its_save_leaves_the_git_skill_through_a_start() {
    let stopped = keep_local_stopped(true, false);

    let started = crate::core::app_state::initialize_cli_store().unwrap();

    let skill = stored(&started, "a");
    assert_eq!(
        (skill.source_type.as_str(), skill.source_ref.as_deref(), skill.source_revision.as_deref()),
        ("git", Some(stopped.url.as_str()), Some(REVISION))
    );
    assert_eq!(sync_metadata::recorded_source_type("a").unwrap().as_deref(), Some("git"));
    assert_eq!(kept_for_source(&started, "a"), stopped.kept);
    assert!(!pending::keeping_local_marker_for("a").unwrap().exists());
}

/// Round 3, A2: a gone answer sets the held merge aside under a fixed name
/// until `source_gone` is saved. After a hard stop, the next start puts it
/// back if the database never recorded the source gone, and finishes the
/// drop if it did. A merge still set aside stops a new drop meanwhile.
#[test]
fn a_held_merge_left_set_aside_by_a_hard_stop_follows_what_was_saved() {
    let repo = test_repo();
    installed_from(&repo.store, "a", &closed_port_url());
    hold_merge("a");
    let held = pending::fingerprint("a").unwrap();
    let dir = pending::dir_for("a").unwrap();
    let dropping = pending::dropping_dir_for("a").unwrap();
    let record_gone = || {
        repo.store
            .update_skill_check_state("a", Some(REVISION), SOURCE_GONE, None)
            .map_err(AppError::db)
    };

    // Stopped before `source_gone` was saved.
    fs::rename(&dir, &dropping).unwrap();
    assert!(drop_held_merge_unlocked(&repo.store, &stored(&repo.store, "a"), record_gone).is_err());
    assert_eq!(stored(&repo.store, "a").update_status, "up_to_date");
    crate::core::swap_leftovers::recover_at_startup(&repo.store);
    assert_eq!(pending::fingerprint("a").unwrap(), held);
    assert!(!dropping.exists());

    // Stopped after it was saved.
    fs::rename(&dir, &dropping).unwrap();
    record_gone().unwrap();
    crate::core::swap_leftovers::recover_at_startup(&repo.store);
    assert!(!dir.exists() && !dropping.exists());

    // Round 4: local in the database while its synced record names git. The
    // reindex gives the skill its source back, so the merge comes back too.
    hold_merge("a");
    sync_metadata::write_all_from_db(&repo.store).unwrap();
    fs::rename(&dir, &dropping).unwrap();
    repo.store
        .update_skill_after_reinstall(
            "a", "a", None, "local", None, None, None, None, None, None, None, "local_only",
        )
        .unwrap();
    crate::core::swap_leftovers::recover_at_startup(&repo.store);
    assert_eq!(pending::fingerprint("a").unwrap(), held);
    assert!(!dropping.exists());
}

/// Round 2, A2: a keep-local that saved the row and stopped before cleaning
/// up is finished by the next one, not refused. A local skill that still has
/// a source folder is not one to keep.
#[test]
fn keeping_as_local_finishes_what_an_interrupted_one_left() {
    let repo = test_repo();
    installed_from(&repo.store, "a", &closed_port_url());
    pinning::pin(&repo.store, "a", Some("reviewed")).unwrap();
    hold_merge("a");
    repo.store
        .update_skill_after_reinstall(
            "a", "a", None, "local", None, None, None, None, None, None, None, "local_only",
        )
        .unwrap();

    let report = cmd::keep_skill_as_local_internal(&repo.store, "a", false).unwrap();

    assert_eq!(report.previous_source_type, "local");
    assert_eq!(source_bound_state(&repo.store, "a").1, None);
    assert!(!pinning::holds("a"));
    assert!(!pending::dir_for("a").unwrap().exists());
    let audit = repo.store.list_audit(Some(5)).unwrap();
    assert!(audit
        .iter()
        .any(|entry| entry.action == "keep_local" && entry.detail.as_deref().is_some_and(|d| d.starts_with("finished"))));
    sync_metadata::reindex_from_metadata(&repo.store).unwrap();
    assert_eq!(stored(&repo.store, "a").source_type, "local");

    let folder = repo._tmp.path().join("my-skill");
    write(&folder, "SKILL.md", "---\nname: b\n---\n");
    installed_from(&repo.store, "b", &closed_port_url());
    repo.store
        .update_skill_after_reinstall(
            "b", "b", None, "local", Some(folder.to_str().unwrap()), None, None, None, None, None, None,
            "up_to_date",
        )
        .unwrap();
    let err = cmd::keep_skill_as_local_internal(&repo.store, "b", false).unwrap_err();
    assert_eq!(err.kind, crate::core::error::ErrorKind::InvalidInput);
}

/// Round 2, A5: the former source is shown and logged without the
/// credentials, query or fragment a legacy URL carried.
#[test]
fn keeping_as_local_reports_its_former_source_without_credentials() {
    let repo = test_repo();
    installed_from(&repo.store, "a", "https://user:secret@example.com/org/repo.git?token=xyz#readme");

    let dry_run = cmd::keep_skill_as_local_internal(&repo.store, "a", true).unwrap();
    let report = cmd::keep_skill_as_local_internal(&repo.store, "a", false).unwrap();

    for report in [dry_run, report] {
        assert_eq!(report.previous_source_ref.as_deref(), Some("https://example.com/org/repo.git"));
    }
    let audit = repo.store.list_audit(Some(5)).unwrap();
    let detail = audit
        .iter()
        .find(|entry| entry.action == "keep_local")
        .and_then(|entry| entry.detail.clone())
        .unwrap();
    assert!(detail.contains("https://example.com/org/repo.git"), "{detail}");
    assert!(!detail.contains("secret") && !detail.contains("token") && !detail.contains("readme"), "{detail}");
}

#[test]
fn a_redacted_source_keeps_only_the_location() {
    for (source, shown) in [
        ("https://user:secret@example.com/org/repo.git?token=xyz", "https://example.com/org/repo.git"),
        ("https://token@example.com", "https://example.com"),
        ("ssh://git@example.com:22/org/repo.git", "ssh://example.com:22/org/repo.git"),
        ("https://example.com/org/a@b/repo#readme", "https://example.com/org/a@b/repo"),
        ("git@github.com:org/repo.git", "git@github.com:org/repo.git"),
        ("org/repo", "org/repo"),
    ] {
        assert_eq!(redacted_source(source), shown, "{source}");
    }
}

/// Round 2, A3: a device whose database still has the skill's git row takes
/// it as local from the synced metadata, without the URL it left, and a check
/// there does not mistake that URL for a missing folder.
#[test]
fn another_device_takes_a_kept_local_skill_as_local() {
    let repo = test_repo();
    installed_from(&repo.store, "a", "https://example.test/skills.git");
    repo.store
        .update_skill_check_state("a", Some(REVISION), SOURCE_GONE, Some("gone"))
        .unwrap();
    let other = SkillStore::new(&repo._tmp.path().join("other.db")).unwrap();
    let before = stored(&repo.store, "a");
    other.insert_skill(&before).unwrap();

    cmd::keep_skill_as_local_internal(&repo.store, "a", false).unwrap();
    sync_metadata::reindex_from_metadata(&other).unwrap();

    let skill = stored(&other, "a");
    assert_eq!(skill.source_type, "local");
    assert_eq!(
        [
            skill.source_ref,
            skill.source_ref_resolved,
            skill.source_subpath,
            skill.source_branch,
            skill.source_revision,
            skill.remote_revision,
            skill.last_check_error,
        ],
        [None, None, None, None, None, None, None]
    );
    assert_eq!(skill.update_status, "local_only");
    assert_eq!(cmd::check_skill_update_internal(&other, "a", true, None).unwrap().update_status, "local_only");

    // A skill whose folder is a dangling link there is read the same way.
    let meta = sync_metadata::SkillMetaFile {
        schema_version: 1,
        skill_id: "a".to_string(),
        name: None,
        path: "a".to_string(),
        path_key: "a".to_string(),
        enabled: true,
        tags: Vec::new(),
        source: sync_metadata::SourceMeta {
            source_type: "local".to_string(),
            ref_: None,
            subpath: None,
            branch: None,
        },
    };
    let unreachable = crate::core::reindex_guard::unreachable_record(&meta, Path::new("a"), Some(&before), 2);
    assert_eq!((unreachable.source_ref, unreachable.source_revision), (None, None));
    assert_eq!(unreachable.update_status, "local_only");
}

/// Round 2, A4: a skill kept as local has nothing to refresh, so a batch
/// update passes it over rather than failing it.
#[test]
fn a_batch_update_passes_over_a_skill_kept_as_local() {
    let repo = test_repo();
    installed_from(&repo.store, "a", &closed_port_url());
    cmd::keep_skill_as_local_internal(&repo.store, "a", false).unwrap();

    let result = cmd::batch_update_skills_internal(&repo.store, vec!["a".to_string()]).unwrap();

    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!((result.refreshed, result.unchanged), (0, 1));
    let err = cmd::reimport_local_skill_internal(&repo.store, "a", None).unwrap_err();
    assert!(err.message.contains("no source folder"), "{}", err.message);
    assert_eq!(stored(&repo.store, "a").update_status, "local_only");
}

// ── automatic rounds ──

/// Review #8: a round that finds a source unreachable counts it as such,
/// not as an update or a failure. (A source found gone mid-round needs a
/// real upstream: see `source_gone_probe`.)
#[test]
fn a_round_counts_a_source_it_finds_unreachable() {
    let repo = test_repo();
    installed_from(&repo.store, "offline", &closed_port_url());
    repo.store.set_setting("auto_update_apply", "on").unwrap();

    let round = skill_auto_updater::run_round_blocking(&repo.store).unwrap();

    assert_eq!(stored(&repo.store, "offline").update_status, SOURCE_UNREACHABLE);
    assert_eq!((round.source_unreachable, round.source_gone, round.updated), (1, 0, 0));
}

// ── source_gone, end to end ──

const PROBE_ENV: &str = "SKILLS_MANAGER_SOURCE_STATE_PROBE";
const FAKE_HOST: &str = "https://source-state-test.invalid/";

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

fn commit(dir: &Path, subject: &str) -> String {
    git_in(dir, &["add", "-A"]);
    git_in(dir, &["commit", "-qm", subject]);
    git_in(dir, &["rev-parse", "HEAD"])
}

#[test]
fn a_removed_skill_becomes_source_gone_keeps_everything_and_recovers_by_hand() {
    let root = tempdir().unwrap();
    let name = concat!(module_path!(), "::source_gone_probe")
        .split_once("::")
        .unwrap()
        .1;
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"])
        .env(PROBE_ENV, root.path())
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}/.insteadOf", file_url(root.path())),
        )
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

/// Install `subpath` of `url` at `revision`, as the install command does.
fn install(store: &SkillStore, url: &str, subpath: &str, revision: &str) -> String {
    let checkout =
        git_fetcher::clone_repo_ref_scoped(url, None, Some(subpath), None, None, None).unwrap();
    git_fetcher::checkout_revision(&checkout, revision).unwrap();
    let name = Path::new(subpath).file_name().unwrap().to_str().unwrap();
    let dest = central_repo::skills_dir().join(name);
    let result =
        installer::install_skill_dir_to_destination(&checkout.join(subpath), name, &dest).unwrap();
    git_fetcher::cleanup_temp(&checkout);
    let meta = cmd::InstallSourceMetadata {
        source_type: "git".to_string(),
        source_ref: Some(url.to_string()),
        source_ref_resolved: Some(url.to_string()),
        source_subpath: Some(subpath.to_string()),
        source_branch: None,
        source_revision: Some(revision.to_string()),
        remote_revision: Some(revision.to_string()),
        update_status: "up_to_date".to_string(),
    };
    let _lock = RepoLock::acquire_foreground("test").unwrap();
    cmd::store_installed_skill_unlocked(store, &result, &meta, None).unwrap()
}

fn manual_update(store: &SkillStore, id: &str) -> cmd::UpdateSkillResult {
    cmd::update_git_skill_with(store, id, None, None, None, MergeMode::WhenLocallyChanged)
        .unwrap_or_else(|err| panic!("{id}: {}", err.message))
}

#[test]
#[ignore = "run by a_removed_skill_becomes_source_gone_keeps_everything_and_recovers_by_hand in a child process"]
fn source_gone_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
    let repo = test_repo();
    let up = root.join("up");
    write(&up, "skills/a/SKILL.md", "---\nname: a\n---\nv1\n");
    write(&up, "skills/b/SKILL.md", "---\nname: b\n---\nv1\n");
    write(&up, "skills/c/SKILL.md", "---\nname: c\n---\nv1\n");
    write(&up, ".gitattributes", "* -text\n");
    git_in(&up, &["init", "-q", "-b", "main"]);
    git_in(&up, &["config", "uploadpack.allowFilter", "true"]);
    let first = commit(&up, "init");
    let url = format!("{FAKE_HOST}up");
    let a = install(&repo.store, &url, "skills/a", &first);
    let b = install(&repo.store, &url, "skills/b", &first);
    let c = install(&repo.store, &url, "skills/c", &first);
    let library = PathBuf::from(stored(&repo.store, &a).central_path);

    // A held merge: the owner and upstream changed the same line.
    write(&library, "SKILL.md", "---\nname: a\n---\nmine\n");
    write(&up, "skills/a/SKILL.md", "---\nname: a\n---\ntheirs\n");
    commit(&up, "a: theirs");
    let held = manual_update(&repo.store, &a);
    assert!(held.merge.as_ref().is_some_and(|m| m.is_held()), "{held:?}");
    assert!(pending::load(&a).unwrap().is_some());

    // Upstream removes the skill, and `c` with it.
    git_in(&up, &["rm", "-rq", "skills/a", "skills/c"]);
    let removed = commit(&up, "retire a and c");
    let before = Kept::of(&repo.store, &a);
    let gone = manual_update(&repo.store, &a);

    assert_eq!(gone.skill.update_status, SOURCE_GONE);
    assert!(gone.skill.last_check_error.is_none());
    assert!(!gone.content_changed);
    assert!(!gone.is_held());
    assert_eq!(stored(&repo.store, &a).remote_revision.as_deref(), Some(removed.as_str()));
    // Details 1 and 3: the baseline, the local edits and the source binding
    // are kept; the held merge is gone.
    assert_eq!(Kept::of(&repo.store, &a), before);
    assert!(fs::read_to_string(library.join("SKILL.md")).unwrap().contains("mine"));
    assert!(pending::load(&a).unwrap().is_none());
    assert!(!pending::dir_for(&a).unwrap().exists());

    // Automatic rounds and checks leave it alone. The round finds `c` gone
    // and counts it so (review #8).
    let checked_at = stored(&repo.store, &a).last_checked_at;
    repo.store.set_setting("auto_update_apply", "on").unwrap();
    let round = skill_auto_updater::run_round_blocking(&repo.store).unwrap();
    assert_eq!(stored(&repo.store, &c).update_status, SOURCE_GONE);
    assert_eq!((round.source_gone, round.source_unreachable, round.updated), (1, 0, 0));
    cmd::check_skill_update_internal(&repo.store, &a, true, None).unwrap();
    let skill = stored(&repo.store, &a);
    assert_eq!(skill.update_status, SOURCE_GONE);
    assert_eq!(skill.last_checked_at, checked_at);
    assert_eq!(Kept::of(&repo.store, &a), before);

    // Upstream brings it back; a manual update runs the full lookup again,
    // merges the local edit, and ends the state.
    write(&up, "skills/a/SKILL.md", "---\nname: a\n---\nv1\n");
    write(&up, "skills/a/extra.md", "new upstream file\n");
    commit(&up, "restore a");
    let recovered = manual_update(&repo.store, &a);
    assert_eq!(recovered.skill.update_status, "up_to_date", "{recovered:?}");
    assert!(fs::read_to_string(library.join("SKILL.md")).unwrap().contains("mine"));
    assert!(library.join("extra.md").exists());

    // Pointing a skill whose source cannot be reached at another source ends
    // that state as well.
    repo.store
        .update_skill_check_state(&b, Some(&first), SOURCE_UNREACHABLE, Some("offline"))
        .unwrap();
    cmd::set_git_source_internal(&repo.store, &b, &url, Some("skills/b"), None, None, false, false)
        .unwrap();
    assert_eq!(stored(&repo.store, &b).update_status, "up_to_date");
}

#[test]
fn checkpoint_baseline_on_sourceless_local_skill_survives_startup_recovery() {
    let repo = test_repo();
    let dir = central_repo::skills_dir().join("hermes-local");
    write(&dir, "SKILL.md", "---\nname: hermes-local\n---\nv1\n");
    repo.store
        .insert_skill(&SkillRecord {
            id: "hermes-local".to_string(),
            name: "hermes-local".to_string(),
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
    sync_metadata::write_all_from_db(&repo.store).unwrap();

    // Record an Origin::Checkpoint baseline and also leave a stale pin leftover
    // to prove `forget_source_files_unlocked` cleans only the pin without
    // touching the checkpoint JSON or its `baselines.git` tree.
    baseline::accept_checkpoint(&repo.store, "hermes-local", Some("initial"), false).unwrap();
    let before = baseline::load_checkpoint("hermes-local")
        .unwrap()
        .expect("checkpoint baseline exists");
    assert_eq!(before.origin, baseline::Origin::Checkpoint);
    assert_eq!(baseline::load("hermes-local").unwrap(), None);
    let tree_id = before.tree_id.clone().expect("checkpoint tree in base store");
    assert!(baseline::base_store_has_tree(&tree_id));

    let stale_pin = fork_files::path_for(ForkConcern::Pin, "hermes-local").unwrap();
    fs::write(&stale_pin, "{}").unwrap();
    let leftovers = source_files("hermes-local").unwrap();
    assert_eq!(leftovers, vec![stale_pin.clone()]);

    recover_at_startup(&repo.store);

    assert!(!stale_pin.exists(), "stale git-only pin leftover should be removed");
    assert!(source_files("hermes-local").unwrap().is_empty());
    let after = baseline::load_checkpoint("hermes-local")
        .unwrap()
        .expect("checkpoint baseline must survive recover_at_startup");
    assert_eq!(after, before);
    assert!(
        baseline::base_store_has_tree(&tree_id),
        "checkpoint tree in baselines.git must survive recover_at_startup"
    );

    // Local-change detection and local diff still work after startup recovery.
    write(&dir, "SKILL.md", "---\nname: hermes-local\n---\nv2\n");
    let skill = stored(&repo.store, "hermes-local");
    let changes = baseline::local_changes(&repo.store, &skill).unwrap();
    assert_eq!(changes.state, baseline::LocalState::Changed);
    let diff = baseline::local_diff(&repo.store, &skill, None).unwrap();
    assert_eq!(diff.base_source, Some(baseline::BaseSource::BaseStore));
}

#[test]
fn leftover_upstream_baseline_on_sourceless_local_skill_is_still_cleaned_at_startup() {
    let repo = test_repo();
    let dir = central_repo::skills_dir().join("interrupted-local");
    write(&dir, "SKILL.md", "---\nname: interrupted-local\n---\nv1\n");
    repo.store
        .insert_skill(&SkillRecord {
            id: "interrupted-local".to_string(),
            name: "interrupted-local".to_string(),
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
    sync_metadata::write_all_from_db(&repo.store).unwrap();

    // Simulate an interrupted keep-local leaving an upstream Origin::Install baseline behind.
    baseline::record("interrupted-local", REVISION, baseline::Origin::Install, &dir).unwrap();
    let baseline_path = fork_files::path_for(ForkConcern::Baseline, "interrupted-local").unwrap();
    assert_eq!(source_files("interrupted-local").unwrap(), vec![baseline_path.clone()]);

    recover_at_startup(&repo.store);

    assert!(!baseline_path.exists());
    assert_eq!(baseline::load("interrupted-local").unwrap(), None);
    let base_store = git2::Repository::open_bare(central_repo::cache_dir().join("baselines.git")).unwrap();
    assert!(
        base_store.find_reference("refs/baselines/interrupted-local").is_err(),
        "stale upstream base ref must be deleted"
    );
}

#[test]
fn codex7_failed_keep_local_conversion_preserves_upstream_baseline_ref_and_recovers() {
    let repo = test_repo();
    installed_from(&repo.store, "a", &closed_port_url());
    sync_metadata::write_all_from_db(&repo.store).unwrap();

    let upstream_path = fork_files::path_for(ForkConcern::Baseline, "a").unwrap();
    let checkpoint_path = fork_files::path_for(ForkConcern::Checkpoint, "a").unwrap();
    let marker_path = pending::keeping_local_marker_for("a").unwrap();
    let upstream_before = baseline::load("a").unwrap().expect("upstream baseline");
    let tree_id = upstream_before.tree_id.clone().expect("upstream tree");
    assert!(baseline::base_store_has_tree(&tree_id));

    // Block writing `fork-checkpoint.a.json` by creating a directory at its path.
    fs::create_dir_all(&checkpoint_path).unwrap();

    let err = cmd::keep_skill_as_local_internal(&repo.store, "a", false).unwrap_err();
    assert!(!err.message.is_empty());

    // Upstream baseline, base ref, and keeping_local marker MUST all be preserved.
    assert!(upstream_path.is_file(), "upstream fork-baseline must survive failed conversion");
    assert!(marker_path.is_file(), "keeping_local marker must remain for recovery");
    assert!(
        baseline::base_store_has_tree(&tree_id),
        "baselines.git tree must survive failed conversion"
    );
    let base_store =
        git2::Repository::open_bare(central_repo::cache_dir().join("baselines.git")).unwrap();
    assert!(base_store.find_reference("refs/baselines/a").is_ok());

    // Startup recovery while blocker persists must NOT delete the upstream baseline or ref.
    recover_at_startup(&repo.store);
    assert!(upstream_path.is_file());
    assert!(marker_path.is_file());
    assert!(base_store.find_reference("refs/baselines/a").is_ok());

    // Clear the blocker and retry keep-local -> completes conversion cleanly!
    fs::remove_dir(&checkpoint_path).unwrap();
    cmd::keep_skill_as_local_internal(&repo.store, "a", false).unwrap();

    assert!(!upstream_path.exists(), "superseded upstream fork-baseline removed once converted");
    assert!(!marker_path.exists(), "keeping_local marker cleared once converted");
    assert!(checkpoint_path.is_file(), "durable fork-checkpoint created");
    let cp = baseline::load_checkpoint("a").unwrap().expect("converted checkpoint");
    assert_eq!(cp.origin, baseline::Origin::Checkpoint);
    assert_eq!(cp.tree_id.as_deref(), Some(tree_id.as_str()));
    assert!(base_store.find_reference("refs/baselines/a").is_ok());

    // Pre-existing local edit (`notes.md`) remains visible after recovery!
    let skill = stored(&repo.store, "a");
    let changes = baseline::local_changes(&repo.store, &skill).unwrap();
    assert_eq!(changes.state, baseline::LocalState::Changed);
    assert!(changes.files.iter().any(|f| f.path == "notes.md"));

    // Separately: an unreadable/corrupt `fork-baseline.<id>.json` beside a
    // sourceless local skill must NOT be deleted on a guess at startup.
    let dir = central_repo::skills_dir().join("corrupt-local");
    write(&dir, "SKILL.md", "---\nname: corrupt-local\n---\nv1\n");
    repo.store
        .insert_skill(&SkillRecord {
            id: "corrupt-local".to_string(),
            name: "corrupt-local".to_string(),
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
    sync_metadata::write_all_from_db(&repo.store).unwrap();
    let corrupt_path = fork_files::path_for(ForkConcern::Baseline, "corrupt-local").unwrap();
    fs::write(&corrupt_path, "{unparseable").unwrap();
    assert!(source_files("corrupt-local").is_err());
    recover_at_startup(&repo.store);
    assert!(
        corrupt_path.is_file(),
        "unreadable baseline must never be deleted on a guess during startup recovery"
    );
}

#[test]
fn codex8_fork_checkpoint_survives_v10_to_pinned_main_v9_recovery_round_trip() {
    let repo = test_repo();
    installed_from(&repo.store, "kept-peer", &closed_port_url());
    sync_metadata::write_all_from_db(&repo.store).unwrap();

    // v10 keep-local stores the checkpoint in `.skills-manager/fork-checkpoint.kept-peer.json`
    // and removes `fork-baseline.kept-peer.json`.
    cmd::keep_skill_as_local_internal(&repo.store, "kept-peer", false).unwrap();
    let cp_path = fork_files::path_for(ForkConcern::Checkpoint, "kept-peer").unwrap();
    let bl_path = fork_files::path_for(ForkConcern::Baseline, "kept-peer").unwrap();
    assert!(cp_path.is_file(), "checkpoint must live at fork-checkpoint.<id>.json");
    assert!(!bl_path.exists(), "fork-baseline.<id>.json must be gone");
    let before_bytes = fs::read(&cp_path).unwrap();

    // Simulate a pinned-main (v9) peer opening the synced library:
    // 1. v9 reindexes metadata into its own DB.
    let v9_store = SkillStore::new(&repo._tmp.path().join("v9-peer.db")).unwrap();
    sync_metadata::reindex_from_metadata(&v9_store).unwrap();
    assert_eq!(stored(&v9_store, "kept-peer").source_type, "local");

    // 2. Pinned main's startup cleanup (`source_state.rs` on main@07fc2621)
    //    only inspects `fork-baseline.<id>.json`, `fork-pin`, `fork-auto-hold`,
    //    and held merge dirs — and deletes `fork-baseline.<id>.json` for any
    //    sourceless local skill. Verify none of those touch `fork-checkpoint`.
    for v9_source_concern in [ForkConcern::Baseline, ForkConcern::Pin, ForkConcern::AutoHold] {
        let p = fork_files::path_for(v9_source_concern, "kept-peer").unwrap();
        assert!(!p.exists(), "v9 peer must find no stale {:?} file", v9_source_concern);
    }
    // 3. Pinned main's `write_all_from_db` + `sweep_orphans` preserves unknown
    //    `fork-<concern>.<id>.json` files untouched (same contract as fork_files.rs).
    sync_metadata::write_all_from_db(&v9_store).unwrap();
    assert!(cp_path.is_file(), "fork-checkpoint must survive v9 write_all_from_db");
    assert_eq!(fs::read(&cp_path).unwrap(), before_bytes);

    // 4. Back on v10: reindex and verify checkpoint + local-change detection still work!
    sync_metadata::reindex_from_metadata(&repo.store).unwrap();
    let cp = baseline::load_checkpoint("kept-peer")
        .unwrap()
        .expect("checkpoint survives v10 -> v9 -> v10 round trip");
    assert_eq!(cp.origin, baseline::Origin::Checkpoint);
    let skill = stored(&repo.store, "kept-peer");
    assert_eq!(
        baseline::local_changes(&repo.store, &skill).unwrap().state,
        baseline::LocalState::Changed
    );
}

#[test]
fn r2_m2_manifest_only_upstream_conversion_requires_recoverable_tree() {
    let repo = test_repo();
    // Case 1: upstream baseline has `tree_id = None` AND local edits are present ->
    // keep-local MUST fail closed, preserving `fork-baseline` and the keeping_local marker,
    // without creating an unrevertible `tree_id = None` checkpoint.
    installed_from(&repo.store, "edited-no-tree", &closed_port_url());
    sync_metadata::write_all_from_db(&repo.store).unwrap();

    let upstream_path = fork_files::path_for(ForkConcern::Baseline, "edited-no-tree").unwrap();
    let checkpoint_path = fork_files::path_for(ForkConcern::Checkpoint, "edited-no-tree").unwrap();
    let marker_path = pending::keeping_local_marker_for("edited-no-tree").unwrap();

    let mut manifest_only: serde_json::Value =
        serde_json::from_slice(&fs::read(&upstream_path).unwrap()).unwrap();
    manifest_only["tree_id"] = serde_json::Value::Null;
    fs::write(&upstream_path, serde_json::to_vec_pretty(&manifest_only).unwrap()).unwrap();

    let err = cmd::keep_skill_as_local_internal(&repo.store, "edited-no-tree", false).unwrap_err();
    assert!(
        err.message.contains("base tree is unavailable"),
        "unexpected error: {}",
        err.message
    );
    assert!(
        upstream_path.is_file(),
        "upstream fork-baseline must be preserved when conversion fails closed"
    );
    assert!(
        marker_path.is_file(),
        "keeping_local marker must remain when conversion fails closed"
    );
    assert!(
        !checkpoint_path.exists(),
        "must not publish an unrevertible checkpoint with tree_id = None"
    );

    // Case 2: upstream baseline has `tree_id = None` AND the live library matches
    // the recorded baseline cleanly -> keep-local synthesizes & pins a verified tree!
    installed_from(&repo.store, "clean-no-tree", &closed_port_url());
    let clean_dir = central_repo::skills_dir().join("clean-no-tree");
    // Remove the extra local edit `notes.md` created by `installed_from` so live == baseline.
    let _ = fs::remove_file(clean_dir.join("notes.md"));
    sync_metadata::write_all_from_db(&repo.store).unwrap();

    let clean_upstream_path = fork_files::path_for(ForkConcern::Baseline, "clean-no-tree").unwrap();
    let mut clean_manifest_only: serde_json::Value =
        serde_json::from_slice(&fs::read(&clean_upstream_path).unwrap()).unwrap();
    clean_manifest_only["tree_id"] = serde_json::Value::Null;
    fs::write(
        &clean_upstream_path,
        serde_json::to_vec_pretty(&clean_manifest_only).unwrap(),
    )
    .unwrap();

    cmd::keep_skill_as_local_internal(&repo.store, "clean-no-tree", false).unwrap();
    let cp = baseline::load_checkpoint("clean-no-tree")
        .unwrap()
        .expect("clean manifest-only upstream baseline must convert to a verified checkpoint");
    let tree_id = cp
        .tree_id
        .as_deref()
        .expect("converted checkpoint must have a verified tree_id");
    assert!(baseline::base_store_has_tree(tree_id));
    assert!(!clean_upstream_path.exists());
}

#[test]
fn r2_m3_startup_seeder_skips_pending_keep_local_conversion() {
    let repo = test_repo();
    installed_from(&repo.store, "pending-kl", &closed_port_url());
    sync_metadata::write_all_from_db(&repo.store).unwrap();

    let upstream_path = fork_files::path_for(ForkConcern::Baseline, "pending-kl").unwrap();
    let checkpoint_path = fork_files::path_for(ForkConcern::Checkpoint, "pending-kl").unwrap();
    let marker_path = pending::keeping_local_marker_for("pending-kl").unwrap();
    let original_tree = baseline::load("pending-kl")
        .unwrap()
        .expect("upstream baseline")
        .tree_id
        .expect("upstream tree");

    // Temporarily move `baselines.git` aside and block it with a file so keep-local
    // saves the local row + keeps the `keeping_local` marker while deferring conversion.
    let base_store_dir = central_repo::cache_dir().join("baselines.git");
    let base_store_backup = repo._tmp.path().join("baselines.git.saved");
    fs::rename(&base_store_dir, &base_store_backup).unwrap();
    fs::write(&base_store_dir, "temporarily blocked").unwrap();

    let err = cmd::keep_skill_as_local_internal(&repo.store, "pending-kl", false).unwrap_err();
    assert!(!err.message.is_empty());
    assert!(marker_path.is_file());
    assert!(upstream_path.is_file());
    assert!(!checkpoint_path.exists());

    // Simulate startup while `baselines.git` is still unavailable:
    // recovery defers, and startup seeding MUST skip `pending-kl` instead of
    // snapshotting the live edited directory as a brand-new checkpoint.
    recover_at_startup(&repo.store);
    crate::core::app_state::seed_initial_local_checkpoints_at_startup(&repo.store);
    let seed_report = baseline::seed_missing_local_checkpoints(&repo.store, false).unwrap();
    assert_eq!(seed_report.seeded, 0);
    assert!(
        seed_report.skills.iter().any(|entry| {
            entry.skill_id == "pending-kl"
                && entry.status == baseline::SeedCheckpointStatus::Skipped
        }),
        "seeder must explicitly skip skills with a pending source transition"
    );
    assert!(
        !checkpoint_path.exists(),
        "seeder must not create a checkpoint from edited contents before keep-local finishes"
    );

    // Restore `baselines.git` and run startup recovery -> completes conversion
    // against the original pre-edit upstream baseline, preserving local edits!
    fs::remove_file(&base_store_dir).unwrap();
    fs::rename(&base_store_backup, &base_store_dir).unwrap();
    recover_at_startup(&repo.store);

    assert!(!marker_path.exists(), "recovery must clear keeping_local marker");
    assert!(!upstream_path.exists(), "recovery must remove superseded upstream baseline");
    let cp = baseline::load_checkpoint("pending-kl")
        .unwrap()
        .expect("converted checkpoint");
    assert_eq!(cp.tree_id.as_deref(), Some(original_tree.as_str()));
    let skill = stored(&repo.store, "pending-kl");
    let changes = baseline::local_changes(&repo.store, &skill).unwrap();
    assert_eq!(
        changes.state,
        baseline::LocalState::Changed,
        "pre-edit local change (`notes.md`) must remain visible after deferred recovery"
    );
    assert!(changes.files.iter().any(|f| f.path == "notes.md"));
}
