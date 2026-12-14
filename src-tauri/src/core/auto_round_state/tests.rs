//! Automatic rounds skip what cannot have changed (sm-2eo.3): a skill held
//! at the remote revision its last automatic update was held at, and the
//! skills of a repository a round could not reach.
//!
//! Updates refuse `file://` URLs, so the scenario that needs a real upstream
//! runs in a child test process whose git is told, through `GIT_CONFIG_*` in
//! the child's environment only, to fetch a made-up https host from a local
//! repository (as in `core::source_state`). An unreachable repository is a
//! closed local port. Nothing leaves the machine.

use super::*;
use crate::commands::skills as cmd;
use crate::core::merge::resolve::ResolveAction;
use crate::core::repo_lock::RepoLock;
use crate::core::skill_auto_updater::run_round_blocking;
use crate::core::skill_update_merge::MergeMode;
use crate::core::source_state::generation;
use crate::core::{baseline, git_fetcher, installer, pinning};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::MutexGuard;
use tempfile::{tempdir, TempDir};

const REVISION: &str = "1111111111111111111111111111111111111111";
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

/// A git skill from `skills/a` of `url`, with a library copy and a
/// baseline, last checked at time 1.
fn installed_from(store: &SkillStore, id: &str, url: &str) {
    let dir = central_repo::skills_dir().join(id);
    write(&dir, "SKILL.md", &format!("---\nname: {id}\n---\nv1\n"));
    baseline::record(id, REVISION, baseline::Origin::Install, &dir).unwrap();
    store.insert_skill(&git_skill(id, url)).unwrap();
}

/// A repository on a local port nothing listens on, so the connection is
/// refused. `userinfo` goes before the host, as `user:password@`.
fn closed_port_url(userinfo: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://{userinfo}127.0.0.1:{port}/owner/skills.git")
}

/// A hold as a round leaves it.
fn plant_hold(skill_id: &str, remote_revision: &str) {
    let hold = AutoHold {
        remote_revision: remote_revision.to_string(),
        outcome: UpdateOutcome::HeldOverwrites,
        held_at: 1,
    };
    fork_files::write(ForkConcern::AutoHold, skill_id, &hold).unwrap();
}

/// End every backoff wait, as if its time had passed.
fn end_waits() {
    let mut state = load_state();
    for backoff in &mut state.repositories {
        backoff.retry_after = backoff.last_failure_at;
    }
    save_state(&state).unwrap();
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
    let repository = "https://example.test/owner/skills";
    let mut state = RoundState::default();
    let mut now = 1_000;
    let mut waits = Vec::new();
    for _ in 0..7 {
        state.record_failure(repository.to_string(), now);
        let retry_after = state.backoff(repository).unwrap().retry_after;
        assert!(state.is_waiting(repository, retry_after - 1));
        assert!(!state.is_waiting(repository, retry_after));
        waits.push((retry_after - now) / HOUR_MS);
        now = retry_after;
    }
    assert_eq!(waits, [1, 2, 4, 8, 16, 24, 24]);
    assert_eq!(state.repositories.len(), 1);
    assert_eq!(state.backoff(repository).unwrap().consecutive_failures, 7);
    assert!(!state.is_waiting("https://example.test/owner/other", now));

    state.record_success(repository);
    assert!(!state.is_waiting(repository, now));
    state.record_failure(repository.to_string(), now);
    let backoff = state.backoff(repository).unwrap();
    assert_eq!(
        (backoff.consecutive_failures, backoff.retry_after - now),
        (1, HOUR_MS)
    );
}

