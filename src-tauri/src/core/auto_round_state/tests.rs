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
use crate::core::source_state::generation;
use crate::core::watched_upstreams::{self, NewWatch};
use crate::core::{baseline, git_backup, installer, reindex_guard, sync_metadata};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, MutexGuard};
use std::time::Instant;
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
/// refused. Port 1 is outside the ephemeral range: no other test's server can
/// take it, as one could a port bound and released (sm-7rw). Each call names
/// another repository.
fn closed_port_url() -> String {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    format!("http://127.0.0.1:1/unreachable-{call}/skills.git")
}

/// A local HTTP host for one repository. It answers every request with
/// what it was last told to, and counts the requests.
struct Host {
    url: String,
    requests: Arc<AtomicUsize>,
    reply: Arc<Mutex<Vec<u8>>>,
    /// What a fetch of objects gets instead, if anything.
    fetch_reply: Arc<Mutex<Option<Vec<u8>>>>,
}

impl Host {
    fn answering(reply: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/owner/skills.git", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let reply = Arc::new(Mutex::new(reply));
        let fetch_reply = Arc::new(Mutex::new(None));
        let (counted, replying, replying_to_fetches) =
            (requests.clone(), reply.clone(), fetch_reply.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let request = read_request(&mut stream);
                counted.fetch_add(1, Ordering::SeqCst);
                let fetch_reply = replying_to_fetches.lock().unwrap().clone();
                let reply = match fetch_reply {
                    Some(reply) if request.starts_with(b"POST ") => reply,
                    _ => replying.lock().unwrap().clone(),
                };
                let _ = stream.write_all(&reply);
            }
        });
        Self {
            url,
            requests,
            reply,
            fetch_reply,
        }
    }

    fn answer(&self, reply: Vec<u8>) {
        *self.reply.lock().unwrap() = reply;
    }

    /// Answer fetches of objects with `reply`, and everything else as before.
    fn answer_fetches(&self, reply: Vec<u8>) {
        *self.fetch_reply.lock().unwrap() = Some(reply);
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

/// An HTTP answer with no body.
fn status(line: &str) -> Vec<u8> {
    format!("HTTP/1.1 {line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

/// A host's "not found", which hides whether the repository exists:
/// unreachable (sm-2eo.4).
fn hidden() -> Vec<u8> {
    status("404 Not Found")
}

/// `payload` as a git pkt-line.
fn pkt_line(payload: &str) -> String {
    format!("{:04x}{payload}", payload.len() + 4)
}

/// A smart HTTP ref advertisement of a repository whose `main`, its default
/// branch, is at [`REVISION`]. Enough for `ls-remote`, and for a fetch to
/// ask for objects by id the way the subtree comparison does.
fn advertisement() -> Vec<u8> {
    advertisement_at(REVISION)
}

/// [`advertisement`], with `main` at `head`.
fn advertisement_at(head: &str) -> Vec<u8> {
    advertising(&[format!("{head} HEAD"), format!("{head} refs/heads/main")])
}

/// A smart HTTP advertisement of `refs`, each `<id> <name>`. With none, a new
/// empty repository's.
fn advertising(refs: &[String]) -> Vec<u8> {
    let capabilities = "multi_ack_detailed no-done side-band-64k shallow filter \
                        allow-tip-sha1-in-want allow-reachable-sha1-in-want";
    let no_ref = format!("{} capabilities^{{}}", "0".repeat(40));
    let first = refs.first().unwrap_or(&no_ref);
    let lines: String = std::iter::once(format!("{first}\0{capabilities}\n"))
        .chain(refs.iter().skip(1).map(|line| format!("{line}\n")))
        .map(|line| pkt_line(&line))
        .collect();
    let body = format!("{}0000{lines}0000", pkt_line("# service=git-upload-pack\n"));
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// A fetch of objects turned away as a mirror relays its own upstream's
/// outage: git repeats the message, which names a URL with a credential and
/// a signed query.
fn relayed_outage() -> Vec<u8> {
    relayed_error(
        "upstream https://user:secret-token@mirror.test/o/r.git?key=secret returned error: 503",
    )
}

/// A fetch of objects turned away with `message`, which git repeats.
fn relayed_error(message: &str) -> Vec<u8> {
    let body = pkt_line(&format!("ERR {message}\n"));
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-result\r\n\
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
        ..RepositoryReachability::default()
    });
    save_state(&state).unwrap();
}

/// [`plant_failures`] of transfers: the refs answered, the objects did not
/// come.
fn plant_transfer_failures(url: &str, failures: u32) {
    plant_failures(url, failures);
    let key = repository_for_url(url).key;
    let mut state = load_state();
    for entry in state
        .repositories
        .iter_mut()
        .filter(|entry| entry.key == key)
    {
        entry.failed_in_transfer = true;
    }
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
    let hold = AutoHold::decided(
        &skill,
        source_key(&skill).unwrap(),
        remote_revision,
        UpdateOutcome::HeldOverwrites,
    );
    fork_files::write(ForkConcern::AutoHold, skill_id, &hold).unwrap();
}

/// [`plant_hold`], as a build before holds kept what library copy and
/// baseline they were decided on wrote it.
fn plant_legacy_hold(store: &SkillStore, skill_id: &str, remote_revision: &str) {
    let skill = stored(store, skill_id);
    let hold = serde_json::json!({
        "remote_revision": remote_revision,
        "outcome": UpdateOutcome::HeldOverwrites,
        "held_at": 1,
        "source_key": source_key(&skill).unwrap(),
        "installed_revision": skill.source_revision,
    });
    fork_files::write(ForkConcern::AutoHold, skill_id, &hold).unwrap();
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
        state.record_failure(&repository, now, Contact::Refs);
        let retry_after = state.entry(key).unwrap().retry_after.unwrap();
        assert!(state.is_waiting(key, retry_after - 1));
        assert!(!state.is_waiting(key, retry_after));
        // A read someone asked for during the wait does not lengthen it.
        state.record_failure(&repository, retry_after - 1, Contact::Refs);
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

    assert!(state.record_success(key, now, Contact::Refs));
    let entry = state.entry(key).unwrap();
    assert_eq!(
        (
            entry.consecutive_failures,
            entry.retry_after,
            entry.last_success_at
        ),
        (0, None, Some(now))
    );
    state.record_failure(&repository, now, Contact::Refs);
    let entry = state.entry(key).unwrap();
    assert_eq!(
        (entry.consecutive_failures, entry.retry_after),
        (1, Some(now + HOUR_MS))
    );
    // A repository that never failed has nothing to note.
    assert!(!RoundState::default().record_success(key, now, Contact::Refs));
}

/// The refs of a repository answer and its objects do not come: a read of
/// the refs alone, which is the start of every transfer, ends nothing, so
/// the wait keeps doubling. A transfer that goes through ends it. Once the
/// refs themselves fail, their answer ends it again.
#[test]
fn a_read_of_the_refs_ends_no_failure_of_a_transfer() {
    let repository = repository_for_url("https://example.test/owner/skills");
    let key = repository.key.as_str();
    let mut state = RoundState::default();
    let failures = |state: &RoundState| state.entry(key).unwrap().consecutive_failures;
    let mut now = 1_000;
    for expected in 1..=3 {
        // The refs answer before the objects fail.
        assert!(!state.record_success(key, now, Contact::Refs));
        state.record_failure(&repository, now, Contact::Transfer);
        assert_eq!(failures(&state), expected);
        now = state.entry(key).unwrap().retry_after.unwrap();
    }
    assert_eq!(state.entry(key).unwrap().last_success_at, None);

    assert!(state.record_success(key, now, Contact::Transfer));
    assert_eq!(failures(&state), 0);
    assert_eq!(state.entry(key).unwrap().retry_after, None);

    // A failure of the refs between two of a transfer ends nothing either:
    // no objects came since.
    state.record_failure(&repository, now, Contact::Transfer);
    now = state.entry(key).unwrap().retry_after.unwrap();
    state.record_failure(&repository, now, Contact::Refs);
    assert!(state.entry(key).unwrap().failed_in_transfer);
    assert!(!state.record_success(key, now, Contact::Refs));
    assert_eq!(failures(&state), 2);
    assert!(state.record_success(key, now, Contact::Transfer));
    assert!(!state.entry(key).unwrap().failed_in_transfer);

    // Failures of the refs alone end once the refs answer.
    state.record_failure(&repository, now, Contact::Refs);
    assert!(state.record_success(key, now, Contact::Refs));
    assert_eq!(failures(&state), 0);
}

/// A probe asks for the objects of a ref the repository still has: the
/// skill's branch or tag, else the default branch, else the first branch or
/// tag. A repository with none of those has nothing to ask for.
#[test]
fn a_probe_asks_for_the_skills_ref_else_the_default_branch_else_any_branch_or_tag() {
    let asked = |names: &[&str], branch: Option<&str>| {
        let refs: Vec<RemoteRef> = names
            .iter()
            .map(|name| RemoteRef {
                name: name.to_string(),
                oid: REVISION.to_string(),
            })
            .collect();
        ref_to_ask_for(&refs, branch).map(|wanted| wanted.name.clone())
    };
    let advertised = ["HEAD", "refs/heads/main", "refs/heads/dev", "refs/tags/v1"];
    for (branch, wanted) in [
        (Some("dev"), "refs/heads/dev"),
        (Some("v1"), "refs/tags/v1"),
        (Some("deleted"), "HEAD"),
        (None, "HEAD"),
    ] {
        assert_eq!(
            asked(&advertised, branch).as_deref(),
            Some(wanted),
            "{branch:?}"
        );
    }
    assert_eq!(
        asked(
            &["refs/tags/v1^{}", "refs/tags/v1", "refs/heads/main"],
            Some("gone")
        )
        .as_deref(),
        Some("refs/tags/v1")
    );
    assert_eq!(asked(&["refs/pull/1/head"], None), None);
    assert_eq!(asked(&[], Some("main")), None);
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
    // A query or fragment can carry a token in an scp-like address too.
    assert_eq!(
        shown("git@host.test:owner/skills.git?key=secret#frag"),
        "host.test:owner/skills"
    );
    assert_ne!(
        key("git@host.test:owner/skills.git?key=a"),
        key("git@host.test:owner/skills.git?key=b")
    );
    assert_ne!(
        key("https://gw.test/r?repo=a"),
        key("https://gw.test/r?repo=b")
    );
    assert_eq!(shown("https://gw.test/r?repo=a"), "https://gw.test/r");
    // An scp-like address loses its user at any host, as an error that names
    // it does; a Windows path is no address.
    for (url, kept) in [
        ("git@h:owner/r.git?review_marker=sample", "h:owner/r"),
        (
            "git@[fe80::1%eth0]:/srv/r.git?review_marker=sample",
            "[fe80::1%eth0]:/srv/r",
        ),
        (
            "mirror.test:/srv/r.git?review_marker=sample",
            "mirror.test:/srv/r",
        ),
        (
            r"C:\Users\alice\skill\SKILL.md",
            r"C:\Users\alice\skill\SKILL.md",
        ),
    ] {
        assert_eq!(shown(url), kept, "{url}");
    }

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

/// The objects of a repository failed to come, and its only skill is
/// unreachable. When the wait is over, the probe finds the repository
/// advertising no ref at all: there are no objects to ask for, and nothing is
/// settled. The wait begins again, as long as the last one, rather than
/// staying over and having every round ask.
#[test]
fn a_probe_that_finds_no_ref_to_fetch_waits_again_rather_than_ask_every_round() {
    let repo = test_repo();
    let host = Host::answering(advertising(&[]));
    installed(
        &repo.store,
        SkillRecord {
            update_status: source_state::SOURCE_UNREACHABLE.to_string(),
            ..git_skill("a", &host.url)
        },
    );
    plant_transfer_failures(&host.url, 2);
    end_waits();

    let probed_from = now_ms();
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.probed), (0, 1));
    let entry = reachability(&host.url).unwrap();
    assert_eq!(entry.consecutive_failures, 2);
    let retry_after = entry.retry_after.unwrap();
    assert!(
        (probed_from + 2 * HOUR_MS..=now_ms() + 2 * HOUR_MS).contains(&retry_after),
        "a new wait of 2h, not {retry_after}"
    );

    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!(round.probed, 0, "the repository waits");
}

/// A skill found unreachable before rounds kept any record of its repository
/// (in a library from an older build, say) has the repository asked once:
/// its answer is remembered, so the next round asks nothing. A repository a
/// round checks and finds answering is still not recorded.
#[test]
fn a_repository_with_no_record_that_answers_a_probe_is_not_asked_again() {
    let repo = test_repo();
    let host = Host::answering(advertisement());
    installed(
        &repo.store,
        SkillRecord {
            update_status: source_state::SOURCE_UNREACHABLE.to_string(),
            ..git_skill("a", &host.url)
        },
    );
    let healthy = Host::answering(advertisement());
    installed_from(&repo.store, "b", &healthy.url);
    assert!(repositories().is_empty());

    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.probed), (1, 1));
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.probed), (1, 0));

    let entry = reachability(&host.url).expect("the probe's answer");
    assert_eq!(
        (
            entry.consecutive_failures,
            entry.retry_after,
            entry.failed_in_transfer
        ),
        (0, None, false)
    );
    assert!(entry.last_success_at.is_some());
    assert!(reachability(&healthy.url).is_none());
    assert_eq!(
        stored(&repo.store, "a").update_status,
        source_state::SOURCE_UNREACHABLE
    );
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

