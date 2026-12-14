//! Automatic rounds skip what cannot have changed (sm-2eo.3): a skill held
//! at the remote revision its last automatic update was held at, and the
//! skills of a repository that could not be reached.
//!
//! A repository that only needs to answer a remote read is a local HTTP
//! host that answers with a fixed reply: a ref advertisement, a status that
//! hides the repository (unreachable), or a server error. It counts the
//! requests it gets, so a test sees every transport attempt.
//!
//! Updates refuse `file://` URLs, so the scenarios that need to clone a real
//! upstream run in a child test process whose git is told, through
//! `GIT_CONFIG_*` in the child's environment only, to fetch a made-up https
//! host from a local repository (as in `core::source_state`). Nothing leaves
//! the machine.

use super::*;
use crate::commands::skills as cmd;
use crate::core::merge::resolve::ResolveAction;
use crate::core::skill_auto_updater::run_round_blocking;
use crate::core::skill_update_merge::MergeMode;
use crate::core::watched_upstreams::{self, NewWatch};
use crate::core::{baseline, installer};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, MutexGuard};
use tempfile::{tempdir, TempDir};

const REVISION: &str = "1111111111111111111111111111111111111111";
const OTHER_REVISION: &str = "2222222222222222222222222222222222222222";
const HOUR_MS: i64 = 60 * 60 * 1000;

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

fn git_skill(id: &str, url: &str) -> SkillRecord {
    SkillRecord {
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

/// `skill` with a library copy and a baseline.
fn installed(store: &SkillStore, skill: SkillRecord) {
    let dir = central_repo::skills_dir().join(&skill.id);
    write(
        &dir,
        "SKILL.md",
        &format!("---\nname: {}\n---\nv1\n", skill.id),
    );
    baseline::record(&skill.id, REVISION, baseline::Origin::Install, &dir).unwrap();
    store.insert_skill(&skill).unwrap();
}

/// A git skill from `skills/a` of `url` at [`REVISION`], last checked at
/// time 1.
fn installed_from(store: &SkillStore, id: &str, url: &str) {
    installed(store, git_skill(id, url));
}

/// A repository on a local port nothing listens on, so the connection is
/// refused.
fn closed_port_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}/owner/skills.git")
}

/// A local HTTP host for one repository. It answers every request with
/// what it was last told to, and counts the requests.
struct Host {
    url: String,
    requests: Arc<AtomicUsize>,
    reply: Arc<Mutex<Vec<u8>>>,
}

impl Host {
    fn answering(reply: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/owner/skills.git", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let reply = Arc::new(Mutex::new(reply));
        let (counted, replying) = (requests.clone(), reply.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut request = [0u8; 8192];
                let _ = stream.read(&mut request);
                counted.fetch_add(1, Ordering::SeqCst);
                let reply = replying.lock().unwrap().clone();
                let _ = stream.write_all(&reply);
            }
        });
        Self {
            url,
            requests,
            reply,
        }
    }

    fn answer(&self, reply: Vec<u8>) {
        *self.reply.lock().unwrap() = reply;
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    /// How many requests one remote read sends it. Call it before anything
    /// is on record about repositories: what the read notes is dropped.
    fn requests_per_read(&self) -> usize {
        let before = self.requests();
        let _ = git_fetcher::resolve_remote_revision(&self.url, None, None);
        let _ = fs::remove_file(state_path());
        self.requests() - before
    }
}