#[test]
fn a_repository_is_named_without_credentials_query_or_fragment() {
    let _repo = test_repo();
    for url in [
        "https://reader:s3cret@example.test/owner/skills.git?ref=main#readme",
        "https://example.test/owner/skills/",
        "https://example.test/owner/skills",
    ] {
        assert_eq!(
            repository_of(&git_skill("a", url)).as_deref(),
            Some("https://example.test/owner/skills"),
            "{url}"
        );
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
    let url = closed_port_url("reader:s3cret@");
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
    let backoffs = repository_backoffs();
    assert_eq!(backoffs.len(), 1, "{backoffs:?}");
    let backoff = &backoffs[0];
    assert_eq!(
        backoff.repository,
        url.replace("reader:s3cret@", "").replace(".git", "")
    );
    assert_eq!(
        (
            backoff.consecutive_failures,
            backoff.retry_after - backoff.last_failure_at
        ),
        (1, HOUR_MS)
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
            second.skipped_backoff
        ),
        (0, 0, 2)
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
    let backoff = &repository_backoffs()[0];
    assert_eq!(
        (
            backoff.consecutive_failures,
            backoff.retry_after - backoff.last_failure_at
        ),
        (2, 2 * HOUR_MS)
    );

    let summary = last_round().expect("the round left its summary");
    assert_eq!(summary.counts, third);
    assert_eq!(summary.interval_secs, Some(3600));
    assert_eq!(summary.next_due_at, Some(summary.finished_at + HOUR_MS));
}

// ── what forgets a hold ──

/// The owner's acts that need no upstream. Applying an update, completing
/// a merge and `skills set-source` are in `held_revision_probe`.
#[test]
fn an_owners_act_forgets_the_automatic_hold() {
    let repo = test_repo();
    let url = closed_port_url("");
    let ids = ["pinned", "kept_local", "reinstalled", "resolved", "removed"];
    for id in ids {
        installed_from(&repo.store, id, &url);
        plant_hold(id, REVISION);
        assert!(auto_hold(id).is_some());
    }

    pinning::pin(&repo.store, "pinned", None).unwrap();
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
    installed_from(&repo.store, "a", &closed_port_url(""));
    assert!(!held_at_checked_remote(&repo.store, "a"));

    plant_hold("a", REVISION);
    assert!(held_at_checked_remote(&repo.store, "a"));

    plant_hold("a", "2222222222222222222222222222222222222222");
    assert!(!held_at_checked_remote(&repo.store, "a"));

    fs::write(
        fork_files::path_for(ForkConcern::AutoHold, "a").unwrap(),
        "not json",
    )
    .unwrap();
    assert!(!held_at_checked_remote(&repo.store, "a"));
}

// ── held revisions, end to end ──

const PROBE_ENV: &str = "SKILLS_MANAGER_AUTO_ROUND_PROBE";
const FAKE_HOST: &str = "https://auto-round-test.invalid/";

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

/// How many update attempts answered for `skill_id`: each one that clones
/// and stages the skill counts, a check does not.
fn update_attempts(store: &SkillStore, skill_id: &str) -> u64 {
    generation::current(store, skill_id).unwrap()
}

#[test]
fn a_held_skill_waits_for_its_remote_to_move_and_manual_updates_always_try() {
    let root = tempdir().unwrap();
    let name = concat!(module_path!(), "::held_revision_probe")
        .split_once("::")
        .unwrap()
        .1;
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            name,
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

#[test]
#[ignore = "run by a_held_skill_waits_for_its_remote_to_move_and_manual_updates_always_try in a child process"]
fn held_revision_probe() {
    let Some(root) = std::env::var_os(PROBE_ENV).map(PathBuf::from) else {
        return;
    };
    let repo = test_repo();
    let up = root.join("up");
    write(&up, "skills/a/SKILL.md", "---\nname: a\n---\nv1\n");
    write(&up, "skills/a/notes.md", "notes v1\n");
    write(&up, ".gitattributes", "* -text\n");
    git_in(&up, &["init", "-q", "-b", "main"]);
    git_in(&up, &["config", "uploadpack.allowFilter", "true"]);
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

    // The remote moves on: the next round tries again. It reaches the
    // repository, which ends a backoff left from an earlier failure.
    let third = commit(&up, "skills/a/notes.md", "notes v3\n");
    let mut state = load_state();
    state.record_failure(repository_of(&stored(&repo.store, &a)).unwrap(), 0);
    save_state(&state).unwrap();
    end_waits();
    let attempts = update_attempts(&repo.store, &a);
    let round = run_round_blocking(&repo.store).unwrap();
    assert_eq!((round.held_back, round.skipped_held), (1, 0));
    assert_eq!(update_attempts(&repo.store, &a), attempts + 1);
    assert_eq!(auto_hold(&a).unwrap().remote_revision, third);
    assert!(
        repository_backoffs().is_empty(),
        "{:?}",
        repository_backoffs()
    );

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
    plant_hold(&a, REVISION);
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