/// Skills that only watch a repository, with no installed skill of its to
/// ask it first: an automatic check of their watches asks a failing
/// repository once, and still resolves every watch of one that answers.
#[test]
fn watches_ask_a_failing_repository_once_and_all_resolve_on_one_that_answers() {
    let repo = test_repo();
    let failing = Host::answering(status("503 Service Unavailable"));
    let one_read = failing.requests_per_read();
    let answering = Host::answering(advertisement());
    let ids = ["a", "b"];
    for id in ids {
        installed(
            &repo.store,
            SkillRecord {
                source_type: "local".to_string(),
                ..git_skill(id, "/skills/local")
            },
        );
        for host in [&failing, &answering] {
            let watch = NewWatch {
                git_url: host.url.clone(),
                revision: Some(OTHER_REVISION.to_string()),
                ..Default::default()
            };
            watched_upstreams::add(&repo.store, id, watch, None).unwrap();
        }
    }

    let before = failing.requests();
    watched_upstreams::batch::check_library(&repo.store, false, None);
    assert_eq!(failing.requests() - before, one_read);
    assert_eq!(backoff(&failing.url), (1, 1));
    let watches_of = |host: &Host| {
        let key = repository_for_url(&host.url).key;
        ids.iter()
            .flat_map(|id| watched_upstreams::list(id).unwrap())
            .filter(|watch| repository_for_url(&watch.git_url).key == key)
            .collect::<Vec<_>>()
    };
    let asked = watches_of(&failing)
        .iter()
        .filter(|watch| watch.check_error.is_some())
        .count();
    assert_eq!(asked, 1);
    let moved: Vec<(Option<String>, bool)> = watches_of(&answering)
        .into_iter()
        .map(|watch| (watch.remote_revision, watch.moved))
        .collect();
    assert_eq!(moved, vec![(Some(REVISION.to_string()), true); 2]);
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

/// `git_fetcher` stops a network git command that runs too long and says so
/// in its own words. The repository did not answer in time: once its wait is
/// over, the stopped transfer counts against it, and the wait doubles.
#[test]
fn a_git_command_stopped_for_running_too_long_counts_against_its_repository() {
    let _repo = test_repo();
    let url = "https://example.test/owner/skills";
    plant_failures(url, 1);
    end_waits();

    note_transfer_failure(url, "git timed out after 300s");
    assert_eq!(backoff(url), (2, 2));
    assert!(reachability(url).unwrap().retry_after.unwrap() > now_ms());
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

/// The repository advertises its refs, then fails the fetch of objects that
/// compares a moved subdirectory: the failure counts against it, so its
/// other skill waits, and the message it relays loses its secrets.
#[test]
fn a_failed_object_fetch_backs_off_its_repository_and_its_secrets_are_not_kept() {
    let repo = test_repo();
    let host = Host::answering(advertisement());
    host.answer_fetches(relayed_outage());
    let url = host.url.replace("http://", "http://user:secret-token@");
    let ids = ["a", "b"];
    for id in ids {
        installed(
            &repo.store,
            SkillRecord {
                source_revision: Some(OTHER_REVISION.to_string()),
                remote_revision: Some(OTHER_REVISION.to_string()),
                ..git_skill(id, &url)
            },
        );
    }

    let round = run_round_blocking(&repo.store).unwrap();
    let errors: Vec<String> = ids
        .iter()
        .filter_map(|id| stored(&repo.store, id).last_check_error)
        .collect();
    let saved = fs::read_to_string(state_path()).unwrap_or_default();
    for text in errors.iter().chain([&saved]) {
        assert!(
            !text.contains("secret") && !text.contains("user:"),
            "{text}"
        );
    }
    assert_eq!(
        (round.checked, round.failed, round.skipped_backoff),
        (1, 1, 1)
    );
    assert_eq!(backoff(&url), (1, 1));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(source_state::is_service_outage(&errors[0]), "{}", errors[0]);
}

/// An update reads the repository's head, then fails to clone it: the
/// failure counts against the repository, and its message loses its
/// secrets.
#[test]
fn a_failed_clone_backs_off_its_repository_and_its_secrets_are_not_kept() {
    let repo = test_repo();
    let host = Host::answering(advertisement());
    host.answer_fetches(relayed_outage());
    let url = host.url.replace("http://", "http://user:secret-token@");
    installed(
        &repo.store,
        SkillRecord {
            source_revision: Some(OTHER_REVISION.to_string()),
            remote_revision: Some(OTHER_REVISION.to_string()),
            ..git_skill("a", &url)
        },
    );

    // The update returns the failure, or records it as the skill's state.
    let returned = match cmd::update_git_skill_internal(&repo.store, "a", None, None, None) {
        Ok(result) => result.skill.last_check_error.unwrap_or_default(),
        Err(err) => err.message,
    };
    let stored_error = stored(&repo.store, "a")
        .last_check_error
        .unwrap_or_default();
    let saved = fs::read_to_string(state_path()).unwrap_or_default();
    for text in [&returned, &stored_error, &saved] {
        assert!(
            !text.contains("secret") && !text.contains("user:"),
            "{text}"
        );
    }
    assert!(
        source_state::is_service_outage(&stored_error),
        "{stored_error}"
    );
    assert_eq!(backoff(&url), (1, 1));
}

/// The outage a host relays names an scp-like address with a query: with a
/// user or none, at a host name, a one-letter one or a bracketed IPv6
/// literal. The error the check stores and the one the fetch returns keep
/// the address and lose the query and fragment, and so does the name rounds
/// show the repository by. A Windows path is no address: it is kept whole.
#[test]
fn an_scp_address_in_a_transfer_error_loses_its_query_whatever_its_host() {
    let repo = test_repo();
    let compared = HashSet::from([(OTHER_REVISION.to_string(), "skills/a".to_string())]);
    for (id, relayed, kept) in [
        (
            "one_letter",
            "git@h:owner/r.git?review_marker=sample",
            "h:owner/r.git",
        ),
        (
            "zoned",
            "git@[fe80::1%eth0]:/srv/r.git?review_marker=sample",
            "[fe80::1%eth0]:/srv/r.git",
        ),
        (
            "windows_path",
            r"C:\Users\alice\skill\SKILL.md",
            r"C:\Users\alice\skill\SKILL.md",
        ),
        (
            "named",
            "git@mirror.test:/srv/r.git?review_marker=sample",
            "mirror.test:/srv/r.git",
        ),
        (
            "userless",
            "mirror.test:/srv/r.git?review_marker=sample",
            "mirror.test:/srv/r.git",
        ),
        (
            "bracketed",
            "git@[::1]:/srv/r.git?review_marker=sample",
            "[::1]:/srv/r.git",
        ),
        (
            "bracketed_userless",
            "[::1]:/srv/r.git?review_marker=sample#frag",
            "[::1]:/srv/r.git",
        ),
    ] {
        let host = Host::answering(advertisement());
        host.answer_fetches(relayed_error(&format!(
            "upstream {relayed} returned error: 503"
        )));
        installed(
            &repo.store,
            SkillRecord {
                source_revision: Some(OTHER_REVISION.to_string()),
                remote_revision: Some(OTHER_REVISION.to_string()),
                ..git_skill(id, &host.url)
            },
        );

        let checked = cmd::check_skill_update_internal(&repo.store, id, true, None);
        assert!(checked.is_err(), "{id}: the comparison failed");
        let stored_error = stored(&repo.store, id).last_check_error.unwrap_or_default();
        let returned = git_fetcher::unchanged_subtrees(&host.url, REVISION, &compared, None)
            .map(|_| String::new())
            .unwrap_or_else(|err| format!("{err:#}"));
        for text in [&stored_error, &returned] {
            assert!(
                text.contains(&format!("upstream {kept} returned error: 503"))
                    && !text.contains("review_marker")
                    && !text.contains("frag"),
                "{id}: {text}"
            );
        }
        assert_eq!(
            repository_for_url(relayed).display_url,
            kept.strip_suffix(".git").unwrap_or(kept),
            "{id}"
        );
    }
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

/// What a pull can bring, and what the reindex after it forgets: the hold of
/// a skill no longer in the library, and that of a skill whose library copy
/// or baseline is no longer what the hold was decided on (another device put
/// the local edit back as upstream had it, or took the update). A hold from
/// before holds kept these can still tell one case: a library copy that
/// matches its baseline has no local edit left to hold. The other holds stay,
/// and no owner's act is counted on their skills.
#[test]
fn a_reindex_forgets_the_holds_a_pull_made_stale() {
    let repo = test_repo();
    let url = closed_port_url();
    let library = |id: &str| central_repo::skills_dir().join(id);
    let ids = [
        "kept",
        "put_back",
        "rebaselined",
        "legacy_kept",
        "legacy_settled",
        "gone",
    ];
    for id in ids {
        installed_from(&repo.store, id, &url);
        if id != "legacy_settled" {
            write(
                &library(id),
                "SKILL.md",
                &format!("---\nname: {id}\n---\nmine\n"),
            );
        }
        if id.starts_with("legacy") {
            plant_legacy_hold(&repo.store, id, REVISION);
        } else {
            plant_hold(&repo.store, id, REVISION);
        }
    }
    write(
        &library("put_back"),
        "SKILL.md",
        "---\nname: put_back\n---\nv1\n",
    );
    let rebaselined = library("rebaselined");
    baseline::record(
        "rebaselined",
        OTHER_REVISION,
        baseline::Origin::Install,
        &rebaselined,
    )
    .unwrap();
    repo.store.delete_skill("gone").unwrap();

    {
        let _lock = RepoLock::acquire_foreground("test").unwrap();
        sync_metadata::reindex_from_metadata_unlocked(&repo.store).unwrap();
    }
    let held: Vec<&str> = ids
        .into_iter()
        .filter(|id| {
            fork_files::path_for(ForkConcern::AutoHold, id)
                .unwrap()
                .exists()
        })
        .collect();
    assert_eq!(held, ["kept", "legacy_kept"]);
    for id in held {
        assert!(held_at_checked_remote(&repo.store, id), "{id}");
    }
    let acted_on: Vec<String> = load_state().last_owner_act.into_keys().collect();
    assert_eq!(acted_on, ["legacy_settled", "put_back", "rebaselined"]);
}

/// The library copy a hold was decided on is fingerprinted the same on every
/// system: CRLF or LF, executable or not, `\` or `/` between path parts. So a
/// hold that a device on another system wrote survives a reindex that changes
/// nothing. A file in a dependency directory counts, as it does in the
/// baseline.
#[test]
fn a_hold_from_a_device_on_another_system_survives_a_reindex() {
    // Computed apart from this code: for each file, in the byte order of its
    // path (`notes.md` before `notes/more.md`, which a walk in `Path` order
    // reverses), the path's length (u64, little-endian), the path, and the
    // hex SHA-256 of its content with CRLF folded to LF.
    const FINGERPRINT: &str = "f19d1e7e8d4b225a9807293afbad83e67f52f22ceb09411904f68bda7cdfaa82";
    let repo = test_repo();
    installed_from(&repo.store, "a", &closed_port_url());
    let library = central_repo::skills_dir().join("a");
    let edit = |eol: &str| {
        for (file, body) in [
            ("SKILL.md", format!("---{eol}name: a{eol}---{eol}mine{eol}")),
            ("notes.md", format!("notes{eol}")),
            ("notes/more.md", format!("more{eol}")),
            ("scripts/run.sh", format!("#!/bin/sh{eol}echo mine{eol}")),
            ("venv/contract.txt", format!("v1{eol}")),
        ] {
            write(&library, file, &body);
        }
    };
    let skill = stored(&repo.store, "a");
    let fingerprint = || library_copy_hash(&skill);
    edit("\r\n");
    assert_eq!(fingerprint().as_deref(), Some(FINGERPRINT), "CRLF");
    edit("\n");
    assert_eq!(fingerprint().as_deref(), Some(FINGERPRINT), "LF");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = library.join("scripts/run.sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(fingerprint().as_deref(), Some(FINGERPRINT), "executable");
    }

    let from_another_system = AutoHold {
        local_content_hash: Some(FINGERPRINT.to_string()),
        ..AutoHold::decided(
            &skill,
            source_key(&skill).unwrap(),
            REVISION,
            UpdateOutcome::HeldOverwrites,
        )
    };
    fork_files::write(ForkConcern::AutoHold, "a", &from_another_system).unwrap();
    {
        let _lock = RepoLock::acquire_foreground("test").unwrap();
        sync_metadata::reindex_from_metadata_unlocked(&repo.store).unwrap();
    }
    assert!(held_at_checked_remote(&repo.store, "a"));
    assert!(load_state().last_owner_act.is_empty());
}

/// A hold whose skill is up to date has nothing left to hold, wherever it
/// came from (another device, a build before a route forgot it): a round
/// forgets it, though a check of an up-to-date skill never reads it.
#[test]
fn a_round_forgets_the_hold_of_a_skill_that_is_up_to_date() {
    let repo = test_repo();
    let host = Host::answering(advertisement());
    installed_from(&repo.store, "a", &host.url);
    plant_hold(&repo.store, "a", OTHER_REVISION);

    run_round_blocking(&repo.store).unwrap();
    assert_eq!(stored(&repo.store, "a").update_status, "up_to_date");
    assert_eq!(auto_hold("a"), None);
}

/// The update of a skill remembers the hold it decides on only for an
/// automatic round's attempt of that skill, and only if no owner's act came
/// during the attempt and the skill is not pinned. An update whose skill was
/// removed, re-pointed or answered for again while its source was read
/// decides nothing (sm-2eo.4).
#[test]
fn only_a_rounds_attempt_that_no_owners_act_interrupted_remembers_its_hold() {
    let repo = test_repo();
    let url = closed_port_url();
    let ids = [
        "pinned",
        "pinned_and_unpinned",
        "another_skills_attempt",
        "manual",
        "unchanged",
    ];
    for id in ids {
        installed_from(&repo.store, id, &url);
    }
    // What the update calls as it decides to hold, at the revision it staged.
    let decide = |id: &str| {
        let _lock = RepoLock::acquire_foreground("test").unwrap();
        remember_hold_unlocked(&stored(&repo.store, id), OTHER_REVISION, &[]);
    };

    {
        let _attempt = AutomaticAttempt::begin("pinned");
        pinning::pin(&repo.store, "pinned", None).unwrap();
        decide("pinned");
    }
    {
        // Undone, the pin leaves the skill as it was; the owner acted all
        // the same.
        let _attempt = AutomaticAttempt::begin("pinned_and_unpinned");
        pinning::pin(&repo.store, "pinned_and_unpinned", None).unwrap();
        pinning::unpin(&repo.store, "pinned_and_unpinned").unwrap();
        decide("pinned_and_unpinned");
    }
    {
        let _attempt = AutomaticAttempt::begin("unchanged");
        decide("another_skills_attempt");
    }
    decide("manual");
    {
        let _attempt = AutomaticAttempt::begin("unchanged");
        decide("unchanged");
    }

    let held: Vec<&str> = ids
        .into_iter()
        .filter(|id| auto_hold(id).is_some())
        .collect();
    assert_eq!(held, ["unchanged"]);
    let hold = auto_hold("unchanged").unwrap();
    assert_eq!(
        (hold.remote_revision.as_str(), hold.outcome),
        (OTHER_REVISION, UpdateOutcome::HeldOverwrites)
    );
    assert_eq!(hold.installed_revision.as_deref(), Some(REVISION));
}

// ── against a real upstream, in a child process ──

const PROBE_ENV: &str = "SKILLS_MANAGER_AUTO_ROUND_PROBE";
const FAKE_HOST: &str = "https://auto-round-test.invalid/";

/// A child process that runs the ignored test `probe` of this module with
/// `root` as its folder, and whose git fetches [`FAKE_HOST`] from `root`.
fn probe_command(probe: &str, root: &Path) -> Command {
    let module = module_path!().split_once("::").unwrap().1;
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            &format!("{module}::{probe}"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROBE_ENV, root)
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}/.insteadOf", file_url(root)),
        )
        .env("GIT_CONFIG_VALUE_0", FAKE_HOST);
    command
}

/// That the probe a child process ran passed.
fn assert_probe_passed(output: &std::process::Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Run the ignored test `probe` of this module in a child process, with a
/// new temporary folder.
fn run_probe(probe: &str) {
    let root = tempdir().unwrap();
    assert_probe_passed(&probe_command(probe, root.path()).output().unwrap());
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

/// A manual check of `skill_id`, as `skills check` makes it.
fn check(store: &SkillStore, skill_id: &str) {
    cmd::check_skill_update_internal(store, skill_id, true, None)
        .unwrap_or_else(|err| panic!("{}", err.message));
}

/// A skill installed from `skills/a` of a new upstream at `root/up`, with a
/// local edit an unattended update would replace, in a library whose rounds
/// apply updates. Its id, and the upstream's folder.
fn locally_edited_skill(store: &SkillStore, root: &Path) -> (String, PathBuf) {
    let up = root.join("up");
    write(&up, "skills/a/SKILL.md", "---\nname: a\n---\nv1\n");
    init_upstream(&up);
    let first = commit(&up, "skills/a/notes.md", "notes v1\n");
    let a = install(store, &format!("{FAKE_HOST}up"), "skills/a", &first);
    let library = PathBuf::from(stored(store, &a).central_path);
    write(&library, "SKILL.md", "---\nname: a\n---\nmine\n");
    store.set_setting("auto_update_apply", "on").unwrap();
    (a, up)
}

/// From now on, this process's git fetches [`FAKE_HOST`] from `base`. Only
/// in a probe's child process, which runs nothing else.
fn route_fake_host_to(base: &str) {
    std::env::set_var("GIT_CONFIG_KEY_0", format!("url.{base}/.insteadOf"));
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
    // once. Its hold is remembered at the revision it saw, so the next round
    // skips the skill instead of staging the same update again (sm-2eo.7).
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
    let manual_hold = auto_hold(&a).expect("the manual update's hold is remembered");
    assert_eq!(
        (manual_hold.remote_revision.as_str(), manual_hold.manual),
        (third.as_str(), true)
    );
    let attempts = update_attempts(&repo.store, &a);
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.held_back, round.skipped_held), (0, 1));
    assert_eq!(update_attempts(&repo.store, &a), attempts);
    assert_eq!(auto_hold(&a), Some(manual_hold));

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
fn a_hold_names_the_revision_its_update_staged_not_the_one_checked_before() {
    run_probe("staged_revision_probe");
}

/// The remote moves on between a round's check and its update. The update
/// stages the newer revision and is held there, so the hold names that
/// revision, and the next round, finding the remote still there, passes the
/// skill over.
#[test]
#[ignore = "run by a_hold_names_the_revision_its_update_staged_not_the_one_checked_before in a child process"]
fn staged_revision_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let repo = test_repo();
    let (a, up) = locally_edited_skill(&repo.store, &root);
    let checked = commit(&up, "skills/a/notes.md", "notes v2\n");
    check(&repo.store, &a);
    let staged = commit(&up, "skills/a/notes.md", "notes v3\n");

    let attempt = AutomaticAttempt::begin(&a);
    let held = cmd::update_git_skill_internal(&repo.store, &a, None, None, None).unwrap();
    drop(attempt);
    assert!(held.is_held(), "{held:?}");
    assert_ne!(checked, staged);
    assert_eq!(auto_hold(&a).map(|hold| hold.remote_revision), Some(staged));

    let attempts = update_attempts(&repo.store, &a);
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.skipped_held, round.held_back), (1, 0), "{round:?}");
    assert_eq!(update_attempts(&repo.store, &a), attempts);
}