/// An HTTP answer with no body.
fn status(line: &str) -> Vec<u8> {
    format!("HTTP/1.1 {line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

/// A host's "not found", which hides whether the repository exists:
/// unreachable (sm-2eo.4).
fn hidden() -> Vec<u8> {
    status("404 Not Found")
}

/// A smart HTTP ref advertisement of a repository whose `main`, its default
/// branch, is at [`REVISION`]. Enough for `ls-remote`.
fn advertisement() -> Vec<u8> {
    let pkt = |payload: &str| format!("{:04x}{payload}", payload.len() + 4);
    let body = format!(
        "{}0000{}{}0000",
        pkt("# service=git-upload-pack\n"),
        pkt(&format!("{REVISION} HEAD\0multi_ack\n")),
        pkt(&format!("{REVISION} refs/heads/main\n")),
    );
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// What rounds know about the repository at `url`.
fn reachability(url: &str) -> Option<RepositoryReachability> {
    let key = repository_for_url(url).key;
    repositories().into_iter().find(|entry| entry.key == key)
}

/// The repository at `url`'s failures in a row, and its wait in hours.
fn backoff(url: &str) -> (u32, i64) {
    let entry = reachability(url).expect("the repository failed");
    let wait = entry.retry_after.unwrap() - entry.last_failure_at.unwrap();
    (entry.consecutive_failures, wait / HOUR_MS)
}

/// `failures` failures in a row of the repository at `url`, the last one now.
fn plant_failures(url: &str, failures: u32) {
    let repository = repository_for_url(url);
    let now = now_ms();
    let mut state = load_state();
    state
        .repositories
        .retain(|entry| entry.key != repository.key);
    state.repositories.push(RepositoryReachability {
        key: repository.key,
        display_url: repository.display_url,
        consecutive_failures: failures,
        last_failure_at: Some(now),
        retry_after: Some(now + millis(wait_after(failures))),
        last_success_at: None,
    });
    save_state(&state).unwrap();
}

/// End every backoff wait, as if its time had passed.
fn end_waits() {
    let mut state = load_state();
    for entry in &mut state.repositories {
        if entry.retry_after.is_some() {
            entry.retry_after = entry.last_failure_at;
        }
    }
    save_state(&state).unwrap();
}

/// A hold as a round leaves it for `skill_id` as stored now.
fn plant_hold(store: &SkillStore, skill_id: &str, remote_revision: &str) {
    let skill = stored(store, skill_id);
    let hold = AutoHold {
        remote_revision: remote_revision.to_string(),
        outcome: UpdateOutcome::HeldOverwrites,
        held_at: 1,
        source_key: source_key(&skill).unwrap(),
        installed_revision: skill.source_revision,
    };
    fork_files::write(ForkConcern::AutoHold, skill_id, &hold).unwrap();
}

/// What a held update saves for `skill_id`: one answer, waiting at
/// `remote_revision`.
fn save_held_answer(store: &SkillStore, skill_id: &str, remote_revision: &str) {
    let _lock = RepoLock::acquire_foreground("test").unwrap();
    generation::advance(store, skill_id).unwrap();
    store
        .update_skill_check_state(skill_id, Some(remote_revision), "update_available", None)
        .unwrap();
}

// ── the backoff schedule ──

#[test]
fn the_wait_doubles_after_each_failure_up_to_a_day() {
    let hours = |failures| wait_after(failures).as_secs() / 3600;
    assert_eq!(
        (1..=7).map(hours).collect::<Vec<_>>(),
        [1, 2, 4, 8, 16, 24, 24]
    );
    assert_eq!(wait_after(u32::MAX), MAX_WAIT);
}

#[test]
fn a_repository_that_fails_is_asked_again_after_a_growing_wait_and_a_success_resets_it() {
    let repository = repository_for_url("https://example.test/owner/skills");
    let key = repository.key.as_str();
    let mut state = RoundState::default();
    let mut now = 1_000;
    let mut waits = Vec::new();
    for _ in 0..7 {
        state.record_failure(&repository, now);
        let retry_after = state.entry(key).unwrap().retry_after.unwrap();
        assert!(state.is_waiting(key, retry_after - 1));
        assert!(!state.is_waiting(key, retry_after));
        // A read someone asked for during the wait does not lengthen it.
        state.record_failure(&repository, retry_after - 1);
        assert_eq!(state.entry(key).unwrap().retry_after, Some(retry_after));
        waits.push((retry_after - now) / HOUR_MS);
        now = retry_after;
    }
    assert_eq!(waits, [1, 2, 4, 8, 16, 24, 24]);
    assert_eq!(state.entry(key).unwrap().consecutive_failures, 7);
    assert!(!state.is_waiting(
        &repository_for_url("https://example.test/owner/other").key,
        now
    ));

    assert!(state.record_success(key, now));
    let entry = state.entry(key).unwrap();
    assert_eq!(
        (
            entry.consecutive_failures,
            entry.retry_after,
            entry.last_success_at
        ),
        (0, None, Some(now))
    );
    state.record_failure(&repository, now);
    let entry = state.entry(key).unwrap();
    assert_eq!(
        (entry.consecutive_failures, entry.retry_after),
        (1, Some(now + HOUR_MS))
    );
    // A repository that never failed has nothing to note.
    assert!(!RoundState::default().record_success(key, now));
}

#[test]
fn repositories_are_told_apart_by_route_and_named_without_credentials() {
    let _repo = test_repo();
    let key = |url| repository_for_url(url).key;
    let shown = |url| repository_for_url(url).display_url;
    assert_eq!(
        shown("https://reader:s3cret@example.test/owner/skills.git?ref=main#readme"),
        "https://example.test/owner/skills"
    );
    for url in [
        "https://example.test/owner/skills/",
        "https://example.test/owner/skills.git",
        "https://reader:s3cret@example.test/owner/skills",
    ] {
        assert_eq!(key(url), key("https://example.test/owner/skills"), "{url}");
    }
    // Two SSH users on one host, and two routes on one gateway, look alike
    // once shown, and are different repositories.
    assert_ne!(
        key("git@host.test:owner/skills.git"),
        key("deploy@host.test:owner/skills.git")
    );
    assert_eq!(
        shown("deploy@host.test:owner/skills.git"),
        "host.test:owner/skills"
    );
    assert_ne!(
        key("https://gw.test/r?repo=a"),
        key("https://gw.test/r?repo=b")
    );
    assert_eq!(shown("https://gw.test/r?repo=a"), "https://gw.test/r");

    let local = SkillRecord {
        source_type: "local".to_string(),
        ..git_skill("b", "/skills/b")
    };
    assert_eq!(repository_of(&local), None);
}

// ── repository backoff in rounds ──

/// Without backoff, each of the three skills asked the repository in every
/// round. Each attempt records a check, so the skills checked since time 1
/// are the attempts.
#[test]
fn several_skills_from_one_unreachable_repository_cost_one_attempt_a_round() {
    let repo = test_repo();
    let url = closed_port_url().replace("http://", "http://reader:s3cret@");
    let ids = ["a", "b", "c"];
    for id in ids {
        installed_from(&repo.store, id, &url);
    }
    repo.store.set_setting("auto_update_apply", "on").unwrap();
    repo.store
        .set_setting("auto_update_check_interval", "1h")
        .unwrap();
    let attempts = || {
        ids.iter()
            .filter(|id| stored(&repo.store, id).last_checked_at != Some(1))
            .count()
    };

    let first = run_round_blocking(&repo.store).unwrap();
    assert_eq!(attempts(), 1);
    assert_eq!(
        (
            first.checked,
            first.source_unreachable,
            first.skipped_backoff
        ),
        (1, 1, 2)
    );
    assert_eq!(backoff(&url), (1, 1));
    assert_eq!(
        reachability(&url).unwrap().display_url,
        url.replace("reader:s3cret@", "").replace(".git", "")
    );
    let saved = fs::read_to_string(state_path()).unwrap();
    assert!(
        !saved.contains("s3cret") && !saved.contains("reader"),
        "{saved}"
    );

    // Within the wait, the repository is asked nothing.
    let second = run_round_blocking(&repo.store).unwrap();
    assert_eq!(attempts(), 1);
    assert_eq!(
        (
            second.checked,
            second.source_unreachable,
            second.skipped_backoff,
            second.probed
        ),
        (0, 0, 2, 0)
    );

    // Once the wait is over, one more skill asks, and the next wait is
    // longer.
    end_waits();
    let third = run_round_blocking(&repo.store).unwrap();
    assert_eq!(attempts(), 2);
    assert_eq!(
        (
            third.checked,
            third.source_unreachable,
            third.skipped_backoff
        ),
        (1, 1, 1)
    );
    assert_eq!(backoff(&url), (2, 2));

    // The summary keeps what the round counted and the interval it ran at.
    // The next round is due an interval after the round, or after a later
    // check from the tray, at the interval set now.
    let summary = last_round(&repo.store).expect("the round left its summary");
    assert_eq!(summary.counts, third);
    assert_eq!(summary.interval_secs, Some(3600));
    assert_eq!(summary.next_due_at, Some(summary.finished_at + HOUR_MS));
    let tray_check = summary.finished_at + 10 * 60 * 1000;
    let tray_check_text = chrono::DateTime::from_timestamp_millis(tray_check)
        .unwrap()
        .to_rfc3339();
    repo.store
        .set_setting("auto_update_last_run_at", &tray_check_text)
        .unwrap();
    assert_eq!(
        last_round(&repo.store).unwrap().next_due_at,
        Some(tray_check + HOUR_MS)
    );
    repo.store
        .set_setting("auto_update_check_interval", "6h")
        .unwrap();
    let summary = last_round(&repo.store).unwrap();
    assert_eq!(
        (summary.interval_secs, summary.next_due_at),
        (Some(3600), Some(tray_check + 6 * HOUR_MS))
    );
    repo.store
        .set_setting("auto_update_check_interval", "off")
        .unwrap();
    assert_eq!(last_round(&repo.store).unwrap().next_due_at, None);
}

/// Once its only skill is unreachable, no round checks the skill, so the
/// round asks the repository itself when each wait is over. That changes
/// no skill: ending `source_unreachable` is the owner's act.
#[test]
fn a_one_skill_repository_is_asked_again_after_each_wait_up_to_a_day_and_its_answer_ends_the_wait()
{
    let repo = test_repo();
    let host = Host::answering(hidden());
    installed_from(&repo.store, "a", &host.url);
    repo.store.set_setting("auto_update_apply", "on").unwrap();

    let first = run_round_blocking(&repo.store).unwrap();
    assert_eq!((first.checked, first.source_unreachable), (1, 1));
    assert_eq!(backoff(&host.url), (1, 1));
    let check_state = |skill: SkillRecord| {
        (
            skill.update_status,
            skill.last_checked_at,
            skill.last_check_error,
            skill.remote_revision,
        )
    };
    let unreachable = check_state(stored(&repo.store, "a"));
    assert_eq!(unreachable.0, source_state::SOURCE_UNREACHABLE);

    // Within the wait, nothing asks the repository.
    let requests = host.requests();
    let waiting = run_round_blocking(&repo.store).unwrap();
    assert_eq!((waiting.checked, waiting.probed), (0, 0));
    assert_eq!(host.requests(), requests);

    let mut waits = Vec::new();
    for _ in 2..=7 {
        end_waits();
        let round = run_round_blocking(&repo.store).unwrap();
        assert_eq!((round.checked, round.probed), (0, 1));
        waits.push(backoff(&host.url));
    }
    assert_eq!(waits, [(2, 2), (3, 4), (4, 8), (5, 16), (6, 24), (7, 24)]);

    host.answer(advertisement());
    end_waits();
    let recovered = run_round_blocking(&repo.store).unwrap();
    assert_eq!(recovered.probed, 1);
    let entry = reachability(&host.url).unwrap();
    assert_eq!((entry.consecutive_failures, entry.retry_after), (0, None));
    assert!(entry.last_success_at.is_some());
    assert_eq!(
        check_state(stored(&repo.store, "a")),
        unreachable,
        "a probe changes no skill"
    );
}

/// One skill asks per wait until all three are unreachable; then the round
/// asks the repository itself.
#[test]
fn a_three_skill_repository_keeps_backing_off_once_every_skill_is_unreachable_and_its_answer_ends_the_wait(
) {
    let repo = test_repo();
    let host = Host::answering(hidden());
    let ids = ["a", "b", "c"];
    for id in ids {
        installed_from(&repo.store, id, &host.url);
    }
    repo.store.set_setting("auto_update_apply", "on").unwrap();
    let unreachable = || {
        ids.iter()
            .filter(|id| stored(&repo.store, id).update_status == source_state::SOURCE_UNREACHABLE)
            .count()
    };

    for (failures, skipped) in [(1, 2), (2, 1), (3, 0)] {
        let round = run_round_blocking(&repo.store).unwrap();
        assert_eq!(
            (
                round.checked,
                round.source_unreachable,
                round.skipped_backoff,
                round.probed
            ),
            (1, 1, skipped, 0)
        );
        assert_eq!(backoff(&host.url).0, failures);
        end_waits();
    }
    assert_eq!(unreachable(), 3);

    for (failures, wait) in [(4, 8), (5, 16), (6, 24), (7, 24)] {
        let round = run_round_blocking(&repo.store).unwrap();
        assert_eq!((round.checked, round.probed), (0, 1));
        assert_eq!(backoff(&host.url), (failures, wait));
        end_waits();
    }

    host.answer(advertisement());
    let recovered = run_round_blocking(&repo.store).unwrap();
    assert_eq!(recovered.probed, 1);
    assert_eq!(reachability(&host.url).unwrap().consecutive_failures, 0);
    assert_eq!(unreachable(), 3);
}

/// A skill whose source is gone tells nothing about whether its
/// repository can be reached, so it costs no request.
#[test]
fn a_repository_whose_skills_are_gone_is_not_asked() {
    let repo = test_repo();
    let host = Host::answering(advertisement());
    installed(
        &repo.store,
        SkillRecord {
            update_status: source_state::SOURCE_GONE.to_string(),
            ..git_skill("gone", &host.url)
        },
    );
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.probed), (0, 0));
    assert_eq!(host.requests(), 0);
}

/// The first failed read, its skill skipped for a busy repo lock, already
/// counts; a server error counts like a repository that cannot be reached,
/// though it leaves the skill no source state; and the due watched upstream
/// on the same repository waits too.
#[test]
fn a_round_asks_a_failing_repository_once_whatever_the_lock_and_its_watches() {
    let repo = test_repo();
    let host = Host::answering(status("503 Service Unavailable"));
    let one_read = host.requests_per_read();
    let ids = ["a", "b", "c"];
    for id in ids {
        installed_from(&repo.store, id, &host.url);
    }
    let watch = NewWatch {
        git_url: host.url.clone(),
        revision: Some(REVISION.to_string()),
        ..Default::default()
    };
    watched_upstreams::add(&repo.store, "a", watch, None).unwrap();
    repo.store.set_setting("auto_update_apply", "on").unwrap();

    let before = host.requests();
    let busy = {
        let _busy = RepoLock::acquire_foreground("a manual operation").unwrap();
        run_round_blocking(&repo.store).unwrap()
    };
    assert_eq!(host.requests() - before, one_read);
    assert_eq!((busy.checked, busy.failed, busy.skipped_backoff), (1, 1, 2));
    assert_eq!(backoff(&host.url), (1, 1));

    // During the wait, no skill and no watch asks.
    let before = host.requests();
    let waiting = run_round_blocking(&repo.store).unwrap();
    assert_eq!(host.requests(), before);
    assert_eq!((waiting.checked, waiting.skipped_backoff), (0, 3));

    end_waits();
    let before = host.requests();
    let outage = run_round_blocking(&repo.store).unwrap();
    assert_eq!(host.requests() - before, one_read);
    assert_eq!(
        (outage.checked, outage.failed, outage.skipped_backoff),
        (1, 1, 2)
    );
    assert_eq!(backoff(&host.url), (2, 2));
    let error = ids
        .iter()
        .find_map(|id| stored(&repo.store, id).last_check_error)
        .expect("the checked skill records the failure");
    assert!(source_state::is_service_outage(&error), "{error}");
    assert!(ids
        .iter()
        .all(|id| !source_state::is_source_state(&stored(&repo.store, id).update_status)));
    let watches = watched_upstreams::list("a").unwrap();
    assert_eq!(watches[0].check_error, None, "the watch was not asked");
}

/// A missing branch is about the skill that names it: the repository
/// answered.
#[test]
fn a_failure_that_is_about_one_skill_does_not_back_off_its_repository() {
    let repo = test_repo();
    let host = Host::answering(advertisement());
    installed(
        &repo.store,
        SkillRecord {
            source_branch: Some("nope".to_string()),
            ..git_skill("a", &host.url)
        },
    );
    installed_from(&repo.store, "b", &host.url);
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!(
        (round.checked, round.failed, round.skipped_backoff),
        (2, 1, 0)
    );
    assert_eq!(stored(&repo.store, "b").update_status, "up_to_date");
    assert_eq!(reachability(&host.url), None);
}

/// A manual check that reaches the repository ends its wait at once. A
/// manual update does the same; see `held_revision_probe`.
#[test]
fn a_manual_check_that_reaches_the_repository_ends_its_wait() {
    let repo = test_repo();
    let host = Host::answering(advertisement());
    installed_from(&repo.store, "a", &host.url);
    plant_failures(&host.url, 6);
    assert_eq!(backoff(&host.url), (6, 24));

    let checked = cmd::check_skill_update_internal(&repo.store, "a", true, None).unwrap();
    assert_eq!(checked.update_status, "up_to_date");
    let entry = reachability(&host.url).unwrap();
    assert_eq!((entry.consecutive_failures, entry.retry_after), (0, None));
    assert!(!backing_off(&stored(&repo.store, "a")));
}

/// The repository answers and the branch is missing, so the error names the
/// repository: without the credential in its URL.
#[test]
fn credentials_reach_neither_the_round_state_nor_the_stored_check_error() {
    let repo = test_repo();
    let host = Host::answering(advertisement());
    let url = host.url.replace("http://", "http://user:secret-token@");
    installed(
        &repo.store,
        SkillRecord {
            source_branch: Some("nope".to_string()),
            ..git_skill("a", &url)
        },
    );
    note_remote_failure(&url, "failed to connect to 127.0.0.1: connection refused");
    end_waits();

    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!(round.failed, 1);
    let error = stored(&repo.store, "a")
        .last_check_error
        .unwrap_or_default();
    assert!(
        error.contains("Unable to resolve remote revision"),
        "{error}"
    );
    let saved = fs::read_to_string(state_path()).unwrap();
    for text in [&error, &saved] {
        assert!(
            !text.contains("secret-token") && !text.contains("user:"),
            "{text}"
        );
    }
    let entry = reachability(&url).unwrap();
    assert_eq!(entry.consecutive_failures, 0, "the repository answered");
    assert_eq!(entry.display_url, host.url.replace(".git", ""));
}

// ── what forgets a hold ──

/// The owner's acts that need no upstream. Applying an update, completing
/// a merge and `skills set-source` are in `held_revision_probe`.
#[test]
fn an_owners_act_forgets_the_automatic_hold() {
    let repo = test_repo();
    let url = closed_port_url();
    let ids = [
        "pinned",
        "unpinned",
        "kept_local",
        "reinstalled",
        "resolved",
        "gone",
        "removed",
    ];
    for id in ids {
        installed_from(&repo.store, id, &url);
        plant_hold(&repo.store, id, REVISION);
        assert!(auto_hold(id).is_some());
    }

    pinning::pin(&repo.store, "pinned", None).unwrap();
    // A hold left from while the skill was pinned: one synced from another
    // device, say.
    pinning::pin(&repo.store, "unpinned", None).unwrap();
    plant_hold(&repo.store, "unpinned", REVISION);
    pinning::unpin(&repo.store, "unpinned").unwrap();
    // `skills set-source --local`.
    cmd::keep_skill_as_local_internal(&repo.store, "kept_local", false).unwrap();
    {
        let _lock = RepoLock::acquire_foreground("test").unwrap();
        // What an install or reinstall over the skill calls once it is saved.
        let dir = central_repo::skills_dir().join("reinstalled");
        baseline::on_installed_unlocked("reinstalled", "git", Some(REVISION), &dir);
        // What resolving a library sync conflict on the skill calls.
        baseline::after_conflict_resolved_unlocked(
            &central_repo::skills_dir(),
            "resolved",
            ResolveAction::KeepLocal,
            None,
        );
        // What recording the skill's source as gone calls.
        source_state::drop_held_merge_unlocked(
            &repo.store,
            &stored(&repo.store, "gone"),
            || Ok(()),
        )
        .unwrap();
    }
    cmd::delete_managed_skills_by_ids(&repo.store, &["removed".to_string()]).unwrap();

    let still_held: Vec<&str> = ids
        .into_iter()
        .filter(|id| auto_hold(id).is_some())
        .collect();
    assert!(still_held.is_empty(), "still held: {still_held:?}");
}

#[test]
fn a_hold_at_another_revision_or_an_unreadable_one_does_not_skip() {
    let repo = test_repo();
    installed_from(&repo.store, "a", &closed_port_url());
    assert!(!held_at_checked_remote(&repo.store, "a"));

    plant_hold(&repo.store, "a", REVISION);
    assert!(held_at_checked_remote(&repo.store, "a"));

    plant_hold(&repo.store, "a", OTHER_REVISION);
    assert!(!held_at_checked_remote(&repo.store, "a"));

    fs::write(
        fork_files::path_for(ForkConcern::AutoHold, "a").unwrap(),
        "not json",
    )
    .unwrap();
    assert!(!held_at_checked_remote(&repo.store, "a"));
}

/// A carry-only update moves the installed revision without forgetting the
/// hold, and a set-source stopped before its cleanup leaves the hold of the
/// old source. Either hold is stale: it is forgotten, and does not skip.
#[test]
fn a_hold_past_its_installed_revision_or_source_is_forgotten() {
    let repo = test_repo();
    let url = closed_port_url();
    for id in ["carried", "rebound"] {
        installed_from(&repo.store, id, &url);
        plant_hold(&repo.store, id, REVISION);
        assert!(held_at_checked_remote(&repo.store, id));
    }
    repo.store
        .update_skill_source_metadata(
            "carried",
            Some(&url),
            Some("skills/a"),
            None,
            Some(OTHER_REVISION),
        )
        .unwrap();
    repo.store
        .update_skill_source_metadata(
            "rebound",
            Some("https://other.test/o/r.git"),
            Some("skills/a"),
            None,
            Some(REVISION),
        )
        .unwrap();
    for id in ["carried", "rebound"] {
        assert!(!held_at_checked_remote(&repo.store, id), "{id}");
        assert_eq!(auto_hold(id), None, "{id}");
    }
}

/// An owner's act that comes after a round's update was held, but before
/// the round remembers the hold, wins: the hold is not remembered. A real
/// apply in that window is in `held_revision_probe`.
#[test]
fn a_late_hold_does_not_undo_an_owners_act() {
    let repo = test_repo();
    let url = closed_port_url();
    let ids = ["pinned", "removed", "applied", "unchanged"];
    let mut attempts = Vec::new();
    for id in ids {
        installed_from(&repo.store, id, &url);
        attempts.push(HoldAttempt::before(&repo.store, id).unwrap());
        save_held_answer(&repo.store, id, OTHER_REVISION);
    }

    pinning::pin(&repo.store, "pinned", None).unwrap();
    cmd::delete_managed_skills_by_ids(&repo.store, &["removed".to_string()]).unwrap();
    {
        // What an applied update saves: an answer, and the new revision.
        let _lock = RepoLock::acquire_foreground("test").unwrap();
        generation::advance(&repo.store, "applied").unwrap();
        repo.store
            .update_skill_source_metadata(
                "applied",
                Some(&url),
                Some("skills/a"),
                None,
                Some(OTHER_REVISION),
            )
            .unwrap();
        repo.store
            .update_skill_check_state("applied", Some(OTHER_REVISION), "up_to_date", None)
            .unwrap();
    }

    let remembered: Vec<bool> = attempts
        .iter()
        .map(|attempt| {
            attempt.remember_at(
                &repo.store,
                OTHER_REVISION.to_string(),
                UpdateOutcome::HeldOverwrites,
            )
        })
        .collect();
    assert_eq!(remembered, [false, false, false, true]);
    let held: Vec<&str> = ids
        .into_iter()
        .filter(|id| auto_hold(id).is_some())
        .collect();
    assert_eq!(held, ["unchanged"]);
    assert!(held_at_checked_remote(&repo.store, "unchanged"));
}

// ── against a real upstream, in a child process ──

const PROBE_ENV: &str = "SKILLS_MANAGER_AUTO_ROUND_PROBE";
const FAKE_HOST: &str = "https://auto-round-test.invalid/";

/// Run the ignored test `probe` of this module in a child process whose git
/// fetches [`FAKE_HOST`] from a new temporary folder.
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

/// The probe's folder, in the child process [`run_probe`] starts.
fn probe_root() -> Option<PathBuf> {
    std::env::var_os(PROBE_ENV).map(PathBuf::from)
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "-c",
            "core.autocrlf=false",
        ])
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

