//! The health report (sm-2eo.7), as `skills-manager-cli health` renders it
//! and exits. The CLI's own rendering is included from `src/cli/health.rs`,
//! so these tests exercise the code the command runs.
//!
//! Every test runs in a scratch library: the base folder, the home folder
//! and the config file are all redirected, and nothing outside a temporary
//! folder is read or written. Remotes are local: a port nothing listens on,
//! a local HTTP host, a bare repository on disk, or a made-up https host
//! that a child test process's git fetches from a local repository.

use super::*;
use crate::commands::skills::{self as cmd, AttemptedSource, PendingRemoval, UpdateSkillResult};
use crate::core::auto_round_state::{remember_hold_unlocked, AutomaticAttempt};
use crate::core::baseline::{self, OverwriteReason, PendingOverwrite};
use crate::core::health_report;
use crate::core::skill_auto_updater::run_round_blocking;
use crate::core::skill_update_merge::MergeMode;
use crate::core::{app_state, backup_health, git_credentials, git_fetcher, installer};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, MutexGuard};
use tempfile::{tempdir, TempDir};

#[path = "../../cli/health.rs"]
pub(super) mod health_cli;

mod backup;
mod checks;
mod contacts;
mod legacy;
mod offline;
mod repoint;
mod secrets;
mod states;

const REVISION: &str = "1111111111111111111111111111111111111111";
const OTHER_REVISION: &str = "2222222222222222222222222222222222222222";
const TEAM_URL: &str = "https://git.test/team/skills.git";

// ── a scratch library ──

struct Library {
    _lock: MutexGuard<'static, ()>,
    tmp: TempDir,
    store: SkillStore,
}

impl Drop for Library {
    fn drop(&mut self) {
        central_repo::set_test_config_path_override(None);
        central_repo::set_test_home_dir_override(None);
        central_repo::set_test_base_dir_override(None);
    }
}