#[test]
fn a_round_tries_a_revision_no_update_staged_after_upstream_goes_back_to_it() {
    run_probe("reset_upstream_probe");
}

/// A round checks R1, and its update stages R2 and is held there. Upstream
/// then goes back to R1, and a manual check finds it there. No update ever
/// staged R1, so the next round tries it.
#[test]
#[ignore = "run by a_round_tries_a_revision_no_update_staged_after_upstream_goes_back_to_it in a child process"]
fn reset_upstream_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let repo = test_repo();
    let (a, up) = locally_edited_skill(&repo.store, &root);
    let checked = commit(&up, "skills/a/notes.md", "notes v2\n");
    check(&repo.store, &a);
    commit(&up, "skills/a/notes.md", "notes v3\n");

    let attempt = AutomaticAttempt::begin(&a);
    let held = cmd::update_git_skill_internal(&repo.store, &a, None, None, None).unwrap();
    drop(attempt);
    assert!(held.is_held(), "{held:?}");
    git_in(&up, &["reset", "-q", "--hard", &checked]);
    check(&repo.store, &a);
    assert_eq!(
        stored(&repo.store, &a).remote_revision.as_deref(),
        Some(checked.as_str())
    );

    let attempts = update_attempts(&repo.store, &a);
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.skipped_held, round.held_back), (0, 1), "{round:?}");
    assert_eq!(update_attempts(&repo.store, &a), attempts + 1);
    assert_eq!(auto_hold(&a).unwrap().remote_revision, checked);
}