fn commit(dir: &Path, rel: &str, body: &str) -> String {
    write(dir, rel, body);
    git_in(dir, &["add", "-A"]);
    git_in(dir, &["commit", "-qm", rel]);
    git_in(dir, &["rev-parse", "HEAD"])
}

/// A new upstream repository at `dir`, its files kept byte for byte.
fn init_upstream(dir: &Path) {
    write(dir, ".gitattributes", "* -text\n");
    git_in(dir, &["init", "-q", "-b", "main"]);
    git_in(dir, &["config", "uploadpack.allowFilter", "true"]);
}

/// Install `subpath` of `url` at `revision`, as the install command does.
/// An empty `subpath` installs the repository's root as `rooted`.
fn install(store: &SkillStore, url: &str, subpath: &str, revision: &str) -> String {
    let narrow = (!subpath.is_empty()).then_some(subpath);
    let checkout = git_fetcher::clone_repo_ref_scoped(url, None, narrow, None, None, None).unwrap();
    git_fetcher::checkout_revision(&checkout, revision).unwrap();
    let name = Path::new(subpath)
        .file_name()
        .map_or("rooted", |name| name.to_str().unwrap());
    let dest = central_repo::skills_dir().join(name);
    let result =
        installer::install_skill_dir_to_destination(&checkout.join(subpath), name, &dest).unwrap();
    git_fetcher::cleanup_temp(&checkout);
    let meta = cmd::InstallSourceMetadata {
        source_type: "git".to_string(),
        source_ref: Some(url.to_string()),
        source_ref_resolved: Some(url.to_string()),
        source_subpath: narrow.map(str::to_string),
        source_branch: None,
        source_revision: Some(revision.to_string()),
        remote_revision: Some(revision.to_string()),
        update_status: "up_to_date".to_string(),
    };
    let _lock = RepoLock::acquire_foreground("test").unwrap();
    cmd::store_installed_skill_unlocked(store, &result, &meta, None).unwrap()
}