fn library() -> Library {
    let lock = central_repo::test_base_dir_lock();
    let tmp = tempdir().unwrap();
    central_repo::set_test_home_dir_override(Some(tmp.path().join("home")));
    central_repo::set_test_config_path_override(Some(tmp.path().join("config.json")));
    central_repo::set_test_base_dir_override(Some(tmp.path().join("library")));
    fs::create_dir_all(central_repo::skills_dir()).unwrap();
    let store = SkillStore::new(&central_repo::db_path()).unwrap();
    Library {
        _lock: lock,
        tmp,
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

/// A git skill from `skills/<id>` of `url` at [`REVISION`], up to date as
/// of time 1.
fn git_skill(id: &str, url: &str) -> SkillRecord {
    SkillRecord {
        id: id.to_string(),
        name: id.to_string(),
        description: None,
        source_type: "git".to_string(),
        source_ref: Some(url.to_string()),
        source_ref_resolved: Some(url.to_string()),
        source_subpath: Some(format!("skills/{id}")),
        source_branch: None,
        source_revision: Some(REVISION.to_string()),
        remote_revision: Some(REVISION.to_string()),
        central_path: central_repo::skills_dir().join(id).display().to_string(),
        content_hash: None,
        enabled: true,
        created_at: 1,
        updated_at: 1,
        status: "ok".to_string(),
        update_status: "up_to_date".to_string(),
        last_checked_at: Some(1),
        last_check_error: None,
    }
}

/// `skill` in the library, with a library copy and a baseline.
fn add(store: &SkillStore, skill: SkillRecord) {
    let dir = PathBuf::from(&skill.central_path);
    write(
        &dir,
        "SKILL.md",
        &format!("---\nname: {}\n---\nv1\n", skill.id),
    );
    baseline::record(&skill.id, REVISION, baseline::Origin::Install, &dir).unwrap();
    store.insert_skill(&skill).unwrap();
}

/// The report `skills-manager-cli --json health [--check]` prints, its
/// JSON, and the code the command exits with.
fn health(store: &SkillStore, check: bool) -> (HealthReport, Value, i32) {
    let rendered = health_cli::run(store, check, true).unwrap();
    let json: Value = serde_json::from_str(&rendered.output).unwrap();
    let exit_code = match rendered.finish() {
        Ok(()) => 0,
        Err(err) => health_cli::exit_code_for(&err),
    };
    (rendered.report, json, exit_code)
}

/// The report as `skills-manager-cli health` prints it, without `--json`.
fn plain(store: &SkillStore) -> String {
    health_cli::run(store, false, false).unwrap().output
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "-c",
            "core.autocrlf=false",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A `file://` URL for `path` on every platform.
fn file_url(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    if path.starts_with('/') {
        format!("file://{path}")
    } else {
        format!("file:///{path}")
    }
}

// ── holds as updates leave them ──

/// An automatic round's update of `id`, held over a local edit at
/// `revision`, as the round remembers it.
fn held_by_a_round(store: &SkillStore, id: &str, revision: &str) {
    let skill = stored(store, id);
    let _attempt = AutomaticAttempt::begin(id);
    let _lock = RepoLock::acquire_foreground("test").unwrap();
    remember_hold_unlocked(&skill, revision, &[]);
}

/// A manual update of `id`, held at [`OTHER_REVISION`] over `removals`
/// (else over one local edit), as `skills update` logs it.
fn held_by_hand(store: &SkillStore, id: &str, removals: &[&str]) {
    let skill = cmd::managed_skill_by_id(store, id).unwrap();
    let held = UpdateSkillResult {
        content_changed: false,
        pending_removals: removals
            .iter()
            .map(|path| PendingRemoval {
                location: "library".to_string(),
                path: path.to_string(),
            })
            .collect(),
        removal_approval: Some("approval".to_string()),
        pending_overwrites: vec![PendingOverwrite {
            location: "library".to_string(),
            path: "notes.md".to_string(),
            local: None,
        }],
        overwrite_reason: Some(OverwriteReason::LocalChanges),
        merge: None,
        attempted: AttemptedSource {
            source_ref: skill.source_ref.clone(),
            revision: Some(OTHER_REVISION.to_string()),
            ..AttemptedSource::default()
        },
        skill,
    };
    cmd::log_update_outcome(store, id, "git", Ok(&held), None);
}

// ── the vocabulary ──

/// The states that need the owner are named and decided as the outcome that
/// leaves a skill in them (sm-2eo.1): a report and an update never differ.
#[test]
fn states_share_the_outcome_vocabulary_and_who_needs_the_owner() {
    for state in SkillState::ALL {
        let name = serde_json::to_value(state).unwrap();
        assert_eq!(name, state.as_str());
        if let Some(outcome) = state.outcome() {
            assert_eq!(serde_json::to_value(outcome).unwrap(), name, "{state:?}");
            assert_eq!(state.needs_owner(), outcome.needs_owner(), "{state:?}");
        }
    }
    let owner: Vec<&str> = SkillState::ALL
        .iter()
        .filter(|state| state.needs_owner())
        .map(|state| state.as_str())
        .collect();
    assert_eq!(
        owner,
        [
            "held_removals",
            "held_overwrites",
            "held_merge_conflict",
            "held_back",
            "source_gone",
            "source_unreachable",
            "failed"
        ]
    );
}

// ── health --json ──

#[test]
fn a_library_with_nothing_wrong_exits_zero() {
    let lib = library();
    let store = &lib.store;
    add(store, git_skill("a", TEAM_URL));
    add(store, git_skill("b", TEAM_URL));
    add(
        store,
        SkillRecord {
            update_status: "update_available".to_string(),
            remote_revision: Some(OTHER_REVISION.to_string()),
            ..git_skill("newer", TEAM_URL)
        },
    );
    add(store, git_skill("pinned", TEAM_URL));
    pinning::pin(store, "pinned", None).unwrap();
    let source = lib.tmp.path().join("source");
    write(&source, "SKILL.md", "---\nname: local\n---\n");
    add(
        store,
        SkillRecord {
            source_type: "local".to_string(),
            source_ref: Some(source.display().to_string()),
            source_ref_resolved: None,
            source_subpath: None,
            ..git_skill("local", TEAM_URL)
        },
    );
    add(
        store,
        SkillRecord {
            source_type: "well-known".to_string(),
            update_status: "unknown".to_string(),
            ..git_skill("website", "https://site.test/.well-known/skills")
        },
    );

    let (report, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 0);
    assert_eq!(
        (&json["needs_owner"], &json["checked"]),
        (&json!(false), &json!(false))
    );
    let updates = &json["updates"];
    assert_eq!(
        (&updates["total"], &updates["needs_owner"]),
        (&json!(6), &json!(0))
    );
    assert_eq!(updates["groups"], json!([]));
    let counts = updates["counts"].as_object().unwrap();
    assert_eq!(counts.len(), SkillState::ALL.len(), "every state is listed");
    for (state, count) in [
        ("up_to_date", 3),
        ("update_available", 1),
        ("pinned", 1),
        ("skipped", 1),
        ("failed", 0),
    ] {
        assert_eq!(counts[state], count, "{state}");
    }

    // No backup is set up: nothing for the owner to do about it.
    let backup = &json["backup"];
    assert_eq!(
        (&backup["configured"], &backup["needs_owner"]),
        (&json!(false), &json!(false))
    );
    assert_eq!(backup["actions"], json!(["open_backup"]));

    assert_eq!(report.remotes.len(), 1);
    let source_remote = &report.remotes[0];
    assert_eq!(
        (
            source_remote.scope,
            source_remote.url.as_str(),
            source_remote.skill_count
        ),
        (ContactScope::Source, "https://git.test/team/skills", 4)
    );
    assert_eq!(source_remote.last_successful_contact, None);

    let rounds = &json["automatic_rounds"];
    assert_eq!(rounds["enabled"], false);
    assert!(rounds["last_round"].is_null() && rounds["next_due_at"].is_null());

    let text = plain(store);
    assert!(
        text.starts_with("Health: nothing needs the owner\nFrom: recorded state, no network"),
        "{text}"
    );
}

#[test]
fn held_skills_need_the_owner_with_the_hold_each_is_in() {
    let lib = library();
    let store = &lib.store;
    for id in ["automatic", "removals", "pruned", "fine"] {
        add(store, git_skill(id, TEAM_URL));
    }
    held_by_a_round(store, "automatic", OTHER_REVISION);
    held_by_hand(store, "removals", &["mine.md"]);
    held_by_hand(store, "pruned", &[]);
    // The row that said how "pruned" is held is no longer kept: the hold
    // still says it.
    store
        .conn
        .lock()
        .unwrap()
        .execute("DELETE FROM audit_log WHERE skill_id = 'pruned'", [])
        .unwrap();

    let (report, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    assert!(report.needs_owner);
    assert_eq!(report.updates.needs_owner, 3);
    assert_eq!(json["updates"]["counts"]["up_to_date"], 1);
    let groups: Vec<(&str, Vec<&str>)> = report
        .updates
        .groups
        .iter()
        .map(|group| {
            let skills = group.skills.iter().map(|skill| skill.id.as_str()).collect();
            (group.cause.as_str(), skills)
        })
        .collect();
    assert_eq!(
        groups,
        [
            ("held_removals", vec!["removals"]),
            ("held_overwrites", vec!["automatic", "pruned"]),
        ]
    );
    for group in json["updates"]["groups"].as_array().unwrap() {
        assert_eq!(
            group["actions"],
            json!(["retry", "point_at_another_source", "keep_local", "pin"])
        );
        assert!(group["error"].is_null());
        assert_eq!(group["repository"]["url"], "https://git.test/team/skills");
    }

    // A round's hold says so, with the revision it waits to see move.
    let automatic = &report.updates.groups[1];
    let hold = automatic.skills[0].hold.as_ref().unwrap();
    assert!(hold.automatic && hold.held_at.is_some());
    assert_eq!(hold.remote_revision.as_deref(), Some(OTHER_REVISION));
    assert_eq!(automatic.since, hold.held_at);
    let manual = report.updates.groups[0].skills[0].hold.as_ref().unwrap();
    assert!(!manual.automatic);
    assert!(!automatic.skills[1].hold.as_ref().unwrap().automatic);

    let text = plain(store);
    for line in [
        "Health: needs the owner (2 group(s) of skills)\n",
        "\n  ! held_overwrites: 2 skill(s) from https://git.test/team/skills, since ",
        "\n    - automatic (automatic); held by an automatic round at 222222222222\n",
        "\n    Actions: retry, point_at_another_source, keep_local, pin\n",
    ] {
        assert!(text.contains(line), "{line:?} in {text}");
    }
}

#[test]
fn several_skills_from_one_unreachable_repository_are_one_group_with_its_error_once() {
    let lib = library();
    let store = &lib.store;
    let url = "https://sm-login:sm-secret@git.test/team/skills.git";
    let error = "fatal: unable to access 'https://sm-login:sm-secret@git.test/team/skills.git/': \
                 Could not resolve host: git.test";
    let unreachable = |id: &str, checked_at: i64| SkillRecord {
        update_status: "source_unreachable".to_string(),
        last_checked_at: Some(checked_at),
        last_check_error: Some(error.to_string()),
        ..git_skill(id, url)
    };
    for (id, checked_at) in [("one", 3_000), ("two", 1_000), ("three", 2_000)] {
        add(store, unreachable(id, checked_at));
    }
    // A pin is the owner's answer already: it is shown beside its state, not
    // in the group.
    add(store, unreachable("pinned", 500));
    pinning::pin(store, "pinned", None).unwrap();
    add(
        store,
        SkillRecord {
            update_status: "source_gone".to_string(),
            last_check_error: Some(
                "fatal: repository 'https://gone.test/o/r.git/' not found".to_string(),
            ),
            ..git_skill("gone", "https://gone.test/o/r.git")
        },
    );
    auto_round_state::note_remote_failure(url, error);

    let (report, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    let causes: Vec<SkillState> = report
        .updates
        .groups
        .iter()
        .map(|group| group.cause)
        .collect();
    assert_eq!(
        causes,
        [SkillState::SourceGone, SkillState::SourceUnreachable]
    );
    let group = &report.updates.groups[1];
    let repository = group.repository.as_ref().unwrap();
    assert_eq!(repository.url, "https://git.test/team/skills");
    assert!(
        group
            .id
            .starts_with(&format!("source_unreachable:{}:", repository.key)),
        "{}",
        group.id
    );
    let names: Vec<&str> = group
        .skills
        .iter()
        .map(|skill| skill.name.as_str())
        .collect();
    assert_eq!(names, ["one", "three", "two"]);
    let stated = group.error.as_deref().unwrap();
    assert!(
        stated.contains("Could not resolve host: git.test"),
        "{stated}"
    );
    assert!(
        json["updates"]["groups"][1]["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|skill| skill.get("error").is_none()),
        "the error is stated once"
    );
    assert_eq!(group.since, None);
    assert_eq!(group.last_checked_at, rfc3339_from_millis(3_000));
    assert!(group.next_retry_at.is_some(), "automatic reads wait");
    let pinned = &report.updates.pinned_in_source_state;
    assert_eq!(
        pinned
            .iter()
            .map(|skill| (skill.id.as_str(), skill.source_state))
            .collect::<Vec<_>>(),
        [("pinned", SkillState::SourceUnreachable)]
    );

    let source = report
        .remotes
        .iter()
        .find(|remote| remote.key == repository.key)
        .unwrap();
    assert_eq!((source.skill_count, source.consecutive_failures), (4, 1));
    assert!(source.retry_after.is_some());
    assert_eq!(json["automatic_rounds"]["repositories_backing_off"], 1);

    let text = plain(store);
    assert_eq!(text.matches("Could not resolve host").count(), 1, "{text}");
    assert!(
        text.contains(
            "\n  ! source_unreachable: 3 skill(s) from https://git.test/team/skills, last checked "
        ),
        "{text}"
    );
    assert!(
        text.contains("\n  Pinned beside source_unreachable: pinned"),
        "{text}"
    );
    for shown in [json.to_string(), text] {
        assert!(
            !shown.contains("sm-secret") && !shown.contains("sm-login"),
            "{shown}"
        );
    }
}

#[test]
fn a_failed_backup_push_needs_the_owner_until_a_push_succeeds() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    let dir = central_repo::skills_dir();
    let remote = lib.tmp.path().join("remote.git");
    let moved = lib.tmp.path().join("moved.git");
    git(
        lib.tmp.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();
    git_backup::set_remote_unlocked(&dir, &file_url(&remote)).unwrap();

    // A push that goes through is the backup remote's last contact, kept
    // where pushes happen.
    git_backup::push(&dir).unwrap();
    let (report, _, exit_code) = health(store, false);
    assert_eq!(exit_code, 0);
    assert_eq!(report.backup.commits_waiting, Some(0));
    let pushed_at = report.remotes[0].last_successful_contact.clone();
    assert!(pushed_at.is_some());
    let base = central_repo::base_dir();
    assert!(
        remote_contacts::last_success(&base, ContactScope::Backup, &file_url(&remote)).is_some()
    );

    // A new commit, and the remote is gone: the push fails.
    write(&dir, "notes.md", "a change\n");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-qm", "a change"]);
    fs::rename(&remote, &moved).unwrap();
    git_backup::push(&dir).unwrap_err();

    let (report, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    assert!(report.needs_owner && report.updates.groups.is_empty());
    let backup = &report.backup;
    assert!(backup.configured && backup.needs_owner);
    assert_eq!(backup.status, "push_failed");
    assert_eq!(backup.consecutive_push_failures, 1);
    assert_eq!(backup.commits_waiting, Some(1));
    assert!(backup.last_error.is_some() && backup.last_failed_push.is_some());
    assert!(backup.last_successful_push.is_some());
    assert_eq!(backup.credential_source, Some(CredentialSource::None));
    assert_eq!(backup.last_contact_succeeded, Some(false));
    assert_eq!(json["backup"]["credential_source"], "none");
    assert_eq!(json["backup"]["actions"], json!(["open_backup"]));
    let backup_remote = &report.remotes[0];
    assert_eq!(backup_remote.scope, ContactScope::Backup);
    assert_eq!(backup_remote.last_successful_contact, pushed_at);
    // The failures are origin's as a whole, told on the backup card only.
    assert_eq!(backup_remote.consecutive_failures, 0);
    let text = plain(store);
    for line in [
        "Health: needs the owner (the backup)\n",
        "\nBackup: push_failed — needs the owner\n",
        "\n  Commits waiting: 1\n  Last contact credential: none, failed\n  \
         Credential order: stored token first, then the credential helpers\n  Error: ",
    ] {
        assert!(text.contains(line), "{line:?} in {text}");
    }

    // The remote is back and the push goes through: nothing needs the owner.
    fs::rename(&moved, &remote).unwrap();
    git_backup::push(&dir).unwrap();
    let (report, _, exit_code) = health(store, false);
    assert_eq!(exit_code, 0);
    assert!(!report.backup.needs_owner);
    assert_eq!(report.backup.commits_waiting, Some(0));
}

#[test]
fn a_library_that_cannot_be_opened_exits_one() {
    let lib = library();
    let root = lib.tmp.path().join("checkout");
    fs::create_dir_all(&root).unwrap();
    // A folder stands where the checkout's database would be.
    let base = central_repo::external_base_dir(&dunce::canonicalize(&root).unwrap());
    assert!(
        base.starts_with(lib.tmp.path()),
        "nothing outside the scratch folder"
    );
    fs::create_dir_all(base.join("skills-manager.db")).unwrap();

    // What `skills-manager-cli --skills-root <root> health` opens first.
    let err = app_state::initialize_external_cli_store(&root)
        .map(drop)
        .expect_err("the database cannot be opened");
    assert_eq!(health_cli::exit_code_for(&err), 1);
}

// ── no network unless asked ──

/// A local HTTP host that hides every repository, and counts the
/// connections it is sent.
struct CountingHost {
    address: String,
    connections: Arc<AtomicUsize>,
}

impl CountingHost {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = connections.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counted.fetch_add(1, Ordering::SeqCst);
                read_request(&mut stream);
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        Self {
            address,
            connections,
        }
    }

    fn url(&self, repository: &str) -> String {
        format!("http://{}/owner/{repository}.git", self.address)
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

/// A request, read to its end: closing a connection with part of a request
/// unread resets it, and the client then sees no answer.
fn read_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 8192];
    let body_starts = |request: &[u8]| {
        request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|end| end + 4)
    };
    while body_starts(&request).is_none() {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return request,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    let start = body_starts(&request).unwrap();
    let headers = String::from_utf8_lossy(&request[..start]).to_ascii_lowercase();
    let length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while request.len() < start + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    request
}

#[test]
fn the_report_asks_no_remote_anything_unless_told_to_check_first() {
    git_credentials::use_mock_keyring();
    let lib = library();
    let store = &lib.store;
    let host = CountingHost::start();
    add(store, git_skill("a", &host.url("skills")));
    add(store, git_skill("b", &host.url("skills")));
    let dir = central_repo::skills_dir();
    git_backup::init_repo_unlocked(&dir, "Test Device").unwrap();
    git_backup::set_remote_unlocked(&dir, &host.url("backup")).unwrap();

    let before = host.connections();
    for _ in 0..2 {
        let (report, _, _) = health(store, false);
        assert!(!report.checked);
        plain(store);
    }
    assert_eq!(
        host.connections(),
        before,
        "a report from the record made a connection"
    );

    let (report, _, _) = health(store, true);
    assert!(report.checked);
    assert!(host.connections() > before, "a check asks the remotes");
}

// ── --skills-root ──

#[test]
fn skills_root_reports_that_librarys_skills_holds_rounds_and_contacts() {
    let lib = library();
    // The default library needs the owner; the checkout is reported alone.
    add(
        &lib.store,
        SkillRecord {
            update_status: "source_gone".to_string(),
            ..git_skill("elsewhere", TEAM_URL)
        },
    );
    let default_base = central_repo::base_dir();

    // What `skills-manager-cli --skills-root <root> health` opens.
    let root = lib.tmp.path().join("checkout");
    let store = app_state::initialize_external_cli_store(&root).unwrap();
    let base = central_repo::base_dir();
    assert_ne!(base, default_base);
    assert!(
        base.starts_with(lib.tmp.path()),
        "nothing outside the scratch folder"
    );
    let source = "https://checkout.test/team/skills.git";
    add(&store, git_skill("held", source));
    add(&store, git_skill("fine", source));
    held_by_a_round(&store, "held", OTHER_REVISION);
    remote_contacts::note_source_success(source, Some(CredentialSource::CredentialHelper));
    auto_round_state::note_remote_failure(source, "Could not resolve host: checkout.test");
    let counts = RoundCounts {
        checked: 2,
        held_back: 1,
        source_unreachable: 1,
        ..RoundCounts::default()
    };
    auto_round_state::finish_round(&store.get_all_skills().unwrap(), counts, None);

    let (report, json, exit_code) = health(&store, false);
    assert_eq!(exit_code, 3);
    assert_eq!(report.updates.total, 2);
    let held = &report.updates.groups[0];
    assert_eq!(
        (held.cause, held.skills[0].id.as_str()),
        (SkillState::HeldOverwrites, "held")
    );
    let remote = &report.remotes[0];
    assert_eq!(
        (remote.url.as_str(), remote.skill_count),
        ("https://checkout.test/team/skills", 2)
    );
    assert!(remote.last_successful_contact.is_some());
    assert_eq!(
        remote.credential_source,
        Some(CredentialSource::CredentialHelper)
    );
    assert_eq!(remote.consecutive_failures, 1);
    let round = &json["automatic_rounds"]["last_round"]["counts"];
    assert_eq!(
        (&round["checked"], &round["held_back"]),
        (&json!(2), &json!(1))
    );
    assert_eq!(json["automatic_rounds"]["repositories_backing_off"], 1);

    // Nothing about the checkout went into the default library's files.
    for file in ["fork-auto-round.json", "fork-remote-contacts.json"] {
        assert!(base.join(file).exists(), "{file}");
        assert!(!default_base.join(file).exists(), "{file}");
    }
}

// ── the last successful contact ──

/// `payload` as a git pkt-line.
fn pkt_line(payload: &str) -> String {
    format!("{:04x}{payload}", payload.len() + 4)
}

/// A smart HTTP ref advertisement of a repository whose `main`, its default
/// branch, is at [`REVISION`].
fn advertisement() -> Vec<u8> {
    let capabilities = "multi_ack_detailed no-done side-band-64k shallow filter";
    let refs: String = [
        format!("{REVISION} HEAD\0{capabilities}\n"),
        format!("{REVISION} refs/heads/main\n"),
    ]
    .iter()
    .map(|line| pkt_line(line))
    .collect();
    let body = format!("{}0000{refs}0000", pkt_line("# service=git-upload-pack\n"));
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// A local HTTP host that answers every request with [`advertisement`].
fn advertising_host() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/owner/skills.git", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            read_request(&mut stream);
            let _ = stream.write_all(&advertisement());
        }
    });
    url
}

#[test]
fn a_source_read_that_succeeds_is_kept_as_the_remotes_last_contact_without_secrets() {
    let lib = library();
    let store = &lib.store;
    let host = advertising_host();
    let url = host.replace("http://", "http://sm-login:sm-secret@");
    add(store, git_skill("a", &url));
    let base = central_repo::base_dir();
    assert_eq!(
        remote_contacts::last_success(&base, ContactScope::Source, &url),
        None
    );

    let checked = cmd::check_skill_update_internal(store, "a", true, None).unwrap();
    assert_eq!(checked.update_status, "up_to_date");

    let contact = remote_contacts::last_success(&base, ContactScope::Source, &url).unwrap();
    let (report, json, _) = health(store, false);
    let remote = &report.remotes[0];
    assert_eq!(remote.url, host.trim_end_matches(".git"));
    assert_eq!(
        remote.last_successful_contact.as_deref(),
        Some(contact.at.as_str())
    );
    let kept = fs::read_to_string(base.join("fork-remote-contacts.json")).unwrap();
    for shown in [kept, json.to_string(), plain(store)] {
        assert!(
            !shown.contains("sm-secret") && !shown.contains("sm-login"),
            "{shown}"
        );
    }
}

// ── end to end, against a real upstream in a child process ──

const PROBE_ENV: &str = "SKILLS_MANAGER_HEALTH_PROBE";
const FAKE_HOST: &str = "https://health-report-test.invalid/";

/// Run the ignored test `probe` of this module in a child process with a new
/// temporary folder, whose git fetches [`FAKE_HOST`] from that folder:
/// updates refuse `file://` URLs. Nothing leaves the machine.
fn run_probe(probe: &str) {
    let root = tempdir().unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::{probe}"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROBE_ENV, root.path())
        .env("GIT_CONFIG_COUNT", "2")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}/.insteadOf", file_url(root.path())),
        )
        .env("GIT_CONFIG_VALUE_0", FAKE_HOST)
        .env("GIT_CONFIG_KEY_1", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_1", "false")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit(dir: &Path, rel: &str, body: &str) -> String {
    write(dir, rel, body);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", rel]);
    git(dir, &["rev-parse", "HEAD"])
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

/// The epic's end-to-end invariant (sm-2eo): an update held over a local
/// edit is a hold everywhere. `skills update --all` reports it held and
/// exits 3, the audit log keeps it as a hold, the health report needs the
/// owner, and automatic rounds leave the skill alone at that revision, from
/// the first round on.
#[test]
fn a_held_update_is_a_hold_in_the_cli_the_audit_log_the_report_and_the_rounds() {
    run_probe("held_update_probe");
}

#[test]
#[ignore = "run by a_held_update_is_a_hold_in_the_cli_the_audit_log_the_report_and_the_rounds in a child process"]
fn held_update_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
    let lib = library();
    let store = &lib.store;
    let up = root.join("up");
    write(&up, ".gitattributes", "* -text\n");
    write(&up, "skills/a/SKILL.md", "---\nname: a\n---\nv1\n");
    git(&up, &["init", "-q", "-b", "main"]);
    git(&up, &["config", "uploadpack.allowFilter", "true"]);
    let first = commit(&up, "skills/a/notes.md", "notes v1\n");
    let url = format!("{FAKE_HOST}up");
    let a = install(store, &url, "skills/a", &first);
    let library_copy = PathBuf::from(stored(store, &a).central_path);
    write(&library_copy, "SKILL.md", "---\nname: a\n---\nmine\n");
    store.set_setting("auto_update_apply", "on").unwrap();
    let second = commit(&up, "skills/a/notes.md", "notes v2\n");

    // `skills update --all` updates each skill this way, and exits 3 when an
    // outcome needs the owner.
    let result = cmd::update_git_skill_with(store, &a, None, None, None, MergeMode::Never).unwrap();
    let outcome = UpdateOutcome::from_git_update(&result);
    assert_eq!(outcome, UpdateOutcome::HeldOverwrites);
    assert!(outcome.needs_owner());
    assert!(fs::read_to_string(library_copy.join("SKILL.md"))
        .unwrap()
        .contains("mine"));

    // The contact the update made is kept for its source.
    let base = central_repo::base_dir();
    assert!(remote_contacts::last_success(&base, ContactScope::Source, &url).is_some());

    // The audit log keeps a hold, naming the revision it holds at.
    assert_eq!(
        audit_policy::active_holds(store).unwrap().get(&a),
        Some(&Some(UpdateOutcome::HeldOverwrites))
    );
    let detail: String = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT detail FROM audit_log WHERE skill_id = ?1 AND action = 'update' \
             ORDER BY id DESC LIMIT 1",
            [&a],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        detail.contains("held_overwrites") && detail.contains(&second[..12]),
        "{detail}"
    );

    // The report needs the owner for it, and `health` exits 3.
    let (report, _, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    let group = &report.updates.groups[0];
    assert_eq!(
        (group.cause, group.skills[0].id.as_str()),
        (SkillState::HeldOverwrites, a.as_str())
    );
    let hold = group.skills[0].hold.as_ref().unwrap();
    assert!(!hold.automatic);
    assert_eq!(hold.remote_revision.as_deref(), Some(second.as_str()));

    // Rounds pass over the skill a manual update held, from the first round
    // on, until its remote, its library copy or its baseline moves.
    let remembered = auto_round_state::auto_hold(&a).unwrap();
    assert!(remembered.manual);
    assert_eq!(remembered.remote_revision, second);
    for _ in 0..2 {
        let round = run_round_blocking(store).unwrap();
        assert_eq!(
            (round.held_back, round.skipped_held, round.updated),
            (0, 1, 0),
            "{round:?}"
        );
        assert_eq!(auto_round_state::auto_hold(&a), Some(remembered.clone()));
    }

    let (report, json, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    let hold = report.updates.groups[0].skills[0].hold.as_ref().unwrap();
    assert!(!hold.automatic);
    assert_eq!(hold.remote_revision.as_deref(), Some(second.as_str()));
    assert_eq!(
        json["automatic_rounds"]["last_round"]["counts"]["skipped_held"],
        1
    );
}

/// A named update that merges a local edit and holds over the conflict is
/// a hold the rounds pass over too, from the first round on: they never
/// stage their own update over the merge that waits for the owner. Aborting
/// the merge ends that hold, and the next round tries the update again.
#[test]
fn a_named_update_held_over_a_merge_conflict_is_passed_over_by_the_rounds() {
    run_probe("held_merge_probe");
}

#[test]
#[ignore = "run by a_named_update_held_over_a_merge_conflict_is_passed_over_by_the_rounds in a child process"]
fn held_merge_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
    let lib = library();
    let store = &lib.store;
    let up = root.join("up");
    write(&up, ".gitattributes", "* -text\n");
    write(&up, "skills/a/SKILL.md", "---\nname: a\n---\nv1\n");
    git(&up, &["init", "-q", "-b", "main"]);
    git(&up, &["config", "uploadpack.allowFilter", "true"]);
    let first = commit(&up, "skills/a/notes.md", "one\ntwo\nthree\n");
    let url = format!("{FAKE_HOST}up");
    let a = install(store, &url, "skills/a", &first);
    let library_copy = PathBuf::from(stored(store, &a).central_path);
    write(&library_copy, "notes.md", "one\nMINE\nthree\n");
    store.set_setting("auto_update_apply", "on").unwrap();
    let second = commit(&up, "skills/a/notes.md", "one\nTHEIRS\nthree\n");

    let result =
        cmd::update_git_skill_with(store, &a, None, None, None, MergeMode::WhenLocallyChanged)
            .unwrap();
    assert_eq!(
        UpdateOutcome::from_git_update(&result),
        UpdateOutcome::HeldMergeConflict
    );
    let held_merge = || skill_update_merge::pending::load(&a).unwrap();
    assert_eq!(held_merge().unwrap().target_revision, second);

    let round = run_round_blocking(store).unwrap();
    assert_eq!(
        (round.held_back, round.skipped_held, round.updated),
        (0, 1, 0),
        "{round:?}"
    );
    assert_eq!(held_merge().unwrap().target_revision, second);
    assert_eq!(
        fs::read_to_string(library_copy.join("notes.md")).unwrap(),
        "one\nMINE\nthree\n"
    );
    let remembered = auto_round_state::auto_hold(&a).unwrap();
    assert!(remembered.manual);
    assert_eq!(
        (remembered.outcome, remembered.remote_revision.as_str()),
        (UpdateOutcome::HeldMergeConflict, second.as_str())
    );
    let (report, _, exit_code) = health(store, false);
    assert_eq!(exit_code, 3);
    assert_eq!(
        report.updates.groups[0].cause,
        SkillState::HeldMergeConflict
    );

    let aborted = crate::commands::skill_update_merge::abort_merge(store, &stored(store, &a));
    assert!(aborted.unwrap().aborted);
    assert_eq!(auto_round_state::auto_hold(&a), None);
    let (report, _, _) = health(store, false);
    assert!(
        report
            .updates
            .groups
            .iter()
            .all(|group| group.cause != SkillState::HeldMergeConflict),
        "{:?}",
        report.updates.groups
    );
    let round = run_round_blocking(store).unwrap();
    assert_eq!((round.held_back, round.skipped_held), (1, 0), "{round:?}");
}