#[test]
fn an_object_outage_doubles_its_wait_until_a_transfer_goes_through() {
    run_probe("object_outage_probe");
}

/// A host advertises the repository's refs and fails every fetch of its
/// objects with a 503, round after round: each failure doubles the wait,
/// though the refs answer. Once a fetch of objects goes through, the
/// failures end. So does a clone that goes through.
#[test]
#[ignore = "run by an_object_outage_doubles_its_wait_until_a_transfer_goes_through in a child process"]
fn object_outage_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let repo = test_repo();
    let (a, up) = locally_edited_skill(&repo.store, &root);
    repo.store.set_setting("auto_update_apply", "off").unwrap();
    let head = commit(&up, "skills/a/notes.md", "notes v2\n");
    let url = format!("{FAKE_HOST}up");

    let host = Host::answering(advertisement_at(&head));
    host.answer_fetches(relayed_outage());
    route_fake_host_to(host.url.strip_suffix("/owner/skills.git").unwrap());
    for (failures, wait_hours) in [(1, 1), (2, 2)] {
        run_round_blocking(&repo.store).unwrap();
        assert_eq!(backoff(&url), (failures, wait_hours));
        end_waits();
    }

    route_fake_host_to(&file_url(&root));
    run_round_blocking(&repo.store).unwrap();
    let entry = reachability(&url).unwrap();
    assert_eq!((entry.consecutive_failures, entry.retry_after), (0, None));
    assert_eq!(stored(&repo.store, &a).update_status, "update_available");

    // The outage again, then a manual update: its read of the refs ends
    // nothing, and its clone, which goes through, ends the failures.
    route_fake_host_to(host.url.strip_suffix("/owner/skills.git").unwrap());
    run_round_blocking(&repo.store).unwrap();
    assert_eq!(backoff(&url), (1, 1));
    route_fake_host_to(&file_url(&root));
    let held = cmd::update_git_skill_internal(&repo.store, &a, None, None, None).unwrap();
    assert!(held.is_held(), "{held:?}");
    let entry = reachability(&url).unwrap();
    assert_eq!((entry.consecutive_failures, entry.retry_after), (0, None));
}