/// How many update attempts answered for `skill_id`: each one that clones
/// and stages the skill counts, a check does not.
fn update_attempts(store: &SkillStore, skill_id: &str) -> u64 {
    generation::current(store, skill_id).unwrap()
}

#[test]
fn a_held_skill_waits_for_its_remote_to_move_and_manual_updates_always_try() {
    run_probe("held_revision_probe");
}

#[test]
#[ignore = "run by a_held_skill_waits_for_its_remote_to_move_and_manual_updates_always_try in a child process"]
fn held_revision_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let repo = test_repo();
    let up = root.join("up");
    write(&up, "skills/a/SKILL.md", "---\nname: a\n---\nv1\n");
    init_upstream(&up);
    let first = commit(&up, "skills/a/notes.md", "notes v1\n");
    let url = format!("{FAKE_HOST}up");
    let a = install(&repo.store, &url, "skills/a", &first);
    let library = PathBuf::from(stored(&repo.store, &a).central_path);
    repo.store.set_setting("auto_update_apply", "on").unwrap();

    // A local edit an unattended update would replace: the round's update
    // is held, and the round remembers the remote revision.
    write(&library, "SKILL.md", "---\nname: a\n---\nmine\n");
    let second = commit(&up, "skills/a/notes.md", "notes v2\n");
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!(
        (round.held_back, round.skipped_held, round.updated),
        (1, 0, 0)
    );
    let hold = auto_hold(&a).expect("the round remembers its hold");
    assert_eq!(
        (hold.remote_revision.as_str(), hold.outcome),
        (second.as_str(), UpdateOutcome::HeldOverwrites)
    );
    assert_eq!(hold.installed_revision.as_deref(), Some(first.as_str()));

    // While the remote stays there, the next round checks the skill but
    // does not clone or stage it again.
    let attempts = update_attempts(&repo.store, &a);
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!(
        (round.available, round.held_back, round.skipped_held),
        (1, 0, 1)
    );
    assert_eq!(update_attempts(&repo.store, &a), attempts);
    assert_eq!(stored(&repo.store, &a).update_status, "update_available");

    // A manual update tries every time, and leaves the round's record alone.
    for _ in 0..2 {
        let attempts = update_attempts(&repo.store, &a);
        assert!(
            cmd::update_git_skill_internal(&repo.store, &a, None, None, None)
                .unwrap()
                .is_held()
        );
        assert_eq!(update_attempts(&repo.store, &a), attempts + 1);
    }
    assert_eq!(auto_hold(&a), Some(hold));

    // A manual update that reaches the repository ends a day's wait at
    // once. The remote moved on, so the next round tries again.
    let third = commit(&up, "skills/a/notes.md", "notes v3\n");
    plant_failures(&url, 6);
    assert!(backing_off(&stored(&repo.store, &a)));
    assert!(
        cmd::update_git_skill_internal(&repo.store, &a, None, None, None)
            .unwrap()
            .is_held()
    );
    assert!(!backing_off(&stored(&repo.store, &a)));
    assert_eq!(reachability(&url).unwrap().consecutive_failures, 0);
    let attempts = update_attempts(&repo.store, &a);
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.held_back, round.skipped_held), (1, 0));
    assert_eq!(update_attempts(&repo.store, &a), attempts + 1);
    assert_eq!(auto_hold(&a).unwrap().remote_revision, third);

    // Completing a merge forgets the hold. The local edit is kept.
    let merged = cmd::update_git_skill_with(
        &repo.store,
        &a,
        None,
        None,
        None,
        MergeMode::WhenLocallyChanged,
    )
    .unwrap_or_else(|err| panic!("{}", err.message));
    assert!(!merged.is_held() && merged.merge.is_some(), "{merged:?}");
    assert!(fs::read_to_string(library.join("SKILL.md"))
        .unwrap()
        .contains("mine"));
    assert_eq!(auto_hold(&a), None);

    // Approving the overwrite applies the update, which forgets the hold.
    commit(&up, "skills/a/notes.md", "notes v4\n");
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!(round.held_back, 1);
    let held = cmd::update_git_skill_internal(&repo.store, &a, None, None, None).unwrap();
    let approval = held.removal_approval.expect("held for approval");
    let applied =
        cmd::update_git_skill_internal(&repo.store, &a, None, None, Some(&approval)).unwrap();
    assert!(applied.content_changed && !applied.is_held());
    assert_eq!(auto_hold(&a), None);

    // The owner approves and applies the update after a round's attempt was
    // held and before the round remembers the hold: it is not remembered.
    write(&library, "SKILL.md", "---\nname: a\n---\nmine again\n");
    commit(&up, "skills/a/notes.md", "notes v5\n");
    let attempt = HoldAttempt::before(&repo.store, &a).unwrap();
    let held = cmd::update_git_skill_internal(&repo.store, &a, None, None, None).unwrap();
    let approval = held.removal_approval.clone().expect("held for approval");
    cmd::update_git_skill_internal(&repo.store, &a, None, None, Some(&approval)).unwrap();
    attempt.remember(&repo.store, &held);
    assert_eq!(auto_hold(&a), None);

    // Pointing the skill at a source forgets the hold.
    plant_hold(&repo.store, &a, REVISION);
    cmd::set_git_source_internal(
        &repo.store,
        &a,
        &url,
        Some("skills/a"),
        None,
        None,
        true,
        false,
    )
    .unwrap_or_else(|err| panic!("{}", err.message));
    assert_eq!(auto_hold(&a), None);
}

#[test]
fn an_update_that_changes_no_file_counts_as_unchanged_not_updated() {
    run_probe("empty_upstream_commit_probe");
}

/// A skill at a repository's root sees every commit as an update, an empty
/// one too, and the update changes none of its files.
#[test]
#[ignore = "run by an_update_that_changes_no_file_counts_as_unchanged_not_updated in a child process"]
fn empty_upstream_commit_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let repo = test_repo();
    let up = root.join("rooted");
    init_upstream(&up);
    let first = commit(&up, "SKILL.md", "---\nname: rooted\n---\nv1\n");
    let id = install(&repo.store, &format!("{FAKE_HOST}rooted"), "", &first);
    git_in(&up, &["commit", "-q", "--allow-empty", "-m", "nothing"]);
    repo.store.set_setting("auto_update_apply", "on").unwrap();

    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!(
        (round.available, round.updated, round.unchanged),
        (1, 0, 1),
        "{round:?}"
    );
    assert_eq!(stored(&repo.store, &id).update_status, "up_to_date");
}