#[test]
fn a_mixed_outage_keeps_doubling_its_wait_until_a_transfer_goes_through() {
    run_probe("mixed_outage_probe");
}

/// One host fails the fetch of objects, then the read of the refs, then the
/// fetch of objects again after its refs answer, each time for a skill a
/// round checks. No objects came in all that time, so each failure doubles
/// the wait. A fetch of objects that goes through ends the failures.
///
/// The read of the refs that fails falls back to libgit2, which cannot
/// follow this test's route to the host and finds the repository
/// unreachable: the skill it was for leaves the rounds. So the repository
/// has two skills, and the other one is checked after.
#[test]
#[ignore = "run by a_mixed_outage_keeps_doubling_its_wait_until_a_transfer_goes_through in a child process"]
fn mixed_outage_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let repo = test_repo();
    let (a, up) = locally_edited_skill(&repo.store, &root);
    repo.store.set_setting("auto_update_apply", "off").unwrap();
    let url = format!("{FAKE_HOST}up");
    write(&up, "skills/b/SKILL.md", "---\nname: b\n---\nv1\n");
    let b_installed = commit(&up, "skills/b/notes.md", "notes v1\n");
    let b = install(&repo.store, &url, "skills/b", &b_installed);
    let head = commit(&up, "skills/a/notes.md", "notes v2\n");
    let host = Host::answering(advertisement_at(&head));
    host.answer_fetches(relayed_outage());
    route_fake_host_to(host.url.strip_suffix("/owner/skills.git").unwrap());
    let in_transfer = || reachability(&url).unwrap().failed_in_transfer;
    let checked = || {
        [&a, &b]
            .into_iter()
            .filter(|id| !source_state::skipped_by_rounds(&stored(&repo.store, id)))
            .count()
    };

    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.failed), (1, 1));
    assert_eq!(backoff(&url), (1, 1), "the objects did not come");
    assert!(in_transfer());

    end_waits();
    host.answer(status("503 Service Unavailable"));
    run_round_blocking(&repo.store).unwrap();
    assert_eq!(backoff(&url), (2, 2), "the refs did not answer");
    assert!(in_transfer(), "no objects came since the transfer failed");
    assert_eq!(checked(), 1);

    end_waits();
    host.answer(advertisement_at(&head));
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.failed, round.probed), (1, 1, 0));
    assert_eq!(
        backoff(&url),
        (3, 4),
        "the refs answered, the objects did not come"
    );

    end_waits();
    route_fake_host_to(&file_url(&root));
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.failed, round.probed), (1, 0, 0));
    let entry = reachability(&url).unwrap();
    assert_eq!(
        (
            entry.consecutive_failures,
            entry.retry_after,
            entry.failed_in_transfer
        ),
        (0, None, false)
    );
}

#[test]
fn a_probe_of_a_repository_whose_objects_failed_asks_for_objects() {
    run_probe("terminal_skill_probe");
}

/// The only skill of a repository is unreachable since its clone failed
/// after the refs answered, so no round checks it. When each wait is over,
/// the round's probe asks for objects as well as the refs: their failure
/// doubles the wait, and a fetch that goes through ends the failures. The
/// skill stays unreachable: that is the owner's to end.
#[test]
#[ignore = "run by a_probe_of_a_repository_whose_objects_failed_asks_for_objects in a child process"]
fn terminal_skill_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let repo = test_repo();
    let (a, up) = locally_edited_skill(&repo.store, &root);
    let head = commit(&up, "skills/a/notes.md", "notes v2\n");
    let url = format!("{FAKE_HOST}up");
    let host = Host::answering(advertisement_at(&head));
    host.answer_fetches(relayed_outage());
    route_fake_host_to(host.url.strip_suffix("/owner/skills.git").unwrap());

    let _ = cmd::update_git_skill_internal(&repo.store, &a, None, None, None);
    let unreachable = stored(&repo.store, &a);
    assert_eq!(unreachable.update_status, source_state::SOURCE_UNREACHABLE);
    assert_eq!(backoff(&url), (1, 1));
    assert!(reachability(&url).unwrap().failed_in_transfer);

    end_waits();
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.probed), (0, 1));
    assert_eq!(backoff(&url), (2, 2), "the probe's objects did not come");

    end_waits();
    route_fake_host_to(&file_url(&root));
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.probed), (0, 1));
    let entry = reachability(&url).unwrap();
    assert_eq!(
        (
            entry.consecutive_failures,
            entry.retry_after,
            entry.failed_in_transfer
        ),
        (0, None, false)
    );
    let after = stored(&repo.store, &a);
    assert_eq!(
        (after.update_status, after.last_check_error),
        (unreachable.update_status, unreachable.last_check_error),
        "a probe changes no skill"
    );
}

#[test]
fn a_probe_asks_for_the_objects_of_a_ref_the_repository_still_has() {
    run_probe("deleted_branch_probe");
}

/// The only skill of a repository names a branch upstream deleted since, and
/// is unreachable since a transfer from the repository failed. When the wait
/// is over, the round's probe asks for the objects of the default branch,
/// which the repository still has: they come, and the failures end. The skill
/// stays unreachable, the owner's to end, and the next round asks the
/// repository nothing: it answered after the skill was found unreachable.
#[test]
#[ignore = "run by a_probe_asks_for_the_objects_of_a_ref_the_repository_still_has in a child process"]
fn deleted_branch_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let repo = test_repo();
    let up = root.join("up");
    write(&up, "skills/a/SKILL.md", "---\nname: a\n---\nv1\n");
    init_upstream(&up);
    let first = commit(&up, "skills/a/notes.md", "notes v1\n");
    git_in(&up, &["branch", "release"]);
    let url = format!("{FAKE_HOST}up");
    let a = install(&repo.store, &url, "skills/a", &first);
    repo.store
        .update_skill_source_metadata(
            &a,
            Some(&url),
            Some("skills/a"),
            Some("release"),
            Some(&first),
        )
        .unwrap();
    git_in(&up, &["branch", "-D", "release"]);
    repo.store
        .update_skill_check_state(
            &a,
            Some(&first),
            source_state::SOURCE_UNREACHABLE,
            Some("the objects did not come"),
        )
        .unwrap();
    let unreachable = stored(&repo.store, &a);
    plant_transfer_failures(&url, 1);
    end_waits();

    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.probed), (0, 1));
    let entry = reachability(&url).unwrap();
    assert_eq!(
        (
            entry.consecutive_failures,
            entry.retry_after,
            entry.failed_in_transfer
        ),
        (0, None, false)
    );
    assert!(entry.last_success_at.is_some());
    let after = stored(&repo.store, &a);
    assert_eq!(
        (after.update_status, after.last_check_error),
        (unreachable.update_status, unreachable.last_check_error),
        "a probe changes no skill"
    );

    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.checked, round.probed), (0, 0));
}

#[test]
fn a_pull_that_puts_a_held_skill_back_lets_the_next_round_update_it() {
    run_probe("two_device_pull_probe");
}

#[test]
fn a_pull_that_puts_back_a_file_in_a_dependency_directory_lets_the_next_round_update_it() {
    run_probe("dependency_file_pull_probe");
}

/// Device 1 holds the updates of two skills it edited, and the holds sync
/// with the library. Device 2 puts one skill back as upstream had it and
/// backs up. Device 1's pull brings that, and its reindex forgets that
/// skill's hold, so the next round applies its update; the other hold stays.
/// A pull that brings nothing leaves both holds alone.
#[test]
#[ignore = "run by a_pull_that_puts_a_held_skill_back_lets_the_next_round_update_it in a child process"]
fn two_device_pull_probe() {
    put_back_on_another_device("SKILL.md");
}

/// [`two_device_pull_probe`], where the one file device 1 edited in `a` is
/// one upstream keeps in a `venv` directory. It is in the baseline, so the
/// edit holds the update, and putting it back lets the update through.
#[test]
#[ignore = "run by a_pull_that_puts_back_a_file_in_a_dependency_directory_lets_the_next_round_update_it in a child process"]
fn dependency_file_pull_probe() {
    put_back_on_another_device("venv/contract.txt");
}

/// What [`two_device_pull_probe`] describes, with device 1's edit of skill
/// `a`, which device 2 puts back, in its file `edited`. Device 1 edits `b`'s
/// `SKILL.md`.
fn put_back_on_another_device(edited: &str) {
    let Some(root) = probe_root() else {
        return;
    };
    let repo = test_repo();
    let remote = root.join("library.git");
    let remote = remote.to_str().unwrap();
    git_in(&root, &["init", "-q", "--bare", "-b", "main", remote]);
    let first_device = central_repo::base_dir();
    let skills = central_repo::skills_dir();
    // Both devices keep the library's bytes as they are.
    write(&skills, ".gitattributes", "* -text\n");
    git_backup::init_repo(&skills, "Device 1").unwrap();
    git_in(&skills, &["remote", "add", "origin", remote]);

    // Two skills, `a` and `b`, each in a folder of that name.
    let up = root.join("up");
    let names = ["a", "b"];
    let as_upstream_has = |name: &str, file: &str| match file {
        "SKILL.md" => format!("---\nname: {name}\n---\nv1\n"),
        _ => format!("{file} v1\n"),
    };
    for name in names {
        for file in ["SKILL.md", "notes.md", "venv/contract.txt"] {
            write(
                &up,
                &format!("skills/{name}/{file}"),
                &as_upstream_has(name, file),
            );
        }
    }
    init_upstream(&up);
    let first = commit(&up, "README.md", "upstream\n");
    let url = format!("{FAKE_HOST}up");
    let [a, b] = names.map(|name| install(&repo.store, &url, &format!("skills/{name}"), &first));
    for (name, file) in [("a", edited), ("b", "SKILL.md")] {
        let mine = as_upstream_has(name, file).replace("v1", "mine");
        write(&skills.join(name), file, &mine);
        commit(&up, &format!("skills/{name}/notes.md"), "notes v2\n");
    }
    repo.store.set_setting("auto_update_apply", "on").unwrap();
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!(round.held_back, 2, "{round:?}");
    back_up(&repo.store);
    git_in(&skills, &["branch", "-q", "--set-upstream-to=origin/main"]);

    let hold_file = |id: &str| fork_files::path_for(ForkConcern::AutoHold, id).unwrap();
    let holds = || [&a, &b].map(|id| fs::read(hold_file(id)).ok());
    let held = holds();
    assert!(held.iter().all(Option::is_some));
    let owner_acts = load_state().owner_acts;
    pull(&repo.store, "Device 1");
    assert_eq!(holds(), held, "a pull that brings nothing");
    assert_eq!(
        load_state().owner_acts,
        owner_acts,
        "a pull that brings nothing"
    );

    let second_device = root.join("device2");
    central_repo::set_test_base_dir_override(Some(second_device.clone()));
    let second_skills = central_repo::skills_dir();
    fs::create_dir_all(&second_skills).unwrap();
    git_backup::clone_into_strict(&second_skills, remote).unwrap();
    git_backup::configure_device_identity(&second_skills, "Device 2").unwrap();
    let second_store = SkillStore::new(&second_device.join("test.db")).unwrap();
    {
        let _lock = RepoLock::acquire_foreground("test").unwrap();
        sync_metadata::reindex_from_metadata_unlocked(&second_store).unwrap();
    }
    assert!(
        [&a, &b].into_iter().all(|id| hold_file(id).exists()),
        "device 2 keeps the holds, though it has no record of the installs"
    );
    write(
        &second_skills.join("a"),
        edited,
        &as_upstream_has("a", edited),
    );
    back_up(&second_store);

    central_repo::set_test_base_dir_override(Some(first_device));
    pull(&repo.store, "Device 1");
    assert!(!hold_file(&a).exists(), "the hold of the skill put back");
    assert!(!held_at_checked_remote(&repo.store, &a));
    assert!(held_at_checked_remote(&repo.store, &b), "the other hold");
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.updated, round.skipped_held), (1, 1), "{round:?}");
    assert_eq!(
        fs::read_to_string(skills.join("a").join("notes.md")).unwrap(),
        "notes v2\n"
    );
}

/// Back up the active device's library and push it, as its sync does.
fn back_up(store: &SkillStore) {
    let skills = central_repo::skills_dir();
    sync_metadata::write_all_from_db_unlocked(store).unwrap();
    git_backup::commit_all(&skills, "backup").unwrap();
    git_in(&skills, &["push", "-q", "origin", "HEAD:main"]);
}

/// Pull the active device's library, as `skills git pull` does.
fn pull(store: &SkillStore, device_name: &str) {
    let skills = central_repo::skills_dir();
    git_backup::fetch_remote(&skills).unwrap();
    reindex_guard::pull_and_reindex(store, &skills, device_name).unwrap();
}

#[test]
fn an_accepted_update_that_installs_no_new_files_forgets_the_hold_at_once() {
    run_probe("accepted_update_probe");
}

/// The two routes that accept upstream's revision without a new baseline:
/// an update that never merges while upstream still matches the baseline
/// (sm-69q.11), and a merge with nothing left to do. The hold's file is gone
/// as soon as either returns. Every accepted update, these two and the ones
/// that record a new baseline, counts as one owner's act.
#[test]
#[ignore = "run by an_accepted_update_that_installs_no_new_files_forgets_the_hold_at_once in a child process"]
fn accepted_update_probe() {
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
    let hold_file = fork_files::path_for(ForkConcern::AutoHold, &a).unwrap();
    let owner_acts = || load_state().owner_acts;

    // Upstream moves on and nothing was edited here: an ordinary update.
    commit(&up, "skills/a/notes.md", "notes v2\n");
    let acts = owner_acts();
    let applied = cmd::update_git_skill_internal(&repo.store, &a, None, None, None).unwrap();
    assert!(applied.content_changed && !applied.is_held(), "{applied:?}");
    assert_eq!(owner_acts(), acts + 1, "an ordinary update");

    // A local edit, and upstream moves on: a merge takes both.
    write(&library, "SKILL.md", "---\nname: a\n---\nmine\n");
    let third = commit(&up, "skills/a/notes.md", "notes v3\n");
    let merge = || {
        cmd::update_git_skill_with(
            &repo.store,
            &a,
            None,
            None,
            None,
            MergeMode::WhenLocallyChanged,
        )
        .unwrap_or_else(|err| panic!("{}", err.message))
    };
    let acts = owner_acts();
    let merged = merge();
    assert!(merged.content_changed && !merged.is_held(), "{merged:?}");
    assert_eq!(owner_acts(), acts + 1, "a merge");

    // Upstream has not moved since: nothing to take.
    plant_hold(&repo.store, &a, &third);
    let acts = owner_acts();
    let unchanged = cmd::update_git_skill_internal(&repo.store, &a, None, None, None).unwrap();
    assert!(
        !unchanged.content_changed && !unchanged.is_held(),
        "{unchanged:?}"
    );
    assert!(!hold_file.exists(), "kept after an unchanged upstream");
    assert_eq!(owner_acts(), acts + 1, "an unchanged upstream");

    plant_hold(&repo.store, &a, &third);
    let acts = owner_acts();
    let noop = merge();
    assert!(!noop.content_changed && !noop.is_held(), "{noop:?}");
    assert!(!hold_file.exists(), "kept after a merge with nothing to do");
    assert_eq!(owner_acts(), acts + 1, "a merge with nothing to do");
    assert!(fs::read_to_string(library.join("SKILL.md"))
        .unwrap()
        .contains("mine"));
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

// ── other processes ──

const PROBE_URL_FILE: &str = "probe-url";
const PROBE_STARTED_FILE: &str = "probe-started";

/// The desktop app finishes a round while the CLI's manual check, in another
/// process, reaches the repository and ends its day's wait. The round saves
/// its summary onto what the check saved: the wait stays ended.
#[test]
fn a_wait_another_process_ends_while_a_round_finishes_stays_ended() {
    let _repo = test_repo();
    let url = "https://example.test/owner/skills";
    plant_failures(url, 6);
    let base = central_repo::base_dir();
    fs::write(base.join(PROBE_URL_FILE), url).unwrap();

    let mut check = None;
    change_state(|state| {
        let mut child = probe_command("manual_check_probe", &base)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // The other process is about to save what it found, while this one
        // holds what it read. Give the save time to land, if nothing makes
        // it wait.
        let started = Instant::now();
        while !base.join(PROBE_STARTED_FILE).exists() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the check did not start"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let saving = Instant::now();
        while saving.elapsed() < Duration::from_secs(1) && child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        check = Some(child);
        state.last_round = Some(RoundSummary {
            finished_at: now_ms(),
            counts: RoundCounts::default(),
            interval_secs: None,
            next_due_at: None,
        });
        true
    });
    assert_probe_passed(&check.unwrap().wait_with_output().unwrap());

    let entry = reachability(url).unwrap();
    assert_eq!((entry.consecutive_failures, entry.retry_after), (0, None));
    assert!(load_state().last_round.is_some(), "the round's summary");
}

/// What a manual check that reaches the repository notes, from another
/// process, on the library of the test that started it.
#[test]
#[ignore = "run by a_wait_another_process_ends_while_a_round_finishes_stays_ended in a child process"]
fn manual_check_probe() {
    let Some(base) = probe_root() else {
        return;
    };
    let _lock = central_repo::test_base_dir_lock();
    central_repo::set_test_base_dir_override(Some(base.clone()));
    let url = fs::read_to_string(base.join(PROBE_URL_FILE)).unwrap();
    fs::write(base.join(PROBE_STARTED_FILE), "").unwrap();
    note_remote_reachable(&url);
    central_repo::set_test_base_dir_override(None);
}

#[test]
fn a_remote_read_that_falls_back_to_libgit2_leaves_no_temporary_repository() {
    run_probe("temporary_repository_probe");
}

/// A host system git cannot read, so every read falls back to libgit2,
/// which reads it into a temporary bare repository.
#[test]
#[ignore = "run by a_remote_read_that_falls_back_to_libgit2_leaves_no_temporary_repository in a child process"]
fn temporary_repository_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let temp = root.join("temp");
    fs::create_dir_all(&temp).unwrap();
    // This process runs this test alone.
    for name in ["TMP", "TEMP", "TMPDIR"] {
        std::env::set_var(name, &temp);
    }
    assert_eq!(std::env::temp_dir(), temp);
    let host = Host::answering(status("503 Service Unavailable"));
    for _ in 0..3 {
        assert!(git_fetcher::resolve_remote_revision(&host.url, None, None).is_err());
    }
    let left: Vec<String> = fs::read_dir(&temp)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("skills-manager-remote-"))
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

/// A repository whose refs only system git can read (libgit2 is not told
/// where the made-up host is) answers without the branch a skill asks for:
/// the branch is missing, the repository is not unreachable, and its wait
/// ends. A transfer that failed since objects last came stays outstanding.
#[test]
fn missing_branch_does_not_leave_the_repository_in_backoff() {
    run_probe("missing_branch_probe");
}

#[test]
#[ignore = "run by missing_branch_does_not_leave_the_repository_in_backoff in a child process"]
fn missing_branch_probe() {
    let Some(root) = probe_root() else {
        return;
    };
    let _repo = test_repo();
    for name in ["up", "transfer"] {
        let up = root.join(name);
        write(&up, "SKILL.md", "---\nname: a\n---\nv1\n");
        init_upstream(&up);
        commit(&up, "notes.md", "notes\n");
    }
    let url = format!("{FAKE_HOST}up");
    plant_failures(&url, 1);

    let err = git_fetcher::resolve_remote_revision(&url, Some("missing"), None).unwrap_err();

    assert!(
        err.to_string()
            .contains("Unable to resolve remote revision"),
        "{err:#}"
    );
    let entry = reachability(&url).unwrap();
    assert_eq!((entry.consecutive_failures, entry.retry_after), (0, None));

    let transfer = format!("{FAKE_HOST}transfer");
    plant_transfer_failures(&transfer, 1);
    git_fetcher::resolve_remote_revision(&transfer, Some("missing"), None).unwrap_err();
    let entry = reachability(&transfer).unwrap();
    assert_eq!(entry.consecutive_failures, 1);
    assert!(entry.failed_in_transfer && entry.retry_after.is_some());
}
